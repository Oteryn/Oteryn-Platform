use super::*;
use outbox::{OffsetDateTime, Uuid, query, query_scalar};
use std::sync::atomic::{AtomicUsize, Ordering};

type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(crate) struct Database {
    pub(crate) pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    pub(crate) async fn new() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Some(db) = Self::new_schema().await? else {
            return Ok(None);
        };
        oteryn_db::migrate(&db.pool).await?;
        Ok(Some(db))
    }

    async fn new_schema() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = outbox::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await?;
        let schema = format!("t37_{}", oteryn_core::new_id().simple());
        // Schema identifiers contain only a fixed prefix and generated UUID hex.
        query(outbox::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let search_path = schema.clone();
        let pool = outbox::PgPoolOptions::new()
            .max_connections(8)
            .after_connect(move |connection, _| {
                let sql = search_path.clone();
                Box::pin(async move {
                    query("SELECT set_config('search_path', $1, false), set_config('application_name', $1, false)")
                        .bind(sql)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    pub(crate) async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
    async fn enqueue(&self, kind: &str, key: &str, attempts: i32) -> Result<Uuid, outbox::Error> {
        let mut tx = self.pool.begin().await?;
        let id = outbox::enqueue(
            &mut tx,
            kind,
            "{}",
            key,
            OffsetDateTime::now_utc(),
            attempts,
        )
        .await?;
        tx.commit().await?;
        Ok(id)
    }
}

#[test]
fn legacy_invitation_mail_pauses_and_defers_live_key_mismatch() -> TestResult {
    use oteryn_admin::rbac::staff::MAIL_JOB;

    const SCHEMA_ENV: &str = "PORTAL_TEST_LEGACY_INVITATION_SCHEMA";
    if let Ok(schema) = std::env::var(SCHEMA_ENV) {
        return tokio::runtime::Runtime::new()?.block_on(async {
            let options: sqlx::postgres::PgConnectOptions =
                std::env::var("PORTAL_TEST_DATABASE_URL")?.parse()?;
            let pool = outbox::PgPoolOptions::new()
                .connect_with(options.options([("search_path", schema)]))
                .await?;
            let registry = configured(pool.clone()).await?;
            let enabled = std::env::var("OTERYN_ADMIN_PANEL").as_deref() == Ok("true");
            assert_eq!(registry.batch(&pool).await?, usize::from(enabled));
            Ok(())
        });
    }

    tokio::runtime::Runtime::new()?.block_on(async {
        let db = Database::new().await?.ok_or("PostgreSQL required")?;
        let invitation: Uuid = query_scalar(
            "WITH inviter AS (
                INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
                VALUES ('inviter@example.test','fixture','en','active',now()) RETURNING id
             )
             INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,expires_at)
             SELECT inviter.id,'recipient@example.test',r.id,'en',sha256('different token'::bytea),
                    now()+interval '1 hour'
             FROM inviter,roles r WHERE r.key='support' RETURNING id",
        )
        .fetch_one(&db.pool)
        .await?;
        let mut tx = db.pool.begin().await?;
        let job = outbox::enqueue(
            &mut tx,
            MAIL_JOB,
            &serde_json::json!({"invitation": invitation}).to_string(),
            &invitation.to_string(),
            OffsetDateTime::now_utc(),
            1,
        )
        .await?;
        tx.commit().await?;

        for (panel, expected, expected_error) in [
            ("false", ("pending", 0, 0), None),
            ("true", ("pending", 1, 1), Some("staff invitation signing key does not match")),
            ("true", ("done", 2, 1), None),
        ] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "worker::tests::legacy_invitation_mail_pauses_and_defers_live_key_mismatch",
                ])
                .env(SCHEMA_ENV, &db.schema)
                .env("OTERYN_ADMIN_PANEL", panel)
                .env("OTERYN_ADMIN_HOST", "staff.example.test")
                .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
                .env("OTERYN_MFA_KEY", "12".repeat(32))
                .env("OTERYN_SMTP_HOST", "smtp.example.test")
                .env("OTERYN_SMTP_USERNAME", "fixture")
                .env("OTERYN_SMTP_PASSWORD", "fixture")
                .env("OTERYN_SMTP_FROM", "security@example.test")
                .env("OTERYN_MAIL_FROM", "portal@example.test")
                .output()?;
            assert!(
                result.status.success(),
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            let (state, attempts, credited, error, released): (String, i32, i32, Option<String>, bool) =
                outbox::query_as("SELECT state,attempts,mail_attempts_credited,last_error,leased_until IS NULL FROM outbox WHERE id=$1")
                    .bind(job)
                    .fetch_one(&db.pool)
                    .await?;
            assert_eq!((state.as_str(), attempts, credited), expected);
            assert_eq!(error.as_deref(), expected_error);
            assert!(released);
            assert_eq!(attempts - credited, expected.1 - expected.2);
            if panel == "true" && state == "pending" {
                query("UPDATE staff_invitations SET revoked_at=clock_timestamp() WHERE id=$1")
                    .bind(invitation)
                    .execute(&db.pool)
                    .await?;
                query("UPDATE outbox SET run_after=clock_timestamp() WHERE id=$1")
                    .bind(job)
                    .execute(&db.pool)
                    .await?;
            }
        }
        db.close().await
    })
}

#[tokio::test]
async fn postgres_confirmed_character_expiry_runs_with_qualified_restore() -> TestResult {
    const TEST: &str =
        "worker::tests::postgres_confirmed_character_expiry_runs_with_qualified_restore";
    const SCHEMA: &str = "PORTAL_TEST_ENFORCEMENT_EXPIRY_SCHEMA";
    const RESTORE_IDENTITY: &str = "PORTAL_GAME_RESTORE_NOTICE_IDENTITY";
    const APPLY: &[u8] = include_bytes!(
        "../../../../docs/contracts/fixtures/game-enforcement-wire-v1/command-apply.json"
    );
    const APPLIED: &[u8] = include_bytes!(
        "../../../../docs/contracts/fixtures/game-enforcement-wire-v1/result-applied.json"
    );

    if let Ok(schema) = std::env::var(SCHEMA) {
        let options: sqlx::postgres::PgConnectOptions =
            std::env::var("PORTAL_TEST_DATABASE_URL")?.parse()?;
        let pool = outbox::PgPoolOptions::new()
            .connect_with(options.options([("search_path", schema)]))
            .await?;
        let mut registry = configured(pool.clone()).await?;
        registry
            .schedules
            .retain(|kind, _| kind == ENFORCEMENT_EXPIRY_JOB);
        registry.schedule(&pool).await?;
        assert_eq!(registry.batch(&pool).await?, 1);
        let done: bool = query_scalar("SELECT state='done' FROM outbox WHERE kind=$1")
            .bind(ENFORCEMENT_EXPIRY_JOB)
            .fetch_one(&pool)
            .await?;
        assert!(done, "expiry job must complete");
        return Ok(());
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PostgreSQL required for confirmed expiry")?;
    let receipt =
        enforcement::Receipt::decode(&oteryn_internal_api::canonical::decode(APPLIED, 4096, 4)?)?;
    let command: serde_json::Value = serde_json::from_slice(APPLY)?;
    let account: Uuid = serde_json::from_value(command["account_id"].clone())?;
    let character: Uuid = serde_json::from_value(command["character_id"].clone())?;
    let decided: i64 = serde_json::from_value(command["decided_at_ms"].clone())?;
    let expires: i64 = serde_json::from_value(command["expires_at_ms"].clone())?;
    query(
        "INSERT INTO accounts(id,email,password_hash,status,locale)
           VALUES ($1,'expiry@example.invalid','test-only','active','en')",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    query(
        "INSERT INTO sanctions(id, account_id, category, status, public_reason,
                effective_at, expires_at, created_by, enforcement_profile, enforcement_character_id)
           VALUES ($1,$2,'restriction','active','Test restriction',to_timestamp($3::bigint/1000.0),
                to_timestamp($4::bigint/1000.0),$2,'MUTE',$5)",
    )
    .bind(receipt.sanction_stream_id)
    .bind(account)
    .bind(decided)
    .bind(expires)
    .bind(character)
    .execute(&db.pool)
    .await?;
    query(
        "INSERT INTO support_enforcement_commands(position,operation_id,sanction_stream_id,
                decision_revision,intent,profile,account_id,character_id,command,command_digest)
           VALUES (1,$1,$2,1,'APPLY','MUTE',$3,$4,$5,$6)",
    )
    .bind(receipt.operation_id)
    .bind(receipt.sanction_stream_id)
    .bind(account)
    .bind(character)
    .bind(APPLY)
    .bind(enforcement::digest(APPLY))
    .execute(&db.pool)
    .await?;
    query("UPDATE support_enforcement_counter SET position=1 WHERE singleton")
        .execute(&db.pool)
        .await?;
    query(
        "INSERT INTO support_character_enforcement_decisions(sanction_id,decision_revision,
                operation_id,profile,character_id,intent,reason_code,decided_at_ms,expires_at_ms)
           VALUES ($1,1,$2,'MUTE',$3,'APPLY',7,$4,$5)",
    )
    .bind(receipt.sanction_stream_id)
    .bind(receipt.operation_id)
    .bind(character)
    .bind(decided)
    .bind(expires)
    .execute(&db.pool)
    .await?;
    enforcement::ingest(&db.pool, &receipt, APPLIED).await?;
    let armed: Option<i64> =
        query_scalar("SELECT reconcile_at_ms FROM support_character_enforcement_decisions")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(armed, Some(expires));

    for qualified in [false, true] {
        let mut child = std::process::Command::new(std::env::current_exe()?);
        child
            .args(["--exact", TEST, "--nocapture"])
            .env_clear()
            .envs([
                (SCHEMA, db.schema.as_str()),
                ("OTERYN_ENV", "testing"),
                ("OTERYN_INTERNAL_TLS_CERT_FILE", "test-cert.pem"),
                ("OTERYN_INTERNAL_TLS_KEY_FILE", "test-key.pem"),
                ("OTERYN_INTERNAL_TLS_CLIENT_CA_FILE", "test-ca.pem"),
                ("PORTAL_GAME_RESTORE_NOTICE_ENABLED", "true"),
                ("PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY", "oteryn-game"),
                ("PORTAL_GAME_ENFORCEMENT_ENABLED", "true"),
                ("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["MUTE"]"#),
                (enforcement::READER_IDENTITY, "reader.example.invalid"),
                (enforcement::RESULTS_IDENTITY, "results.example.invalid"),
            ])
            .env(
                "PORTAL_TEST_DATABASE_URL",
                std::env::var("PORTAL_TEST_DATABASE_URL")?,
            );
        // The qualified worker runs without the internal TLS listener: the
        // exchange may live in a separate serve process, and a partial TLS
        // configuration must not stop the worker registry.
        if qualified {
            child.env(RESTORE_IDENTITY, "restore.example.invalid");
        } else {
            child.env("OTERYN_INTERNAL_TLS_BIND", "127.0.0.1:0");
        }
        let output = child.output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let effects: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM support_enforcement_commands WHERE intent='EXPIRE'),
                    (SELECT count(*) FROM audit_log WHERE action='game.enforcement.expiry_requested')",
        ).fetch_one(&db.pool).await?;
        let expected = i64::from(qualified);
        assert_eq!(
            effects,
            (expected, expected),
            "restore identity qualified: {qualified}"
        );
        query("DELETE FROM outbox WHERE kind=$1")
            .bind(ENFORCEMENT_EXPIRY_JOB)
            .execute(&db.pool)
            .await?;
    }
    db.close().await
}

#[tokio::test]
async fn enqueue_rolls_back_with_caller() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let mut tx = db.pool.begin().await?;
    outbox::enqueue(
        &mut tx,
        "test",
        "{}",
        "rollback",
        OffsetDateTime::now_utc(),
        5,
    )
    .await?;
    tx.rollback().await?;
    assert_eq!(outbox::counts(&db.pool).await?, outbox::Counts::default());
    db.close().await
}

#[tokio::test]
async fn idempotency_deduplicates_per_kind() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (a, b) = tokio::join!(db.enqueue("a", "key", 5), db.enqueue("a", "key", 5));
    assert_eq!(a?, b?);
    db.enqueue("b", "key", 5).await?;
    assert_eq!(outbox::counts(&db.pool).await?.pending, 2);
    db.close().await
}

#[derive(Debug)]
struct Counter(Arc<AtomicUsize>);
impl Handler for Counter {
    fn run<'a>(&'a self, _job: &'a Job) -> HandlerFuture<'a> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}
impl Cleanup for Counter {
    fn clean(&self) -> HandlerFuture<'_> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

#[tokio::test]
async fn two_workers_execute_each_job_once() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    for i in 0..40 {
        db.enqueue("count", &i.to_string(), 5).await?;
    }
    let counter = Arc::new(AtomicUsize::new(0));
    let mut registry = Registry::default();
    registry.register("count", Arc::new(Counter(counter.clone())))?;
    for _ in 0..3 {
        let (a, b) = tokio::join!(registry.batch(&db.pool), registry.batch(&db.pool));
        a?;
        b?;
    }
    assert_eq!(counter.load(Ordering::SeqCst), 40);
    assert_eq!(outbox::counts(&db.pool).await?.done, 40);
    db.close().await
}

#[derive(Debug)]
struct Failure;
impl Handler for Failure {
    fn run<'a>(&'a self, _job: &'a Job) -> HandlerFuture<'a> {
        Box::pin(async { Err("domain refused job".into()) })
    }
}
#[tokio::test]
async fn retry_then_dead_and_unknown_kind() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    db.enqueue("failure", "key", 2).await?;
    let mut registry = Registry::default();
    registry.register("failure", Arc::new(Failure))?;
    registry.batch(&db.pool).await?;
    let (state, attempts, delay): (String, i32, f64) = outbox::query_as(
        "SELECT state, attempts, extract(epoch FROM (run_after - updated_at))::float8 FROM outbox",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!((state.as_str(), attempts), ("pending", 1));
    assert!((1.0..=2.0).contains(&delay));
    assert_eq!(registry.batch(&db.pool).await?, 0);
    query("UPDATE outbox SET run_after = now() - interval '1 second'")
        .execute(&db.pool)
        .await?;
    registry.batch(&db.pool).await?;
    let error: String = query_scalar("SELECT last_error FROM outbox")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(error, "domain refused job");
    db.enqueue("unknown", "key", 5).await?;
    registry.batch(&db.pool).await?;
    assert_eq!(outbox::counts(&db.pool).await?.dead, 2);
    let error: String = query_scalar("SELECT last_error FROM outbox WHERE kind = 'unknown'")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(error, "unknown job kind: unknown");
    db.close().await
}

#[tokio::test]
async fn rollback_worker_preserves_staff_invite_lease_and_refuses_unknown_kind() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let state = |id| {
        outbox::query_as::<_, (String, i32, Option<String>, bool)>(
            "SELECT state,attempts,last_error,leased_until IS NULL FROM outbox WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&db.pool)
    };
    for (key, registry) in [
        ("default", Registry::default()),
        ("configured", configured(db.pool.clone()).await?),
    ] {
        let invite = db.enqueue("email.staff-invite", key, 5).await?;
        let unknown = db.enqueue("unknown.rollback-test", key, 5).await?;
        assert_eq!(registry.batch(&db.pool).await?, 1);
        assert_eq!(state(invite).await?, ("pending".into(), 0, None, true));
        assert_eq!(
            state(unknown).await?,
            (
                "dead".into(),
                1,
                Some("unknown job kind: unknown.rollback-test".into()),
                true
            )
        );
    }
    db.close().await
}

#[tokio::test]
async fn lease_expiry_fences_old_owner_and_exhausts_final_attempt() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    db.enqueue("lease", "key", 2).await?;
    let old = outbox::claim(&db.pool, 1, 60).await?.remove(0);
    assert!(outbox::renew(&db.pool, &old, 120).await?);
    assert!(outbox::claim(&db.pool, 1, 60).await?.is_empty());
    query("UPDATE outbox SET leased_until = now() - interval '1 second'")
        .execute(&db.pool)
        .await?;
    let new = outbox::claim(&db.pool, 1, 60).await?.remove(0);
    assert_eq!(new.attempts, 2);
    assert!(!outbox::finish(&db.pool, &old, None, false).await?);
    assert!(!outbox::renew(&db.pool, &old, 60).await?);
    query("UPDATE outbox SET leased_until = now() - interval '1 second'")
        .execute(&db.pool)
        .await?;
    assert!(outbox::claim(&db.pool, 1, 60).await?.is_empty());
    assert_eq!(outbox::counts(&db.pool).await?.dead, 1);
    db.close().await
}

#[tokio::test]
async fn schedules_run_all_cleanup_implementations() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let mut registry = Registry::default();
    let counter = Arc::new(AtomicUsize::new(0));
    for kind in ["cleanup.sessions", "cleanup.tokens", "cleanup.support-tickets"] {
        registry.cleanup(kind, 3600, Arc::new(Counter(counter.clone())))?;
    }
    registry.schedule(&db.pool).await?;
    registry.schedule(&db.pool).await?;
    assert_eq!(registry.batch(&db.pool).await?, 3);
    assert_eq!(counter.load(Ordering::SeqCst), 3);
    db.close().await
}

#[tokio::test]
async fn invalid_input_is_refused() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    for (kind, payload, key, attempts) in [
        ("", "{}", "k", 5),
        ("a", "bad json", "k", 5),
        ("a", "{}", "", 5),
        ("a", "{}", "k", 0),
    ] {
        let mut tx = db.pool.begin().await?;
        assert!(
            outbox::enqueue(
                &mut tx,
                kind,
                payload,
                key,
                OffsetDateTime::now_utc(),
                attempts
            )
            .await
            .is_err()
        );
        tx.rollback().await?;
    }
    assert!(outbox::claim(&db.pool, 0, 60).await.is_err());
    assert!(outbox::claim(&db.pool, 1, 0).await.is_err());
    assert!(outbox::schedule(&db.pool, "test", 0).await.is_err());
    db.close().await
}

#[test]
fn registry_refuses_duplicate_and_invalid_registration() {
    let mut registry = Registry::default();
    let cleanup = Arc::new(Counter(Arc::default()));
    assert!(registry.cleanup("test", 1, cleanup.clone()).is_ok());
    assert!(registry.cleanup("test", 1, cleanup.clone()).is_err());
    assert!(registry.cleanup("", 1, cleanup.clone()).is_err());
    assert!(registry.cleanup("other", 0, cleanup).is_err());
}

#[derive(Debug)]
struct GatedHandler {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
impl Handler for GatedHandler {
    fn run<'a>(&'a self, _job: &'a Job) -> HandlerFuture<'a> {
        Box::pin(async move {
            self.started.notify_one();
            self.release.notified().await;
            Ok(())
        })
    }
}

#[tokio::test]
async fn shutdown_drains_in_flight_job() -> TestResult {
    use std::sync::atomic::AtomicBool;
    use tracing_subscriber::{Layer, layer::SubscriberExt};

    // Tracing caches callsite interest across threads. Give the event observer
    // a global dispatcher in an isolated process, as in the worker alarm tests.
    const CHILD: &str = "PORTAL_TEST_SHUTDOWN_DRAIN_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "worker::tests::shutdown_drains_in_flight_job", "--nocapture"])
            .env(CHILD, "1")
            .output()?;
        assert!(
            output.status.success(),
            "drain test failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("running 1 test"));
        return Ok(());
    }

    struct ObserveDrain(Arc<AtomicBool>);
    impl<S: tracing::Subscriber> Layer<S> for ObserveDrain {
        fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
            if event.metadata().name() == "outbox_worker_drain_started" {
                self.0.store(true, Ordering::Relaxed);
            }
        }
    }

    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let shutdown = tokio::sync::Notify::new();
    let draining = tokio::sync::Notify::new();
    let mut registry = Registry::default();
    registry.register(
        "gated",
        Arc::new(GatedHandler {
            started: started.clone(),
            release: release.clone(),
        }),
    )?;
    let drain_event_seen = Arc::new(AtomicBool::new(false));
    let subscriber = tracing_subscriber::registry().with(ObserveDrain(drain_event_seen.clone()));
    tracing::subscriber::set_global_default(subscriber)?;
    let worker = run_until(
        db.pool.clone(),
        registry,
        shutdown.notified(),
        Duration::from_millis(50),
        || draining.notify_one(),
    );
    let control = async {
        // Observe two distinct completed cycles before starting the gated job.
        let mut previous = None;
        let completed = loop {
            let seen: Option<OffsetDateTime> =
                query_scalar("SELECT seen_at FROM portal_worker_heartbeat")
                    .fetch_optional(&db.pool)
                    .await?;
            if let Some(seen) = seen
                && previous.is_some_and(|previous| seen > previous)
            {
                break seen;
            }
            previous = seen;
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        db.enqueue("gated", "key", 5).await?;
        tokio::time::timeout(Duration::from_secs(3), started.notified())
            .await.map_err(|_| "gated handler did not start")?;
        let blocked: OffsetDateTime = query_scalar("SELECT seen_at FROM portal_worker_heartbeat")
            .fetch_one(&db.pool).await?;
        assert!(blocked >= completed);
        shutdown.notify_one();
        tokio::time::timeout(Duration::from_secs(3), draining.notified())
            .await.map_err(|_| "worker did not enter the drain branch")?;
        assert!(
            drain_event_seen.load(Ordering::Relaxed),
            "worker did not emit outbox_worker_drain_started"
        );
        assert_eq!(outbox::counts(&db.pool).await?.running, 1);
        let draining: OffsetDateTime = query_scalar("SELECT seen_at FROM portal_worker_heartbeat")
            .fetch_one(&db.pool).await?;
        assert_eq!(draining, blocked);
        release.notify_one();
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::try_join!(worker, control)
    })
    .await??;
    assert_eq!(outbox::counts(&db.pool).await?.done, 1);
    db.close().await
}

#[tokio::test]
async fn paid_topup_webhook_outbox_worker_balance() -> TestResult {
    paid_topup_and_refund_scenario().await
}

#[tokio::test]
async fn generic_refund_after_real_worker_credit_is_refused() -> TestResult {
    paid_topup_and_refund_scenario().await
}

async fn paid_topup_and_refund_scenario() -> TestResult {
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    use oteryn_payments::{
        Amount, IntentState, PaymentEvent, PaymentFlags, Payments, TestProvider,
    };
    struct Active;
    impl oteryn_payments::AccountReader for Active {
        async fn state_in(
            &self,
            _: &mut sqlx::PgConnection,
            id: Uuid,
        ) -> Result<oteryn_payments::AccountState, oteryn_payments::Error> {
            self.state(id).await
        }
        async fn state(
            &self,
            _: Uuid,
        ) -> Result<oteryn_payments::AccountState, oteryn_payments::Error> {
            Ok(oteryn_payments::AccountState::Active)
        }
    }
    // Empty reversible migration preserves all history through rollback/reapply.
    oteryn_db::MIGRATOR.undo(&db.pool, 20261107170001).await?;
    oteryn_db::migrate(&db.pool).await?;
    // Financial aggregation uses a closed fixture day, independent of UTC now.
    let day = 1_789_948_800_u64;
    let credited_at = OffsetDateTime::from_unix_timestamp(i64::try_from(day + 3600)?)?;
    // Set a literal default in this disposable schema before the real worker writes.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE wallet_entries ALTER COLUMN created_at SET DEFAULT to_timestamp({})",
        credited_at.unix_timestamp()
    )))
    .execute(&db.pool)
    .await?;
    let account = Uuid::now_v7();
    query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'topup@example.invalid',now(),'unused','active','en')").bind(account).execute(&db.pool).await?;
    let provider = TestProvider::new(&[5; 32])?;
    let payments = Payments::new(
        db.pool.clone(),
        provider.clone(),
        Active,
        PaymentFlags { enabled: true },
    );
    let intent = payments
        .create_intent(
            account,
            Amount {
                minor_units: 250,
                currency: "PLN".into(),
            },
        )
        .await?;
    query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id) VALUES($1,$2,'fixed',1234,250,'PLN',$3)").bind(Uuid::now_v7()).bind(account).bind(intent.id).execute(&db.pool).await?;
    let body = serde_json::to_vec(&PaymentEvent {
        event_id: "paid".into(),
        intent_id: intent.id,
        provider_reference: intent.provider_reference,
        amount: intent.amount,
        state: IntentState::Succeeded,
    })?;
    payments.webhook(&body, &provider.sign(&body)?).await?;
    // Deliver two distinct outbox jobs for the same intent concurrently on the
    // first credit, then replay again after acknowledgement.
    let payload: String =
        query_scalar("SELECT payload::text FROM outbox WHERE kind='wallet.top_up'")
            .fetch_one(&db.pool)
            .await?;
    let mut tx = db.pool.begin().await?;
    outbox::enqueue(
        &mut tx,
        "wallet.top_up",
        &payload,
        "concurrent-copy",
        OffsetDateTime::now_utc(),
        10,
    )
    .await?;
    tx.commit().await?;
    let mut registry = Registry::default();
    registry.register(
        "wallet.top_up",
        Arc::new(crate::wallet_topup::Delivery {
            pool: db.pool.clone(),
            payments_enabled: true,
            wallet_enabled: true,
            capacity_refunds_enabled: false,
        }),
    )?;
    registry.batch(&db.pool).await?;
    let balance: i64 = query_scalar(
        "SELECT COALESCE(SUM(available_delta),0)::bigint FROM wallet_entries WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        balance, 1234,
        "paid checkout must credit package coins, not minor units"
    );
    let mut refund: PaymentEvent = serde_json::from_slice(&body)?;
    refund.event_id = "refund-after-worker-credit".into();
    refund.state = IntentState::Refunded;
    let refund = serde_json::to_vec(&refund)?;
    assert!(matches!(
        payments.webhook(&refund, &provider.sign(&refund)?).await,
        Err(oteryn_payments::Error::IllegalTransition)
    ));
    assert_eq!(
        payments.intent(intent.id).await?.state,
        IntentState::Succeeded
    );
    let refunds: i64 = query_scalar("SELECT count(*) FROM payment_events WHERE state='refunded'")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(refunds, 0);
    assert_eq!(outbox::counts(&db.pool).await?.done, 2);
    let payload: String =
        query_scalar("SELECT payload::text FROM outbox WHERE kind='wallet.top_up'")
            .fetch_one(&db.pool)
            .await?;
    let delivery = crate::wallet_topup::Delivery {
        pool: db.pool.clone(),
        payments_enabled: true,
        wallet_enabled: true,
        capacity_refunds_enabled: false,
    };
    let replay = Job {
        id: Uuid::now_v7(),
        kind: "wallet.top_up".into(),
        payload,
        attempts: 1,
    };
    delivery.run(&replay).await?;
    let other = Job {
        id: Uuid::now_v7(),
        ..replay.clone()
    };
    let (a, b) = tokio::join!(delivery.run(&replay), delivery.run(&other));
    a?;
    b?;
    let count: i64 = query_scalar("SELECT count(*) FROM wallet_entries WHERE operation_id=$1")
        .bind(intent.id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    let audit: i64 =
        query_scalar("SELECT count(*) FROM audit_log WHERE action='wallet.top_up.credited'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(audit, 1);
    let mut tx = db.pool.begin().await?;
    let aggregate = oteryn_admin::analytics::purchased::read_in(&mut tx, day, day + 86400).await?;
    assert_eq!(aggregate.count, "1");
    assert_eq!(aggregate.coins, "1234");
    assert_eq!(aggregate.paid[0].minor_units, "250");
    assert_eq!(aggregate.paid[0].currency, "PLN");
    let empty = oteryn_admin::analytics::purchased::read_in(&mut tx, day - 86400, day).await?;
    assert_eq!(empty.count, "0");
    assert_eq!(empty.coins, "0");
    assert!(empty.paid.is_empty());
    tx.rollback().await?;
    let mut tx = db.pool.begin().await?;
    assert!(
        sqlx::raw_sql(include_str!(
            "../../../migrations/20261107180001_wallet_topup.down.sql"
        ))
        .execute(&mut *tx)
        .await
        .is_err(),
        "populated top_up rollback must refuse"
    );
    tx.rollback().await?;
    oteryn_db::migrate(&db.pool).await?;

    let paid = payments.intent(intent.id).await?;
    for attempt in 0..2 {
        let body = serde_json::to_vec(&PaymentEvent {
            event_id: format!("refund-{attempt}"),
            intent_id: paid.id,
            provider_reference: paid.provider_reference.clone(),
            amount: paid.amount.clone(),
            state: IntentState::Refunded,
        })?;
        assert!(matches!(
            payments.webhook(&body, &provider.sign(&body)?).await,
            Err(oteryn_payments::Error::IllegalTransition)
        ));
    }
    assert_eq!(
        payments.intent(intent.id).await?.state,
        IntentState::Succeeded
    );
    let balance: i64 =
        query_scalar("SELECT sum(available_delta)::bigint FROM wallet_entries WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(balance, 1234);
    eprintln!(
        "PG paid_topup_webhook_outbox_worker_balance (L6-03) {:.3}s",
        started.elapsed().as_secs_f64()
    );
    db.close().await
}

#[tokio::test]
async fn paid_topup_survives_ten_deferrals_and_credits_once_after_unlock() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    let intent = Uuid::now_v7();
    query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale,email_change_blocked_until)
         VALUES($1,'deferred-topup@example.invalid',now(),'unused','active','en',now()+interval '72 hours')",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    query(
        "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
         VALUES($1,$2,'test',$3,250,'PLN','succeeded')",
    )
    .bind(intent)
    .bind(account)
    .bind(intent.to_string())
    .execute(&db.pool)
    .await?;
    query(
        "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id)
         VALUES($1,$2,'fixed',1234,250,'PLN',$3)",
    )
    .bind(Uuid::now_v7())
    .bind(account)
    .bind(intent)
    .execute(&db.pool)
    .await?;
    let payload = serde_json::to_string(&oteryn_payments::TopUpJob {
        intent_id: intent,
        account_id: account,
        amount: 250,
        currency: "PLN".into(),
    })?;
    let mut tx = db.pool.begin().await?;
    let job = outbox::enqueue(
        &mut tx,
        "wallet.top_up",
        &payload,
        &intent.to_string(),
        OffsetDateTime::now_utc(),
        10,
    )
    .await?;
    tx.commit().await?;
    let mut registry = Registry::default();
    registry.register(
        "wallet.top_up",
        Arc::new(crate::wallet_topup::Delivery {
            pool: db.pool.clone(),
            payments_enabled: true,
            wallet_enabled: true,
            capacity_refunds_enabled: false,
        }),
    )?;

    for _ in 0..10 {
        // Advance the retry schedule without waiting, leaving the restriction active.
        query("UPDATE outbox SET run_after=now() WHERE id=$1 AND state='pending'")
            .bind(job)
            .execute(&db.pool)
            .await?;
        assert_eq!(registry.batch(&db.pool).await?, 1);
    }
    let deferred: (String, i32, bool, bool) = sqlx::query_as(
        "SELECT state,attempts,run_after>now(),leased_until IS NULL FROM outbox WHERE id=$1",
    )
    .bind(job)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(deferred, ("pending".into(), 0, true, true));
    let balance = || {
        query_scalar::<_, i64>("SELECT COALESCE(sum(available_delta),0)::bigint FROM wallet_entries WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
    };
    assert_eq!(balance().await?, 0);
    assert_eq!(registry.batch(&db.pool).await?, 0);

    query("UPDATE accounts SET email_change_blocked_until=DEFAULT WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    query("UPDATE outbox SET run_after=now() WHERE id=$1 AND state='pending'")
        .bind(job)
        .execute(&db.pool)
        .await?;
    assert_eq!(registry.batch(&db.pool).await?, 1);
    assert_eq!(registry.batch(&db.pool).await?, 0);
    let completed: (String, i32) = sqlx::query_as("SELECT state,attempts FROM outbox WHERE id=$1")
        .bind(job)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(completed, ("done".into(), 1));
    assert_eq!(balance().await?, 1234);
    let audits: (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE action='wallet.top_up.credited'),
                count(*) FILTER (WHERE action='wallet.top_up.denied') FROM audit_log",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(audits, (1, 0));
    db.close().await
}

#[tokio::test]
async fn topup_refusals_are_audited_and_dead_lettered_without_credit() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    for case in [
        "amount",
        "currency",
        "account",
        "intent_amount",
        "intent_currency",
        "intent_account",
        "dispatched_refund",
        "checkout_amount",
        "checkout_currency",
        "checkout_account",
        "audit_outage",
        "missing_checkout",
        "missing_intent",
        "suspended",
        "closed",
        "unverified",
        "unknown_account",
        "payments_off",
        "wallet_off",
        "pending",
        "refunded",
        "malformed",
    ] {
        let account = Uuid::now_v7();
        query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,$2,now(),'unused','active','en')").bind(account).bind(format!("{case}@example.invalid")).execute(&db.pool).await?;
        let intent = Uuid::now_v7();
        query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES($1,$2,'test',$3,250,'PLN','succeeded')").bind(intent).bind(account).bind(intent.to_string()).execute(&db.pool).await?;
        query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id) VALUES($1,$2,'fixed',1234,250,'PLN',$3)").bind(Uuid::now_v7()).bind(account).bind(intent).execute(&db.pool).await?;
        let mut payload = oteryn_payments::TopUpJob {
            intent_id: intent,
            account_id: account,
            amount: 250,
            currency: "PLN".into(),
        };
        match case {
            "dispatched_refund" => {
                let op = Uuid::now_v7();
                query("INSERT INTO commerce_operations(id,actor_id,target_id,command,reason_sha256,requires_approval) VALUES($1,$2,$3,'{}',repeat('0',64),false)").bind(op).bind(account).bind(intent).execute(&db.pool).await?;
                query("INSERT INTO commerce_refunds(operation_id,intent_id,account_id,amount,currency,provider,state,provider_reference) VALUES($1,$2,$3,250,'PLN','test','done','accepted')").bind(op).bind(intent).bind(account).execute(&db.pool).await?;
            }
            "amount" => payload.amount = 251,
            "currency" => payload.currency = "EUR".into(),
            "account" => payload.account_id = Uuid::now_v7(),
            "intent_amount" => {
                query("UPDATE payment_intents SET amount=251 WHERE id=$1")
                    .bind(intent)
                    .execute(&db.pool)
                    .await?;
            }
            "intent_currency" => {
                query("UPDATE payment_intents SET currency='EUR' WHERE id=$1")
                    .bind(intent)
                    .execute(&db.pool)
                    .await?;
            }
            "intent_account" => {
                query("UPDATE payment_intents SET account_id=$2 WHERE id=$1")
                    .bind(intent)
                    .bind(Uuid::now_v7())
                    .execute(&db.pool)
                    .await?;
            }
            "checkout_amount" => {
                query("UPDATE store_web_topups SET minor_units=251 WHERE payment_intent_id=$1")
                    .bind(intent)
                    .execute(&db.pool)
                    .await?;
            }
            "checkout_currency" => {
                query("UPDATE store_web_topups SET currency='EUR' WHERE payment_intent_id=$1")
                    .bind(intent)
                    .execute(&db.pool)
                    .await?;
            }
            "checkout_account" => {
                query("UPDATE store_web_topups SET account_id=$2 WHERE payment_intent_id=$1")
                    .bind(intent)
                    .bind(Uuid::now_v7())
                    .execute(&db.pool)
                    .await?;
            }
            "audit_outage" => {
                sqlx::raw_sql("CREATE FUNCTION reject_test_topup_credit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.action='wallet.top_up.credited' THEN RAISE EXCEPTION 'test credit audit outage'; END IF; RETURN NEW; END $$; CREATE TRIGGER test_topup_credit_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION reject_test_topup_credit()") .execute(&db.pool).await?;
            }
            "missing_checkout" => {
                query("DELETE FROM store_web_topups WHERE payment_intent_id=$1")
                    .bind(intent)
                    .execute(&db.pool)
                    .await?;
            }
            "missing_intent" => {
                query("DELETE FROM payment_intents WHERE id=$1")
                    .bind(intent)
                    .execute(&db.pool)
                    .await?;
            }
            "suspended" | "closed" => {
                query("UPDATE accounts SET status=$2 WHERE id=$1")
                    .bind(account)
                    .bind(case)
                    .execute(&db.pool)
                    .await?;
            }
            "unverified" => {
                query("UPDATE accounts SET email_verified_at=NULL WHERE id=$1")
                    .bind(account)
                    .execute(&db.pool)
                    .await?;
            }
            "unknown_account" => {
                query("DELETE FROM accounts WHERE id=$1")
                    .bind(account)
                    .execute(&db.pool)
                    .await?;
            }
            "pending" | "refunded" => {
                query("UPDATE payment_intents SET state=$2 WHERE id=$1")
                    .bind(intent)
                    .bind(case)
                    .execute(&db.pool)
                    .await?;
            }
            _ => {}
        }
        let body = if case == "malformed" {
            "{}".into()
        } else {
            serde_json::to_string(&payload)?
        };
        let mut tx = db.pool.begin().await?;
        outbox::enqueue(
            &mut tx,
            "wallet.top_up",
            &body,
            &intent.to_string(),
            OffsetDateTime::now_utc(),
            1,
        )
        .await?;
        tx.commit().await?;
        let mut registry = Registry::default();
        registry.register(
            "wallet.top_up",
            Arc::new(crate::wallet_topup::Delivery {
                pool: db.pool.clone(),
                payments_enabled: case != "payments_off",
                wallet_enabled: case != "wallet_off",
                capacity_refunds_enabled: false,
            }),
        )?;
        registry.batch(&db.pool).await?;
        let count: i64 = query_scalar("SELECT count(*) FROM wallet_entries")
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(count, 0, "{case}");
        if case == "audit_outage" {
            sqlx::raw_sql("DROP TRIGGER test_topup_credit_audit ON audit_log; DROP FUNCTION reject_test_topup_credit()") .execute(&db.pool).await?;
        }
    }
    assert_eq!(outbox::counts(&db.pool).await?.dead, 22);
    let audit: i64 =
        query_scalar("SELECT count(*) FROM audit_log WHERE action='wallet.top_up.denied'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(audit, 22);
    db.close().await
}

// Exercise the actual payment-intent FOR UPDATE, not a simulated slow handler.
async fn locked_topup(
    db: &Database,
) -> Result<(Uuid, sqlx::Transaction<'static, sqlx::Postgres>), Box<dyn std::error::Error>> {
    let account = Uuid::now_v7();
    let intent = Uuid::now_v7();
    query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'deadline@example.invalid',now(),'unused','active','en')")
        .bind(account).execute(&db.pool).await?;
    query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES($1,$2,'test',$3,250,'PLN','succeeded')")
        .bind(intent).bind(account).bind(intent.to_string()).execute(&db.pool).await?;
    query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id) VALUES($1,$2,'fixed',1234,250,'PLN',$3)")
        .bind(Uuid::now_v7()).bind(account).bind(intent).execute(&db.pool).await?;
    let payload = serde_json::to_string(&oteryn_payments::TopUpJob {
        intent_id: intent,
        account_id: account,
        amount: 250,
        currency: "PLN".into(),
    })?;
    let mut tx = db.pool.begin().await?;
    outbox::enqueue(
        &mut tx,
        "wallet.top_up",
        &payload,
        &intent.to_string(),
        OffsetDateTime::now_utc(),
        5,
    )
    .await?;
    tx.commit().await?;
    let mut lock = db.pool.begin().await?;
    query("SELECT id FROM payment_intents WHERE id=$1 FOR UPDATE")
        .bind(intent)
        .execute(&mut *lock)
        .await?;
    Ok((intent, lock))
}

fn topup_registry(db: &Database) -> Result<Registry, String> {
    let mut registry = Registry::default();
    registry.register(
        "wallet.top_up",
        Arc::new(crate::wallet_topup::Delivery {
            pool: db.pool.clone(),
            payments_enabled: true,
            wallet_enabled: true,
            capacity_refunds_enabled: false,
        }),
    )?;
    Ok(registry)
}

#[tokio::test]
async fn locked_topup_deadline_allows_later_batch_and_idempotent_retry() -> TestResult {
    let started = std::time::Instant::now();
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let (intent, lock) = locked_topup(&db).await?;
    let mut registry = topup_registry(&db)?;
    registry.execution_budget = Duration::from_millis(200);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), registry.batch(&db.pool)).await??,
        1
    );
    assert_eq!(outbox::counts(&db.pool).await?.running, 1);
    let counter = Arc::new(AtomicUsize::new(0));
    registry.register("later", Arc::new(Counter(counter.clone())))?;
    db.enqueue("later", "later", 5).await?;
    assert_eq!(registry.batch(&db.pool).await?, 1);
    assert_eq!(counter.load(Ordering::SeqCst), 1);
    // The cancelled transaction must not resume and credit after this unlock.
    lock.rollback().await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let entries: i64 = query_scalar("SELECT count(*) FROM wallet_entries")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(
        entries, 0,
        "cancelled delivery must never resume after unlock"
    );
    query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE kind='wallet.top_up'")
        .execute(&db.pool)
        .await?;
    registry.execution_budget = Duration::from_secs(5);
    registry.batch(&db.pool).await?;
    let entries: i64 = query_scalar("SELECT count(*) FROM wallet_entries WHERE operation_id=$1")
        .bind(intent)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(entries, 1);
    assert_eq!(outbox::counts(&db.pool).await?.done, 2);
    db.close().await?;
    eprintln!(
        "PG locked_topup_deadline_allows_later_batch_and_idempotent_retry duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn shutdown_budget_cancels_locked_topup_and_leaves_retryable_lease() -> TestResult {
    let started = std::time::Instant::now();
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let (_, lock) = locked_topup(&db).await?;
    let mut registry = topup_registry(&db)?;
    registry.shutdown_budget = Duration::from_millis(100);
    let shutdown = tokio::sync::Notify::new();
    let control = async {
        // Observe the real lock wait before sending the shutdown signal.
        loop {
            let waiting: i64 = query_scalar("SELECT count(*) FROM pg_stat_activity WHERE application_name=$1 AND wait_event_type='Lock' AND query LIKE 'SELECT account_id,amount,currency,state FROM payment_intents%'").bind(&db.schema).fetch_one(&db.pool).await?;
            if waiting > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let signalled = std::time::Instant::now();
        shutdown.notify_one();
        Ok::<_, Box<dyn std::error::Error>>(signalled)
    };
    let (result, signalled) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            run_until(db.pool.clone(), registry, shutdown.notified(), Duration::from_millis(50), || {}),
            control
        )
    })
    .await?;
    result?;
    assert!(signalled?.elapsed() < Duration::from_secs(1));
    lock.rollback().await?;
    let entries: i64 = query_scalar("SELECT count(*) FROM wallet_entries")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(entries, 0);
    assert_eq!(outbox::counts(&db.pool).await?.running, 1);
    query("UPDATE outbox SET leased_until=now()-interval '1 second'")
        .execute(&db.pool)
        .await?;
    topup_registry(&db)?.batch(&db.pool).await?;
    assert_eq!(outbox::counts(&db.pool).await?.done, 1);
    db.close().await?;
    eprintln!(
        "PG shutdown_budget_cancels_locked_topup_and_leaves_retryable_lease duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn sixteen_locked_topups_finish_after_heartbeat_with_exhausted_handler_pool() -> TestResult {
    let started = std::time::Instant::now();
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let (intent, lock) = locked_topup(&db).await?;
    let payload: String =
        query_scalar("SELECT payload::text FROM outbox WHERE kind='wallet.top_up'")
            .fetch_one(&db.pool)
            .await?;
    for index in 1..16 {
        let mut tx = db.pool.begin().await?;
        outbox::enqueue(
            &mut tx,
            "wallet.top_up",
            &payload,
            &format!("saturation-{index}"),
            OffsetDateTime::now_utc(),
            5,
        )
        .await?;
        tx.commit().await?;
    }
    let handlers = db
        .pool
        .options()
        .clone()
        .max_connections(16)
        // Open the handler connections before the lock-wait budgets begin.
        .min_connections(16)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with((*db.pool.connect_options()).clone())
        .await?;
    let mut registry = Registry {
        heartbeat_interval: Duration::from_millis(100),
        ..Default::default()
    };
    registry.register(
        "wallet.top_up",
        Arc::new(crate::wallet_topup::Delivery {
            pool: handlers.clone(),
            payments_enabled: true,
            wallet_enabled: true,
            capacity_refunds_enabled: false,
        }),
    )?;
    let unlock = async {
        loop {
            let waiting: i64 = query_scalar("SELECT count(*) FROM pg_stat_activity WHERE application_name=$1 AND wait_event_type='Lock' AND query LIKE 'SELECT account_id,amount,currency,state FROM payment_intents%'")
                .bind(&db.schema).fetch_one(&db.pool).await?;
            if waiting == 16 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let baseline: time::OffsetDateTime =
            query_scalar("SELECT max(leased_until) FROM outbox WHERE state='running'")
                .fetch_one(&db.pool)
                .await?;
        let renewal = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let renewed: i64 = query_scalar(
                    "SELECT count(*) FROM outbox WHERE state='running' AND leased_until > $1",
                )
                .bind(baseline)
                .fetch_one(&db.pool)
                .await?;
                if renewed == 16 {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        lock.rollback().await?;
        assert!(
            renewal.is_ok(),
            "heartbeat must successfully extend all sixteen live leases before releasing handlers"
        );
        renewal??;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (batch, unlock) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(registry.batch(&handlers), unlock)
    })
    .await?;
    unlock?;
    assert_eq!(batch?, 16);
    assert_eq!(outbox::counts(&db.pool).await?.done, 16);
    let entries: i64 = query_scalar("SELECT count(*) FROM wallet_entries WHERE operation_id=$1")
        .bind(intent)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(entries, 1);
    db.enqueue("wallet.top_up", "later", 1).await?;
    assert_eq!(registry.batch(&handlers).await?, 1);
    handlers.close().await;
    db.close().await?;
    eprintln!(
        "PG sixteen_locked_topups_finish_after_heartbeat_with_exhausted_handler_pool duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn handler_finishes_while_renewal_waits_for_capacity() -> TestResult {
    let started_at = std::time::Instant::now();
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    db.enqueue("gated", "renewal-pending", 5).await?;
    let job = outbox::claim(&db.pool, 1, 60)
        .await?
        .pop()
        .ok_or("job missing")?;
    let leases = db
        .pool
        .options()
        .clone()
        .max_connections(1)
        .min_connections(0)
        .connect_with((*db.pool.connect_options()).clone())
        .await?;
    let held = leases.acquire().await?;
    let renewal_started = tokio::sync::Notify::new();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let handler = Arc::new(GatedHandler {
        started: started.clone(),
        release: release.clone(),
    });
    let control = async {
        started.notified().await;
        renewal_started.notified().await;
        assert_eq!(
            leases.num_idle(),
            0,
            "renewal must wait for exhausted capacity"
        );
        release.notify_one();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            execute_observed(
                &db.pool,
                &leases,
                job,
                Some(handler),
                Duration::from_millis(100),
                || renewal_started.notify_one(),
            ),
            control
        )
    })
    .await?;
    result?;
    assert_eq!(outbox::counts(&db.pool).await?.done, 1);
    drop(held);
    leases.close().await;
    db.close().await?;
    eprintln!(
        "PG handler_finishes_while_renewal_waits_for_capacity duration={:.3}s",
        started_at.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn short_job_finishes_on_its_claimed_lease() -> TestResult {
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    db.enqueue("gated", "short", 5).await?;
    let job = outbox::claim(&db.pool, 1, 60)
        .await?
        .pop()
        .ok_or("job missing")?;
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let handler = Arc::new(GatedHandler {
        started: started.clone(),
        release: release.clone(),
    });
    let renewals = std::sync::atomic::AtomicUsize::new(0);
    let control = async {
        started.notified().await;
        // The job waits here while the database answers, longer than one poll.
        let running: i64 = query_scalar("SELECT count(*) FROM outbox WHERE state='running'")
            .fetch_one(&db.pool)
            .await?;
        release.notify_one();
        Ok::<_, sqlx::Error>(running)
    };
    let (result, running) = tokio::join!(
        execute_observed(
            &db.pool,
            &db.pool,
            job,
            Some(handler),
            Duration::from_secs(15),
            || {
                renewals.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            },
        ),
        control
    );
    result?;
    assert_eq!(running?, 1);
    assert_eq!(renewals.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(outbox::counts(&db.pool).await?.done, 1);
    db.close().await
}

#[tokio::test]
async fn postgres_journal_registry_expires_and_erases_lifecycle_payloads() -> TestResult {
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    let transferred = Uuid::now_v7();
    query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,'journal@example.test','x','active','en')").bind(account).execute(&db.pool).await?;
    // Payload rows represent each retention class and an unexpired sibling.
    for (key, family, progress, expired) in [
        ("bank", "BANK", false, true),
        ("login", "game_login", true, true),
        ("stamina", "stamina", true, true),
        ("live", "stamina", true, false),
    ] {
        query("INSERT INTO pd_streams(stream_key,authority,account_id,family,progress) VALUES($1,'journal-test',$2,$3,$4)").bind(key).bind(account.to_string()).bind(family).bind(progress).execute(&db.pool).await?;
        let record: serde_json::Value = serde_json::from_str(if family == "BANK" {
            include_str!(
                "../../../../docs/contracts/fixtures/game-journal-items-v1/record-bank-entry.valid.json"
            )
        } else {
            include_str!(
                "../../../../docs/contracts/fixtures/game-journal-progress-v1/record-stamina.valid.json"
            )
        })?;
        let payload = if family == "game_login" {
            include_bytes!("../../../../docs/contracts/fixtures/game-journal-progress-v1/payload-game-login.valid.json").to_vec()
        } else {
            serde_json::to_vec(&record["payload"])?
        };
        query("INSERT INTO pd_records(stream_key,source_revision,authority,recovery_generation,record_id,entity_key,character_id,scope_key,kind,occurred_ms,coverage_ms,digest,payload,expires_ms) VALUES($1,1,'journal-test','3',$1,$1,$2,'test','UPSERT',0,0,decode(repeat('00',32),'hex'),$4,CASE WHEN $3 THEN 0 ELSE 9000000000000 END)").bind(key).bind(character.to_string()).bind(expired).bind(payload).execute(&db.pool).await?;
    }
    let mut registry = Registry::default();
    register_journal_cleanup(&mut registry, &db.pool)?;
    registry.schedule(&db.pool).await?;
    assert_eq!(registry.batch(&db.pool).await?, 1);
    assert_eq!(
        query_scalar::<_, i64>("SELECT count(*) FROM pd_records WHERE payload IS NOT NULL")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    for (key, subject) in [
        ("transferred", Some(transferred.to_string())),
        ("account", None),
    ] {
        query("INSERT INTO pd_records SELECT stream_key,2,'journal-test','3',$1,$1,$2,scope_key,kind,occurred_ms,coverage_ms,digest,payload,expires_ms FROM pd_records WHERE stream_key='live' AND source_revision=1")
            .bind(key).bind(subject).execute(&db.pool).await?;
        // Distinct revisions in the same stream retain independent subjects.
        query("UPDATE pd_records SET source_revision=3 WHERE record_id='transferred'")
            .execute(&db.pool)
            .await?;
    }
    // A scheduled deletion is not terminal and must retain current payloads.
    query("INSERT INTO character_service_states(account_id,character_id,epoch,revision,character_revision,snapshot_json) VALUES($1,$2,1,1,'1','{\"lifecycle\":\"DELETION_PENDING\"}')").bind(account).bind(character).execute(&db.pool).await?;
    assert_eq!(
        query_scalar::<_, i64>("SELECT count(*) FROM pd_erasure_jobs")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    query("UPDATE character_service_states SET snapshot_json='{\"lifecycle\":\"DELETED\"}',revision=2").execute(&db.pool).await?;
    db.enqueue("cleanup.journal-payloads", "character-erasure", 3)
        .await?;
    registry.batch(&db.pool).await?;
    assert_eq!(
        query_scalar::<_, i64>("SELECT count(*) FROM pd_records WHERE payload IS NOT NULL")
            .fetch_one(&db.pool)
            .await?,
        2
    );
    assert_eq!(
        query_scalar::<_, i64>("SELECT count(*) FROM pd_deleted_scopes")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    // The same authoritative handoff also covers transfers and account closure.
    query("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json,receipt_json,state) VALUES($1,$1,'transfer','TransferCharacterOwnership',$2,$3,'{}','{}',json_build_object('outcome','COMMITTED','from_account_id',$2::text,'character_id',$4::text)::text,'TERMINAL')").bind(Uuid::now_v7()).bind(account).bind(Uuid::now_v7()).bind(transferred).execute(&db.pool).await?;
    db.enqueue("cleanup.journal-payloads", "transfer-erasure", 3)
        .await?;
    registry.batch(&db.pool).await?;
    assert_eq!(
        query_scalar::<_, i64>("SELECT count(*) FROM pd_records WHERE payload IS NOT NULL")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        query_scalar::<_, i64>("SELECT count(*) FROM pd_erasure_jobs")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    db.enqueue("cleanup.journal-payloads", "account-erasure", 3)
        .await?;
    registry.batch(&db.pool).await?;
    assert_eq!(
        query_scalar::<_, i64>("SELECT count(*) FROM pd_streams WHERE NOT erased")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    assert_eq!(
        query_scalar::<_, i64>("SELECT count(*) FROM pd_erasure_jobs")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    db.close().await?;
    eprintln!(
        "postgres_journal_registry_expires_and_erases_lifecycle_payloads duration={:?}",
        started.elapsed()
    );
    Ok(())
}

#[test]
fn audit02_credentials_only_delivers_password_notification() -> TestResult {
    if std::env::var_os("A2_CREDENTIALS_ONLY_CHILD").is_some() {
        return tokio::runtime::Runtime::new()?.block_on(credentials_only_delivery());
    }
    for credentials_enabled in ["true", "false"] {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "worker::tests::audit02_credentials_only_delivers_password_notification",
                "--nocapture",
            ])
            .env("A2_CREDENTIALS_ONLY_CHILD", "1")
            .env("OTERYN_ACCOUNT_CREDENTIALS", credentials_enabled)
            .env("OTERYN_ACCOUNT_LOGIN", "false")
            .env("OTERYN_ACCOUNT_SESSIONS", "false")
            .env("OTERYN_ACCOUNT_PASSKEYS", "false")
            .env("OTERYN_SMTP_HOST", "localhost")
            .env("OTERYN_SMTP_USERNAME", "test-sender")
            .env("OTERYN_SMTP_PASSWORD", "test-smtp-password")
            .env("OTERYN_SMTP_FROM", "security@example.test")
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
    }
    Ok(())
}
async fn credentials_only_delivery() -> TestResult {
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id: Uuid = query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('credential-notify@example.test',$1,'active','en',now()) RETURNING id")
        .bind(oteryn_identity::password::hash("current test password")?).fetch_one(&db.pool).await?;
    let session = vec![21u8; 32];
    query("INSERT INTO web_sessions(id_hash,account_id,authorization_generation,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) SELECT $1,$2,native_security_generation,repeat('c',64),'test',now()+interval '1 hour',now()+interval '1 day' FROM accounts WHERE id=$2").bind(&session).bind(id).execute(&db.pool).await?;
    // Complete, empty breach-cache range for the replacement password's SHA-1 prefix.
    query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES('287B4',ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())").execute(&db.pool).await?;
    let credentials = oteryn_identity::credentials::Credentials {
        pool: db.pool.clone(),
        enabled: true,
        revoker: Arc::new(oteryn_identity::credentials::TransactionalRevoker),
        notifications: Arc::new(
            oteryn_identity::sessions::security_notifications(db.pool.clone())
                .map_err(|e| e.to_string())?,
        ),
    };
    assert_eq!(
        credentials
            .change(
                &session,
                oteryn_identity::credentials::PasswordChange {
                    current_password: "current test password".into(),
                    password: "replacement test password".into(),
                    password_confirmation: "replacement test password".into(),
                    step_up: String::new(),
                }
            )
            .await?,
        oteryn_identity::credentials::Outcome::Changed
    );
    let mut delivery = crate::sessions_http::delivery(db.pool.clone())?
        .ok_or("credentials producer has no notification consumer")?;
    let sender = Arc::new(oteryn_notify::CaptureSender::default());
    delivery.sender = sender.clone();
    let mut registry = Registry::default();
    register_security_notifications(&mut registry, db.pool.clone())?;
    *registry
        .handlers
        .get_mut(oteryn_notify::EMAIL_JOB)
        .ok_or("production registry omitted notify.email")? = Arc::new(delivery);
    assert_eq!(registry.batch(&db.pool).await?, 1);
    {
        let emails = sender.emails.lock().map_err(|e| e.to_string())?;
        assert_eq!(emails.len(), 1);
        assert_eq!(emails[0].recipient, "credential-notify@example.test");
        assert!(emails[0].subject.to_lowercase().contains("password"));
    }
    let failed: i64 =
        query_scalar("SELECT count(*) FROM outbox WHERE state<>'done' OR last_error IS NOT NULL")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(failed, 0);
    eprintln!(
        "audit02_credentials_only_delivers_password_notification duration: {:?}",
        started.elapsed()
    );
    db.close().await
}

#[tokio::test]
async fn scheduling_conflict_has_a_deadline_and_closes_blocked_session() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let mut blocker = db.pool.begin().await?;
    // A long slot avoids crossing the schedule boundary during this test.
    query("INSERT INTO outbox(kind,payload,idempotency_key) VALUES('blocked','{}','schedule:' || floor(extract(epoch FROM now()) / 2000000000)::text)")
        .execute(&mut *blocker).await?;
    let mut registry = Registry {
        execution_budget: Duration::from_millis(150),
        ..Registry::default()
    };
    registry.cleanup("blocked", 2_000_000_000, Arc::new(Counter(Arc::default())))?;
    let start = std::time::Instant::now();
    let error = tokio::time::timeout(Duration::from_secs(2), registry.schedule(&db.pool))
        .await?
        .err()
        .ok_or("conflicting schedule must time out")?;
    assert!(error.to_string().contains("scheduling deadline"));
    assert!(start.elapsed() >= Duration::from_millis(150));
    // Cancellation must terminate the database session while its blocker is
    // still held, rather than leave a query waiting in a pooled connection.
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let waiting: i64 = query_scalar("SELECT count(*) FROM pg_stat_activity WHERE application_name=$1 AND wait_event_type='Lock'")
                .bind(&db.schema).fetch_one(&db.admin).await?;
            if waiting == 0 { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, outbox::Error>(())
    }).await??;
    blocker.rollback().await?;
    assert_eq!(
        query_scalar::<_, i64>("SELECT count(*) FROM outbox WHERE kind='blocked'")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    db.close().await
}

#[tokio::test]
async fn claiming_table_lock_has_a_deadline_and_closes_blocked_session() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let mut blocker = db.pool.begin().await?;
    query("LOCK TABLE outbox IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await?;
    let registry = Registry {
        execution_budget: Duration::from_millis(150),
        ..Registry::default()
    };
    let start = std::time::Instant::now();
    let error = tokio::time::timeout(Duration::from_secs(2), registry.batch(&db.pool))
        .await?
        .err()
        .ok_or("table lock must time out")?;
    assert!(error.to_string().contains("claiming deadline"));
    assert!(start.elapsed() >= Duration::from_millis(150));
    // Cancellation must terminate the database session while its blocker is
    // still held, rather than leave a query waiting in a pooled connection.
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let waiting: i64 = query_scalar("SELECT count(*) FROM pg_stat_activity WHERE application_name=$1 AND wait_event_type='Lock'")
                .bind(&db.schema).fetch_one(&db.admin).await?;
            if waiting == 0 { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, outbox::Error>(())
    }).await??;
    blocker.rollback().await?;
    assert_eq!(
        query_scalar::<_, i64>("SELECT count(*) FROM outbox WHERE state='running'")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    db.close().await
}

struct LockingPaymentAccounts;
impl oteryn_payments::AccountReader for LockingPaymentAccounts {
    async fn state(
        &self,
        _: Uuid,
    ) -> Result<oteryn_payments::AccountState, oteryn_payments::Error> {
        Ok(oteryn_payments::AccountState::Unknown)
    }
    async fn state_in(
        &self,
        connection: &mut sqlx::PgConnection,
        account: Uuid,
    ) -> Result<oteryn_payments::AccountState, oteryn_payments::Error> {
        let active: Option<bool> =
            query_scalar("SELECT status='active' FROM accounts WHERE id=$1 FOR SHARE")
                .bind(account)
                .fetch_optional(connection)
                .await?;
        Ok(if active == Some(true) {
            oteryn_payments::AccountState::Active
        } else {
            oteryn_payments::AccountState::Unknown
        })
    }
}

#[tokio::test]
async fn lock_order_topup_and_refund_prepare_account_before_intent() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let mut inversions = Vec::new();
    for refund in [false, true] {
        let db = Database::new()
            .await?
            .ok_or("PostgreSQL required for lock-order regression")?;
        let (intent, lock) = locked_topup(&db).await?;
        lock.rollback().await?;
        let account: Uuid = query_scalar("SELECT account_id FROM payment_intents WHERE id=$1")
            .bind(intent)
            .fetch_one(&db.pool)
            .await?;
        let payload: String =
            query_scalar("SELECT payload::text FROM outbox WHERE kind='wallet.top_up'")
                .fetch_one(&db.pool)
                .await?;
        let mut writer = db.pool.begin().await?;
        let blocker: i32 = query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *writer)
            .await?;
        query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(account)
            .execute(&mut *writer)
            .await?;
        let pool = db.pool.clone();
        let effect = tokio::spawn(async move {
            if refund {
                let provider =
                    oteryn_payments::TestProvider::new(&[5; 32]).map_err(|e| e.to_string())?;
                let event = oteryn_payments::PaymentEvent {
                    event_id: "ordered-refund".into(),
                    intent_id: intent,
                    provider_reference: intent.to_string(),
                    amount: oteryn_payments::Amount {
                        minor_units: 250,
                        currency: "PLN".into(),
                    },
                    state: oteryn_payments::IntentState::Refunded,
                };
                let raw = serde_json::to_vec(&event).map_err(|e| e.to_string())?;
                let signature = provider.sign(&raw).map_err(|e| e.to_string())?;
                oteryn_payments::Payments::new(
                    pool,
                    provider,
                    LockingPaymentAccounts,
                    oteryn_payments::PaymentFlags { enabled: true },
                )
                .webhook(&raw, &signature)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
            } else {
                crate::wallet_topup::Delivery {
                    pool,
                    payments_enabled: true,
                    wallet_enabled: true,
                    capacity_refunds_enabled: false,
                }
                .run(&Job {
                    id: Uuid::now_v7(),
                    kind: "wallet.top_up".into(),
                    payload,
                    attempts: 1,
                })
                .await
                .map_err(|e| e.to_string())
            }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let waiting: bool = query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND wait_event_type='Lock')")
                    .bind(blocker).fetch_one(&db.pool).await?;
                if waiting { return Ok::<_, sqlx::Error>(()); }
                tokio::task::yield_now().await;
            }
        }).await.map_err(|_| "payment effect did not reach observable account wait within 2 seconds")??;
        query("SET LOCAL lock_timeout='250ms'")
            .execute(&mut *writer)
            .await?;
        let intent_lock = query("SELECT id FROM payment_intents WHERE id=$1 FOR UPDATE")
            .bind(intent)
            .execute(&mut *writer)
            .await;
        writer.rollback().await?;
        let outcome = tokio::time::timeout(Duration::from_secs(4), effect)
            .await
            .map_err(|_| "payment effect did not finish after account release")??;
        if intent_lock.is_err() {
            inversions.push((refund, format!("{intent_lock:?}")));
        }
        db.close().await?;
        outcome.map_err(std::io::Error::other)?;
    }
    assert!(
        inversions.is_empty(),
        "payment effects retained intents before account waits: {inversions:?}"
    );
    Ok(())
}

#[tokio::test]
async fn disabled_consumers_preserve_approved_refund_and_resume_once() -> TestResult {
    const RECEIVER: &str = "OTERYN_AUDIT3_REFUND_RECEIVER";
    const APPROVAL: &str = "OTERYN_AUDIT3_REFUND_APPROVAL";
    const TEST_KEY: &str = "audit3-only-browser-refund-key-012";
    // Isolate the paused worker and the receiver-enabled approval from parallel tests.
    let test = "worker::tests::disabled_consumers_preserve_approved_refund_and_resume_once";
    if std::env::var_os(RECEIVER).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", test, "--nocapture"])
            .env(RECEIVER, "1")
            .env("OTERYN_ENV", "testing")
            .env("OTERYN_SHOP_ENABLED", "true")
            .env("OTERYN_SHOP_TOP_UPS_ENABLED", "true")
            .env("OTERYN_SHOP_TEST_PAYMENTS_ENABLED", "true")
            .env("OTERYN_SHOP_TEST_PAYMENT_KEY", TEST_KEY)
            .env("OTERYN_WALLET_ENABLED", "false")
            .env("OTERYN_REFUNDS_ENABLED", "false")
            .output()?;
        assert!(
            output.status.success(),
            "paused refund fixture failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return Ok(());
    }
    if let Ok(schema) = std::env::var("OTERYN_AUDIT3_REFUND_SCHEMA") {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let pool = outbox::PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |connection, _| {
                let schema = schema.clone();
                Box::pin(async move {
                    query("SELECT set_config('search_path', $1, false)")
                        .bind(schema)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        if let Ok(approval) = std::env::var(APPROVAL) {
            let [staff, approver, intent, operation] = serde_json::from_str(&approval)?;
            approve_paused_browser_refund(&pool, TEST_KEY, staff, approver, intent, operation)
                .await?;
        } else {
            let registry = configured(pool.clone()).await?;
            assert!(registry.handlers.contains_key("commerce.refund"));
            assert!(registry.handlers.contains_key("operations.refresh-statistics"));
            registry.batch(&pool).await?;
            registry.batch(&pool).await?;
        }
        pool.close().await;
        return Ok(());
    }
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let staff = Uuid::now_v7();
    let approver = Uuid::now_v7();
    let buyer = Uuid::now_v7();
    for id in [staff, approver, buyer] {
        query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES ($1,$2,'test-only','active',now(),'en')")
            .bind(id).bind(format!("{id}@example.test")).execute(&db.pool).await?;
    }
    for id in [staff, approver] {
        query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
            .bind(id).execute(&db.pool).await?;
    }
    let intent = Uuid::now_v7();
    query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES ($1,$2,'test',$3,100,'PLN','succeeded')")
        .bind(intent).bind(buyer).bind(format!("test:{intent}")).execute(&db.pool).await?;
    query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id) VALUES(uuidv7(),$1,'fixed',100,100,'PLN',$2)")
        .bind(buyer).bind(intent).execute(&db.pool).await?;
    let operation = Uuid::now_v7();
    // The receiver requires Wallet and Payments, which would also register
    // wallet.top_up in the process that exercises the paused worker.
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test, "--nocapture"])
        .env("OTERYN_AUDIT3_REFUND_SCHEMA", &db.schema)
        .env(APPROVAL, serde_json::to_string(&[staff, approver, intent, operation])?)
        .env("OTERYN_WALLET_ENABLED", "true")
        .env("OTERYN_PAYMENTS_ENABLED", "true")
        .output()?;
    if !output.status.success() {
        return Err(format!("browser refund approval failed: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    let registry = configured(db.pool.clone()).await?;
    assert!(
        registry.disabled.iter().any(|k| k == "commerce.refund"),
        "run this regression with refunds disabled"
    );
    // Exercise every conditionally absent consumer, including a final-attempt
    // expired lease: disabled kinds must be excluded from exhaustion cleanup too.
    for kind in [
        "wallet.top_up",
        "email.password-reset",
        "email.verify",
        oteryn_admin::staff_invites::MAIL_KIND,
        "operations.refresh-statistics",
        "email.account_exists",
        "notify.email",
        "bazaar.authority",
        "league.ingest",
        "identity.account-closure-audit",
        "identity.email-change",
        "admin.control.expire",
    ] {
        assert_eq!(
            registry.disabled.iter().any(|disabled| disabled == kind),
            kind != "identity.account-closure-audit",
            "unexpected default availability for {kind}"
        );
        db.enqueue(kind, "disabled", 1).await?;
    }
    // Disabled work exceeding the claim batch must not starve unknown-kind
    // rejection or other enabled deliveries.
    for i in 0..20 {
        db.enqueue("email.account_exists", &format!("backlog-{i}"), 1)
            .await?;
    }
    query("UPDATE outbox SET state='running', attempts=max_attempts, leased_until=now()-interval '1 second' WHERE kind='email.verify'")
        .execute(&db.pool).await?;
    db.enqueue("unknown.audit3", "unknown", 1).await?;
    for _ in 0..3 {
        registry.batch(&db.pool).await?;
    }
    let audit_state: String =
        query_scalar("SELECT state FROM outbox WHERE kind='identity.account-closure-audit'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(audit_state, "done");
    let refund: (String, i32) =
        outbox::query_as("SELECT state,attempts FROM outbox WHERE kind='commerce.refund'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(refund, ("pending".into(), 0));
    let invite: (String, i32) = outbox::query_as("SELECT state,attempts FROM outbox WHERE kind=$1")
        .bind(oteryn_admin::staff_invites::MAIL_KIND)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(invite, ("pending".into(), 0));
    let statistics: (String, i32) = outbox::query_as(
        "SELECT state,attempts FROM outbox WHERE kind='operations.refresh-statistics'",
    ).fetch_one(&db.pool).await?;
    assert_eq!(statistics, ("pending".into(), 0));
    let dead: i64 =
        query_scalar("SELECT count(*) FROM outbox WHERE state='dead' AND kind<>'unknown.audit3'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(dead, 0);
    assert_eq!(outbox::counts(&db.pool).await?.dead, 1);
    let key_file = tempfile::NamedTempFile::new()?;
    std::fs::write(key_file.path(), TEST_KEY)?;
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test, "--nocapture"])
        .env("OTERYN_AUDIT3_REFUND_SCHEMA", &db.schema)
        .env("OTERYN_ADMIN_COMMERCE", "true")
        .env("OTERYN_ADMIN_PANEL", "true")
        .env("OTERYN_REFUNDS_ENABLED", "true")
        .env("OTERYN_PAYMENTS_ENABLED", "true")
        .env("OTERYN_ENV", "testing")
        .env("OTERYN_COMMERCE_TEST_PROVIDER_KEY_FILE", key_file.path())
        .output()?;
    assert!(
        output.status.success(),
        "configured refund worker failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dispatched: i64 =
        query_scalar("SELECT count(*) FROM audit_log WHERE action='commerce.refund.dispatched'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(dispatched, 1);
    let state: String = query_scalar("SELECT state FROM outbox WHERE kind='commerce.refund'")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(state, "done");
    let statistics: (String, i32) = outbox::query_as(
        "SELECT state,attempts FROM outbox WHERE kind='operations.refresh-statistics'",
    ).fetch_one(&db.pool).await?;
    assert_eq!(statistics, ("done".into(), 1));
    assert!(matches!(
        crate::account_lifecycle_http::request_test_termination(&db.pool, buyer).await?,
        Err(oteryn_identity::termination::Error::UnknownState)
    ));
    let provider = oteryn_payments::TestProvider::new(TEST_KEY.as_bytes())?;
    let payments = oteryn_payments::Payments::new(
        db.pool.clone(), provider.clone(), crate::shop_web::Accounts(db.pool.clone()),
        oteryn_payments::PaymentFlags { enabled: true },
    );
    let refund = serde_json::to_vec(&oteryn_payments::PaymentEvent {
        event_id: "verified-refund".into(),
        intent_id: intent,
        provider_reference: format!("test:{intent}"),
        amount: oteryn_payments::Amount { minor_units: 100, currency: "PLN".into() },
        state: oteryn_payments::IntentState::Refunded,
    })?;
    payments.webhook(&refund, &provider.sign(&refund)?).await?;
    crate::account_lifecycle_http::request_test_termination(&db.pool, buyer).await??;

    db.close().await?;
    eprintln!(
        "PG disabled_consumers_preserve_approved_refund_and_resume_once duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

async fn approve_paused_browser_refund(
    pool: &PgPool,
    signing_key: &str,
    staff: Uuid,
    approver: Uuid,
    intent: Uuid,
    operation: Uuid,
) -> TestResult {
    use oteryn_admin::commerce::*;
    let adapter = TestPaymentAdapter::new(
        pool.clone(),
        oteryn_payments::TestProvider::new(signing_key.as_bytes())?,
        oteryn_payments::PaymentFlags { enabled: true },
    );
    let flags = Flags {
        enabled: true,
        payments: true,
        refunds: true,
        premium: false,
        wallet: false,
    };
    let service = Commerce::new(
        pool.clone(),
        oteryn_admin::web::PortalIdentity::configured(pool.clone()),
        domain_effects(
            pool.clone(),
            flags,
            Some(adapter),
            oteryn_store::purchase::Settings::default(),
        ),
        flags,
    );
    let staff_proof = crate::test_staff::proof(pool, staff).await.ok();
    let approver_proof = crate::test_staff::proof(pool, approver).await.ok();
    let context = |account| oteryn_admin::rbac::CheckContext {
        account,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: if account == staff {
            staff_proof
        } else {
            approver_proof
        },
    };
    service
        .submit(
            context(staff),
            Request {
                request_id: operation,
                target: intent,
                reason: "Approved customer refund request".into(),
                command: Command::Refund,
            },
        )
        .await?;
    service.approve(context(approver), operation).await?;
    Ok(())
}

#[tokio::test]
async fn configured_token_cleanup_preserves_live_tokens_and_resend_window() -> TestResult {
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account: Uuid = query_scalar("INSERT INTO accounts(email,password_hash,locale) VALUES ('cleanup@example.test','test-only','en') RETURNING id")
        .fetch_one(&db.pool).await?;
    // Old expired, old consumed, live, and recently consumed respectively.
    for (byte, expired, consumed, recent) in [
        (1u8, true, false, false),
        (2, false, true, false),
        (3, false, false, false),
        (4, false, true, true),
    ] {
        query("INSERT INTO account_email_tokens(token_hash,account_id,purpose,expires_at,used_at,created_at,updated_at) VALUES ($1,$2,'verify_email',now()+make_interval(secs=>$3),CASE WHEN $4 THEN now()-make_interval(secs=>$5) ELSE NULL END,now()-make_interval(secs=>$5),now()-make_interval(secs=>$5))")
            .bind(vec![byte;32]).bind(account).bind(if expired { -1.0 } else { 86400.0 })
            .bind(consumed).bind(if recent { 0.0 } else { 120.0 }).execute(&db.pool).await?;
    }
    let registry = configured(db.pool.clone()).await?;
    db.enqueue("cleanup.tokens", "cleanup", 5).await?;
    registry.batch(&db.pool).await?;
    let hashes: Vec<Vec<u8>> =
        query_scalar("SELECT token_hash FROM account_email_tokens ORDER BY token_hash")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(hashes, vec![vec![3; 32], vec![4; 32]]);
    assert!(
        !oteryn_identity::verify::resend(&db.pool, account).await?,
        "cleanup must preserve the resend throttle"
    );
    assert_eq!(outbox::counts(&db.pool).await?.done, 1);
    db.close().await?;
    eprintln!(
        "PG configured_token_cleanup_preserves_live_tokens_and_resend_window duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn terminal_refusal_releases_topup() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (intent, mut tx) = locked_topup(&db).await?;
    let op = Uuid::now_v7();
    query("INSERT INTO commerce_operations(id,actor_id,target_id,command,reason_sha256,requires_approval,result) VALUES($1,$2,$3,'{}',repeat('0',64),false,jsonb_build_object('refund_outcome','refused'::text))").bind(op).bind(Uuid::now_v7()).bind(intent).execute(&mut *tx).await?;
    query("INSERT INTO commerce_refunds(operation_id,intent_id,account_id,amount,currency,provider) SELECT $1,id,account_id,amount,currency,provider FROM payment_intents WHERE id=$2").bind(op).bind(intent).execute(&mut *tx).await?;
    tx.commit().await?;
    topup_registry(&db)?.batch(&db.pool).await?;
    let credited: bool = query_scalar(
        "SELECT EXISTS(SELECT 1 FROM wallet_operations WHERE id=$1 AND kind='top_up')",
    )
    .bind(intent)
    .fetch_one(&db.pool)
    .await?;
    assert!(credited, "terminal refusal blocked wallet credit");
    db.close().await
}

#[tokio::test]
async fn expired_token_keeps_latest_resend_cooldown() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let account: Uuid = query_scalar("INSERT INTO accounts(email,password_hash,locale,status) VALUES ('recent@example.test','unused','en','pending_verification') RETURNING id").fetch_one(&db.pool).await?;
    query("INSERT INTO account_email_tokens(token_hash,account_id,purpose,expires_at,created_at,updated_at) VALUES (sha256('recent'),$1,'verify_email',now()-interval '1 second',now()-interval '24 hours 1 second',now()-interval '2 seconds')").bind(account).execute(&db.pool).await?;
    TokenCleanup(db.pool.clone()).clean().await?;
    let resent = oteryn_identity::verify::resend(&db.pool, account).await?;
    db.close().await?;
    assert!(!resent, "second resend within cooldown was accepted");
    Ok(())
}

#[tokio::test]
async fn scheduling_prunes_completed_legacy_slots() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    query("INSERT INTO outbox(kind,payload,idempotency_key,state) VALUES ('league.retention','{}','schedule:1','done'),('league.retention','{}','manual','done')").execute(&db.pool).await?;
    outbox::schedule(&db.pool, "league.retention", 1).await?;
    let keys: Vec<String> = query_scalar(
        "SELECT idempotency_key FROM outbox WHERE state='done' ORDER BY idempotency_key",
    )
    .fetch_all(&db.pool)
    .await?;
    db.close().await?;
    assert_eq!(keys, ["manual"], "legacy schedule history retained");
    Ok(())
}

#[tokio::test]
async fn delivered_checkout_releases_capacity() -> TestResult {
    let Some(db) = Database::new().await? else { return Ok(()) };
    let (intent, mut tx) = locked_topup(&db).await?;
    let account: Uuid = query_scalar("SELECT account_id FROM payment_intents WHERE id=$1")
        .bind(intent).fetch_one(&mut *tx).await?;
    query("INSERT INTO wallet_accounts(account_id) VALUES($1)").bind(account).execute(&mut *tx).await?;
    let existing = Uuid::now_v7();
    let balance = oteryn_wallet::MAX_BALANCE - 1234;
    query("INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'adjustment',$2,$3)")
        .bind(existing).bind(account).bind(balance).execute(&mut *tx).await?;
    query("INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta) VALUES($1,$2,$3,$4,0)")
        .bind(Uuid::now_v7()).bind(existing).bind(account).bind(balance).execute(&mut *tx).await?;
    assert_eq!(oteryn_wallet::incoming_capacity_with_topup_in(&mut tx,account,0).await?,1234, "pending checkout must reserve its package");
    tx.commit().await?;
    topup_registry(&db)?.batch(&db.pool).await?;
    let mut tx = db.pool.begin().await?;
    let credited: i64 = query_scalar("SELECT available_delta FROM wallet_entries WHERE operation_id=$1")
        .bind(intent).fetch_one(&mut *tx).await?;
    assert_eq!(credited,1234);
    assert_eq!(oteryn_wallet::incoming_capacity_with_topup_in(&mut tx,account,0).await?,0);
    tx.commit().await?;
    db.close().await
}

#[tokio::test]
async fn retention_login_history_schedule_handles_thousand_expirations_per_hour() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let registry = configured(db.pool.clone()).await?;
    let interval = registry.schedules["cleanup.game-logins"];
    assert!(
        3600 / interval * 512 >= 1000,
        "cleanup interval {interval}s"
    );
    db.close().await
}

#[tokio::test]
async fn retention_closure_audit_scheduled_with_game_disabled() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    assert!(!crate::account_closure::configured(db.pool.clone())?.game_enabled());
    let registry = configured(db.pool.clone()).await?;
    assert_eq!(
        registry.schedules.get("identity.account-closure-audit"),
        Some(&3600)
    );
    db.close().await
}

#[tokio::test]
async fn configured_death_retention_expires_malformed_rows_with_statistics_disabled() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    assert_ne!(std::env::var("PORTAL_STATS_ENABLED").as_deref(), Ok("true"));
    let character = Uuid::now_v7();
    query(r#"INSERT INTO stats_character_events (character_ref,day,kind,event_key,details) VALUES
        ($1,CURRENT_DATE-32,'death','old-invalid','{"occurred_at":"malformed","_statistics_epoch":"1"}'),
        ($1,CURRENT_DATE-31,'death','old-missing','{"_statistics_epoch":"1"}'),
        ($1,CURRENT_DATE,'death','recent-invalid','{"occurred_at":"malformed","_statistics_epoch":"1"}')"#)
        .bind(character).execute(&db.pool).await?;
    let registry = configured(db.pool.clone()).await?;
    assert_eq!(registry.schedules.get("stats.death-retention"), Some(&3600));
    let job = db.enqueue("stats.death-retention", "death-retention", 1).await?;
    assert_eq!(registry.batch(&db.pool).await?, 1);
    let state: String = query_scalar("SELECT state FROM outbox WHERE id=$1")
        .bind(job).fetch_one(&db.pool).await?;
    assert_eq!(state, "done");
    let remaining: Vec<String> = query_scalar("SELECT event_key FROM stats_character_events WHERE character_ref=$1 ORDER BY event_key")
        .bind(character).fetch_all(&db.pool).await?;
    assert_eq!(remaining, ["recent-invalid"]);
    db.close().await
}

#[tokio::test]
async fn configured_referral_job_commits_stalled_delivery_backoffs_before_deadline() -> TestResult {
    const TEST: &str = "worker::tests::configured_referral_job_commits_stalled_delivery_backoffs_before_deadline";
    if std::env::var_os("PORTAL_TEST_REFERRAL_SMTP_CHILD").is_none() {
        // The local server accepts TCP connections but never sends an SMTP greeting.
        let smtp = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", TEST, "--nocapture"])
            .env("PORTAL_TEST_REFERRAL_SMTP_CHILD", "1")
            .env("PORTAL_REFERRALS_ENABLED", "true")
            .env("OTERYN_ACCOUNT_EMAIL_CHANGE", "true")
            .env("OTERYN_MFA_KEY", "19".repeat(32))
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
            .env("OTERYN_SMTP_HOST", "127.0.0.1")
            .env("OTERYN_SMTP_TLS_MODE", "starttls")
            .env("OTERYN_SMTP_PORT", smtp.local_addr()?.port().to_string())
            .env("OTERYN_SMTP_USERNAME", "fake")
            .env("OTERYN_SMTP_PASSWORD", "fake")
            .env("OTERYN_MAIL_FROM", "sender@example.test")
            .env("OTERYN_SMTP_FROM", "sender@example.test")
            .output()?;
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        return Ok(());
    }
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    query("UPDATE referral_campaign_settings SET enabled=true").execute(&db.pool).await?;
    let inviter: Uuid = query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('inviter@example.test','unused','active','en',now()) RETURNING id")
        .fetch_one(&db.pool).await?;
    query("WITH invitations AS (
            INSERT INTO referral_email_invitations(inviter_id,recipient,kind)
            SELECT $1,'recipient-'||n||'@example.test','new' FROM generate_series(1,8) n
            RETURNING id,inviter_id
        ) INSERT INTO referral_email_attempts(invitation_id,inviter_id) SELECT id,inviter_id FROM invitations")
        .bind(inviter).execute(&db.pool).await?;
    query("WITH change AS (
        INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until)
        VALUES($1,'primary','inviter@example.test','new@example.test',decode(repeat('ab',32),'hex'),decode(repeat('cd',32),'hex'),false,now()+interval '1 day',now()+interval '2 days',now()+interval '30 days')
        RETURNING id
    ) INSERT INTO account_email_change_mail(change_id,recipient,subject,body)
      SELECT id,'change-'||n||'@example.test','Email change',
        E'Test body\n\nhttps://portal.example.test/email-change/confirm/' || lpad(to_hex(n),64,'0')
      FROM change CROSS JOIN generate_series(1,8) n")
      .bind(inviter).execute(&db.pool).await?;
    let registry = configured(db.pool.clone()).await?;
    use oteryn_identity::email_change::readiness::{self, Presence, Role};
    let origin = registry.email_change_origin.as_ref().ok_or("email change worker origin")?;
    let _web = Presence::start(db.pool.clone(), Role::Web, origin.clone());
    let _worker = Presence::start(db.pool.clone(), Role::Worker, origin.clone());
    tokio::time::timeout(Duration::from_secs(2), async {
        while !readiness::agreed(&db.pool, origin).await? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, sqlx::Error>(())
    })
    .await??;
    let referrals = db.enqueue("referrals.process", "stalled-smtp", 1).await?;
    let changes = db.enqueue("identity.email-change", "stalled-smtp", 1).await?;
    assert_eq!(registry.batch(&db.pool).await?, 2);
    let states: Vec<(String, String)> = outbox::query_as("SELECT kind,state FROM outbox WHERE id IN ($1,$2) ORDER BY kind")
        .bind(referrals).bind(changes).fetch_all(&db.pool).await?;
    assert_eq!(states, [
        ("identity.email-change".into(), "done".into()),
        ("referrals.process".into(), "done".into()),
    ]);
    let outcomes: Vec<(i64, i64)> = outbox::query_as("WITH attempts AS (
        SELECT 'referral' AS kind,delivery_attempts,delivered_at,next_attempt_at FROM referral_email_attempts
        UNION ALL
        SELECT 'change',delivery_attempts,delivered_at,next_attempt_at FROM account_email_change_mail
    ) SELECT
        count(*) FILTER (WHERE delivery_attempts=1 AND delivered_at IS NULL AND next_attempt_at>now()),
        count(*) FILTER (WHERE delivery_attempts=0 AND delivered_at IS NULL)
    FROM attempts GROUP BY kind").fetch_all(&db.pool).await?;
    assert_eq!(outcomes.len(), 2);
    for (deferred, untouched) in outcomes {
        assert!(deferred >= 3, "deferred {deferred}");
        assert_eq!(deferred + untouched, 8);
        assert!(untouched > 0);
    }
    db.close().await
}

#[tokio::test]
async fn termination_boundary_blocks_chargeback_hold_and_debt_after_release() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let account: Uuid = query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('chargeback@example.test','unused','active','en',now()) RETURNING id")
        .fetch_one(&db.pool).await?;
    oteryn_db::test_support::coin_chargeback_hold(&db.pool, account).await?;
    for held in [true, false] {
        if !held {
            query("DELETE FROM coin_purchase_holds WHERE account_id=$1")
                .bind(account).execute(&db.pool).await?;
        }
        assert!(matches!(
            crate::account_lifecycle_http::request_test_termination(&db.pool, account).await?,
            Err(oteryn_identity::termination::Error::UnknownState)
        ), "held={held}");
    }
    let mut tx = db.pool.begin().await?;
    query("INSERT INTO wallet_accounts(account_id) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(account).execute(&mut *tx).await?;
    query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(account).execute(&mut *tx).await?;
    let credit = Uuid::now_v7();
    query("INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'top_up',$2,10)")
        .bind(credit).bind(account).execute(&mut *tx).await?;
    oteryn_wallet::credit_in(&mut tx, credit, account, 10).await?;
    query("INSERT INTO coin_purchase_holds(account_id,order_id,reason) SELECT $1,order_id,'reversal_insufficient_balance' FROM coin_purchase_reversals WHERE payer_account_id=$1")
        .bind(account).execute(&mut *tx).await?;
    tx.commit().await?;
    assert!(matches!(
        crate::account_lifecycle_http::request_test_termination(&db.pool, account).await?,
        Err(oteryn_identity::termination::Error::UnknownState)
    ));
    db.close().await
}

#[tokio::test]
async fn unpaid_browser_credit_blocks_termination() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let account: Uuid = query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES ('uncredited@example.test','unused','active','en',now()) RETURNING id")
        .fetch_one(&db.pool).await?;
    let intent = Uuid::now_v7();
    query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES($2,$1,'test','checkout',100,'PLN','succeeded')").bind(account).bind(intent).execute(&db.pool).await?;
    query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,intended_payment_intent_id) VALUES(uuidv7(),$1,'test',100,100,'PLN',$2)").bind(account).bind(intent).execute(&db.pool).await?;
    assert!(matches!(
        crate::account_lifecycle_http::request_test_termination(&db.pool, account).await?,
        Err(oteryn_identity::termination::Error::UnknownState)
    ));
    db.close().await
}

#[tokio::test]
async fn configured_enforcement_alarm_reads_publication_and_current_results() -> TestResult {
    use oteryn_internal_api::canonical;
    use oteryn_support::sanctions::enforcement::{
        Command, Intent, Profile, Receipt, digest, ingest,
    };
    use tracing_subscriber::{Layer, layer::SubscriberExt};

    const KIND: &str = "support.enforcement-result-overdue";
    const LEGACY_KIND: &str = "support.enforcement.result-overdue";
    const ALARM: &str = "support.enforcement_result_overdue";
    const FLAG: &str = "PORTAL_GAME_ENFORCEMENT_ENABLED";
    const CHILD: &str = "PORTAL_TEST_ENFORCEMENT_ALARM_CHILD";
    const TEST: &str =
        "worker::tests::configured_enforcement_alarm_reads_publication_and_current_results";
    let mode = std::env::var(CHILD).ok();
    if mode.is_none() {
        if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
            eprintln!("SKIPPED PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(());
        }
        for mode in ["true", "off"] {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, mode)
                .env_remove(FLAG)
                .envs((mode == "true").then_some((FLAG, mode)))
                .output()?;
            assert!(
                output.status.success(),
                "flag {mode}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return Ok(());
    }

    #[derive(Clone, Default)]
    struct Alarms(Arc<std::sync::Mutex<Vec<String>>>);
    impl<S: tracing::Subscriber> Layer<S> for Alarms {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if event.metadata().name() == ALARM
                && let Ok(mut alarms) = self.0.lock()
            {
                event.record(
                    &mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                        if field.name() == "operation_ref" {
                            alarms.push(format!("{value:?}"));
                        }
                    },
                );
            }
        }
    }

    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let mut registry = configured(db.pool.clone()).await?;
    if mode.as_deref() == Some("off") {
        for kind in [KIND, LEGACY_KIND] {
            assert!(!registry.schedules.contains_key(kind));
            assert!(!registry.handlers.contains_key(kind));
            assert!(registry.disabled.iter().any(|disabled| disabled == kind));
        }
        return db.close().await;
    }
    assert!(
        registry.schedules.contains_key(KIND),
        "enforcement alarm must be scheduled"
    );
    assert!(!registry.schedules.contains_key(LEGACY_KIND));
    assert!(registry.handlers.contains_key(LEGACY_KIND));
    registry.schedules.retain(|kind, _| kind == KIND);
    let alarms = Alarms::default();
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(alarms.clone()))?;

    let overdue = Uuid::now_v7();
    // More than a full journal page can precede the first due operation.
    // These fresh publications must not consume the deadline scan's batch.
    let late = Uuid::now_v7();
    let recent = (1..=1024).map(|position| (position, Uuid::now_v7(), 0, None));
    for (position, operation_id, age, result) in recent.chain([
        (1025i64, overdue, 300, None),
        (1026, Uuid::now_v7(), 240, None),
        (1027, late, 360, Some(("APPLIED", "OK"))),
        (1029, Uuid::now_v7(), 240, Some(("APPLIED", "OK"))),
        (
            2116,
            Uuid::now_v7(),
            240,
            Some(("ACCEPTED_PENDING", "PENDING_RUNTIME")),
        ),
    ]) {
        let command = Command {
            operation_id,
            sanction_stream_id: Uuid::now_v7(),
            intent: Intent::Apply,
            profile: Profile::Mute,
            decision_revision: 1,
            prior_decision_revision: None,
            policy_revision: 1,
            account_id: Uuid::now_v7(),
            character_id: Uuid::now_v7(),
            effective_at_ms: Some(1_700_000_000_000),
            expires_at_ms: Some(1_700_003_600_000),
            reason_code: Some(1),
            decided_at_ms: 1_700_000_000_000,
            audit_ref: Uuid::now_v7(),
            correlation_id: Uuid::now_v7(),
        };
        let bytes = command.encode()?;
        let command_digest = digest(&bytes);
        query("INSERT INTO support_enforcement_commands
            (position,operation_id,sanction_stream_id,decision_revision,intent,profile,account_id,
             character_id,command,command_digest,created_at)
            VALUES ($1,$2,$3,1,'APPLY','MUTE',$4,$5,$6,$7,statement_timestamp()-make_interval(secs=>$8))")
            .bind(position).bind(operation_id).bind(command.sanction_stream_id)
            .bind(command.account_id).bind(command.character_id).bind(bytes).bind(&command_digest)
            .bind(f64::from(age)).execute(&db.pool).await?;
        if let Some((state, code)) = result {
            let receipt = include_str!(
                "../../../../docs/contracts/fixtures/game-enforcement-wire-v1/result-applied.json"
            )
            .trim_end()
            .replace(
                "019a0000-0000-7000-8000-000000000101",
                &operation_id.to_string(),
            )
            .replace(
                "019a0000-0000-7000-8000-000000000201",
                &command.sanction_stream_id.to_string(),
            )
            .replace(
                "54184dd57a532cf775eb9096898f9ca22c2f258e33f5693afc3af40a3511035f",
                &command_digest,
            )
            .replace("\"APPLIED\"", &format!("\"{state}\""))
            .replace("\"OK\"", &format!("\"{code}\""));
            let value = canonical::decode(receipt.as_bytes(), 1024, 4)?;
            ingest(&db.pool, &Receipt::decode(&value)?, receipt.as_bytes()).await?;
        }
    }
    let journal = async || -> Result<_, sqlx::Error> {
        let commands: Vec<serde_json::Value> = query_scalar(
            "SELECT to_jsonb(c) FROM support_enforcement_commands c ORDER BY position",
        )
        .fetch_all(&db.pool)
        .await?;
        let results: Vec<serde_json::Value> = query_scalar(
            "SELECT to_jsonb(r) FROM support_enforcement_results r ORDER BY operation_id,receipt_revision",
        ).fetch_all(&db.pool).await?;
        Ok((commands, results))
    };
    let before = journal().await?;
    registry.schedule(&db.pool).await?;
    assert_eq!(registry.batch(&db.pool).await?, 1);
    let state: String =
        query_scalar("SELECT state FROM outbox WHERE kind=$1 AND schedule_slot IS NOT NULL")
            .bind(KIND)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(state, "done");
    assert_eq!(
        *alarms.0.lock().map_err(|_| "alarm capture lock poisoned")?,
        [overdue.to_string()]
    );
    // A fresh worker and an already queued legacy kind share the durable result.
    let restored_registry = configured(db.pool.clone()).await?;
    for registry in [&registry, &restored_registry] {
        for kind in [KIND, LEGACY_KIND] {
            registry.handlers.get(kind).ok_or("missing overdue handler")?
                .run(&Job { id: Uuid::now_v7(), kind: kind.into(), payload: "{}".into(), attempts: 1 })
                .await?;
        }
    }
    assert_eq!(
        *alarms.0.lock().map_err(|_| "alarm capture lock poisoned")?,
        [overdue.to_string()]
    );
    for operation in [late, overdue] {
        assert_eq!(
            query_scalar::<_, i64>("SELECT count(*) FROM audit_log WHERE action=$1 AND target=$2")
                .bind(ALARM)
                .bind(operation.to_string())
                .fetch_one(&db.pool)
                .await?,
            1
        );
    }
    assert_eq!(journal().await?, before);
    db.close().await
}

#[derive(Debug)]
struct WeeklyTestSource {
    unavailable: Vec<Uuid>,
    interrupted: Uuid,
    outage: AtomicBool,
    stalled: bool,
}

impl oteryn_playerdata::reports::JournalSource for WeeklyTestSource {
    fn snapshot(
        &self,
        account: Uuid,
        week: oteryn_playerdata::reports::Week,
    ) -> oteryn_playerdata::reports::SourceFuture<'_, oteryn_playerdata::reports::Snapshot> {
        use oteryn_playerdata::reports::{Error, Session, Snapshot};
        Box::pin(async move {
            if account == self.interrupted && self.stalled {
                return std::future::pending().await;
            }
            if self.unavailable.contains(&account)
                || (account == self.interrupted && self.outage.load(Ordering::Relaxed))
            {
                return Err(Error::Unavailable);
            }
            Ok(Snapshot {
                account_id: account,
                covered_start: week.start,
                covered_end: week.end,
                complete: true,
                sessions: vec![Session {
                    id: oteryn_core::new_id(),
                    character_id: oteryn_core::new_id(),
                    character_revision: 1,
                    started_at: week.start,
                    ended_at: week.start + 600,
                    duration_seconds: 600,
                    experience_gained: "123456789".into(),
                    experience_lost: "0".into(),
                }],
                drops: Vec::new(),
            })
        })
    }

    fn authorize<'a>(
        &'a self,
        _: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        _: Uuid,
        _: oteryn_playerdata::reports::Target,
    ) -> oteryn_playerdata::reports::SourceFuture<'a, OffsetDateTime> {
        Box::pin(async { Err(oteryn_playerdata::reports::Error::Denied) })
    }
}

#[tokio::test]
async fn postgres_configured_weekly_email_worker_uses_portal_sender_fallback() -> TestResult {
    const SCHEMA: &str = "PORTAL_TEST_WEEKLY_SENDER_SCHEMA";
    const REPORTS: &str = "OTERYN_JOURNAL_REPORTS_ENABLED";
    const EMAIL_CHANGE: &str = "identity.email-change";
    if let Ok(schema) = std::env::var(SCHEMA) {
        let options: sqlx::postgres::PgConnectOptions =
            std::env::var("PORTAL_TEST_DATABASE_URL")?.parse()?;
        let pool = outbox::PgPoolOptions::new()
            .connect_with(options.options([("search_path", schema)]))
            .await?;
        let registry = configured(pool.clone()).await?;
        let weekly_enabled = std::env::var(REPORTS).as_deref() == Ok("true")
            && std::env::var(weekly::DELIVERY_MODE_ENV).as_deref() == Ok("smtp");
        assert_eq!(
            registry.schedules.contains_key(weekly::SCHEDULE_JOB),
            weekly_enabled
        );
        assert_eq!(
            registry.handlers.contains_key(weekly::DELIVERY_JOB),
            weekly_enabled
        );
        assert!(registry.handlers.contains_key(EMAIL_CHANGE));
        assert!(registry.handlers.contains_key("email.verify"));
        assert!(registry.handlers.contains_key(oteryn_notify::EMAIL_JOB));
        registry.batch(&pool).await?;
        return Ok(());
    }

    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let schedule = db
        .enqueue(weekly::SCHEDULE_JOB, "queued-before-start", 2)
        .await?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let monday = now - (now - 4 * 86_400).rem_euclid(7 * 86_400);
    let mut tx = db.pool.begin().await?;
    // An older reference for a deleted account is acknowledged without sending.
    let stale_delivery = outbox::enqueue(
        &mut tx,
        weekly::DELIVERY_JOB,
        &serde_json::json!({"account_id": Uuid::nil(), "week_start": monday - 7 * 86_400})
            .to_string(),
        "deleted-account",
        OffsetDateTime::now_utc(),
        2,
    )
    .await?;
    tx.commit().await?;
    let change = db.enqueue(EMAIL_CHANGE, "queued-before-start", 2).await?;
    for (reports, delivery, weekly_state) in [
        ("false", "smtp", "pending"),
        ("true", "off", "pending"),
        ("true", "smtp", "done"),
        ("true", "smtp", "done"),
    ] {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "worker::tests::postgres_configured_weekly_email_worker_uses_portal_sender_fallback",
                "--nocapture",
            ])
            .env(SCHEMA, &db.schema)
            .env(REPORTS, reports)
            .env(weekly::DELIVERY_MODE_ENV, delivery)
            .env("OTERYN_ACCOUNT_EMAIL_CHANGE", "true")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
            .env("OTERYN_SMTP_HOST", "smtp.example.test")
            .env("OTERYN_SMTP_USERNAME", "fixture")
            .env("OTERYN_SMTP_PASSWORD", "fixture")
            .env("OTERYN_MAIL_FROM", "portal@example.test")
            .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "u".repeat(32))
            .env("OTERYN_NOTIFY_UNSUBSCRIBE_URL", "https://portal.example.test/unsubscribe")
            .env_remove("OTERYN_SMTP_FROM")
            .env_remove("OTERYN_SMTP_TLS_MODE")
            .env_remove("OTERYN_SMTP_PORT")
            .status()?;
        assert!(
            status.success(),
            "reports={reports}, delivery={delivery}: {status}"
        );
        for (job, state) in [
            (schedule, weekly_state),
            (stale_delivery, weekly_state),
            (change, "done"),
        ] {
            let actual: (String, i32) =
                outbox::query_as("SELECT state,attempts FROM outbox WHERE id=$1")
                    .bind(job)
                    .fetch_one(&db.pool)
                    .await?;
            assert_eq!(actual, (state.into(), i32::from(state == "done")));
        }
    }
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_email_worker_deduplicates_and_rechecks_consent() -> TestResult {
    use oteryn_playerdata::reports::{Flags, Reports};

    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let mut accounts = BTreeMap::new();
    for name in [
        "report-off",
        "news-off",
        "closed",
        "unavailable",
        "report-revoked",
        "news-revoked",
        "closed-after-queue",
        "send",
    ] {
        let email = format!("{name}@example.test");
        let account: Uuid = query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,'x',$2,'en',now()) RETURNING id",
        )
        .bind(email)
        .bind(if name == "closed" { "closed" } else { "active" })
        .fetch_one(&db.pool)
        .await?;
        query("INSERT INTO pd_report_preferences(account_id,email_enabled) VALUES($1,$2)")
            .bind(account)
            .bind(name != "report-off")
            .execute(&db.pool)
            .await?;
        query("INSERT INTO account_notification_prefs(account_id,category,email_enabled) VALUES($1,'news',$2)")
            .bind(account)
            .bind(name != "news-off")
            .execute(&db.pool)
            .await?;
        accounts.insert(name, account);
    }

    let origin = "https://portal.example.test";
    let capture = Arc::new(oteryn_notify::CaptureSender::default());
    let source = Arc::new(WeeklyTestSource {
        unavailable: vec![accounts["unavailable"]],
        interrupted: accounts["send"],
        outage: AtomicBool::new(false),
            stalled: false,
    });
    let reports = Reports {
        pool: db.pool.clone(),
        source: source.clone(),
        flags: Flags {
            enabled: true,
            weekly_email: false,
        },
    };
    let unsubscribe =
        oteryn_notify::Unsubscribe::new(vec![42; 32], format!("{origin}/unsubscribe"))
            .map_err(|e| e.to_string())?;
    let mut disabled = Registry::default();
    register_weekly_reports(
        &mut disabled,
        reports.clone(),
        capture.clone(),
        unsubscribe.clone(),
        origin.into(),
    )?;
    assert!(
        !disabled
            .schedules
            .contains_key("journal.weekly-email.schedule")
    );
    assert!(
        !disabled
            .handlers
            .contains_key("journal.weekly-email.deliver")
    );

    let now = OffsetDateTime::now_utc();
    let monday = now.date()
        - Duration::from_secs(u64::from(now.weekday().number_days_from_monday()) * 86_400);
    let week = monday.midnight().assume_utc().unix_timestamp() - 7 * 86_400;
    let mut registry = Registry::default();
    let mut reports = reports;
    reports.flags.weekly_email = true;
    register_weekly_reports(
        &mut registry,
        reports,
        capture.clone(),
        unsubscribe,
        origin.into(),
    )?;
    assert!(
        registry
            .schedules
            .contains_key("journal.weekly-email.schedule")
    );
    // Hold delivery while running the schedule twice through the real worker.
    registry
        .disabled
        .push("journal.weekly-email.deliver".into());
    for pass in ["weekly-first-pass", "weekly-second-pass"] {
        db.enqueue("journal.weekly-email.schedule", pass, 2).await?;
        assert_eq!(registry.batch(&db.pool).await?, 1);
    }

    let mut owners: Vec<Uuid> = query_scalar(
        "SELECT account_id FROM pd_report_deliveries WHERE week_start=$1 ORDER BY account_id",
    )
    .bind(week)
    .fetch_all(&db.pool)
    .await?;
    let mut expected = [
        "closed-after-queue",
        "news-revoked",
        "report-revoked",
        "send",
    ]
    .map(|name| accounts[name]);
    owners.sort_unstable();
    expected.sort_unstable();
    assert_eq!(owners, expected);

    let queued: Vec<serde_json::Value> = query_scalar(
        "SELECT payload FROM outbox WHERE kind='journal.weekly-email.deliver' ORDER BY payload->>'account_id'",
    )
    .fetch_all(&db.pool)
    .await?;
    let expected_queue = expected.map(|owner| {
        serde_json::json!({
            "account_id": owner,
            "week_start": week
        })
    });
    assert_eq!(queued, expected_queue);

    query("UPDATE pd_report_preferences SET email_enabled=false WHERE account_id=$1")
        .bind(accounts["report-revoked"])
        .execute(&db.pool)
        .await?;
    query("UPDATE account_notification_prefs SET email_enabled=false WHERE account_id=$1 AND category='news'")
        .bind(accounts["news-revoked"])
        .execute(&db.pool)
        .await?;
    query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(accounts["closed-after-queue"])
        .execute(&db.pool)
        .await?;
    assert_eq!(disabled.batch(&db.pool).await?, 0);
    registry.disabled.clear();
    let delivery_id: Uuid = query_scalar("SELECT id FROM outbox WHERE kind=$1 AND idempotency_key=$2")
        .bind(weekly::DELIVERY_JOB)
        .bind(format!("{}:{week}", accounts["send"]))
        .fetch_one(&db.pool).await?;
    source.outage.store(true, Ordering::Relaxed);
    assert_eq!(registry.batch(&db.pool).await?, 4);
    assert_eq!(outbox::counts(&db.pool).await?.done, 5);
    // Advance the due time directly instead of sleeping through the retry window.
    for _ in 0..5 {
        let state: (String, i32, bool, bool) = outbox::query_as(
            "SELECT state,attempts,run_after>now(),leased_until IS NULL FROM outbox WHERE id=$1",
        )
        .bind(delivery_id)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(state, ("pending".into(), 0, true, true));
        query("UPDATE outbox SET run_after=now() WHERE id=$1")
            .bind(delivery_id)
            .execute(&db.pool)
            .await?;
        assert_eq!(registry.batch(&db.pool).await?, 1);
    }
    assert!(capture.emails.lock().map_err(|e| e.to_string())?.is_empty());
    query("UPDATE pd_report_deliveries SET created_at=now()-interval '25 hours' WHERE account_id=$1 AND week_start=$2")
        .bind(accounts["send"])
        .bind(week)
        .execute(&db.pool)
        .await?;
    query("UPDATE outbox SET run_after=now() WHERE id=$1")
        .bind(delivery_id)
        .execute(&db.pool)
        .await?;
    assert_eq!(registry.batch(&db.pool).await?, 1);
    assert_eq!(
        query_scalar::<_, i32>("SELECT attempts FROM outbox WHERE id=$1")
            .bind(delivery_id)
            .fetch_one(&db.pool)
            .await?,
        1
    );
    source.outage.store(false, Ordering::Relaxed);
    query("UPDATE outbox SET run_after=now() WHERE id=$1")
        .bind(delivery_id)
        .execute(&db.pool)
        .await?;
    assert_eq!(registry.batch(&db.pool).await?, 1);
    assert_eq!(outbox::counts(&db.pool).await?.done, 6);
    {
        let emails = capture.emails.lock().map_err(|e| e.to_string())?;
        assert_eq!(emails.len(), 1);
        assert_eq!(emails[0].id, delivery_id);
        assert_eq!(emails[0].recipient, "send@example.test");
        assert_eq!(
            emails[0].text.trim(),
            format!(
                "Weekly report\n\nYour private weekly report is available after signing in: {origin}/en/account/journal/reports?week={week}"
            )
        );
    }
    db.close().await
}

#[derive(Debug, Default)]
struct AcceptedWithoutReply(oteryn_notify::CaptureSender);

impl oteryn_notify::EmailSender for AcceptedWithoutReply {
    fn send<'a>(&'a self, email: &'a oteryn_notify::Email) -> oteryn_notify::NotifyFuture<'a, ()> {
        Box::pin(async move {
            self.0.send(email).await?;
            Err("SMTP accepted the email but its acknowledgment was lost".into())
        })
    }
}

async fn weekly_worker_fixture(
    db: &Database,
) -> Result<(Uuid, reports::Reports), Box<dyn std::error::Error>> {
    let account: Uuid = query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('weekly@example.test','x','active','en',now()) RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    query("INSERT INTO pd_report_preferences(account_id,email_enabled) VALUES($1,true)")
        .bind(account)
        .execute(&db.pool)
        .await?;
    query("INSERT INTO account_notification_prefs(account_id,category,email_enabled) VALUES($1,'news',true)")
        .bind(account).execute(&db.pool).await?;
    Ok((
        account,
        reports::Reports {
            pool: db.pool.clone(),
            source: Arc::new(WeeklyTestSource {
                unavailable: vec![],
                interrupted: Uuid::nil(),
                outage: AtomicBool::new(false),
            stalled: false,
            }),
            flags: reports::Flags {
                enabled: true,
                weekly_email: true,
            },
        },
    ))
}

fn weekly_worker(
    reports: reports::Reports,
    sender: Arc<dyn oteryn_notify::EmailSender>,
) -> Result<Registry, Box<dyn std::error::Error>> {
    let mut registry = Registry::default();
    let origin = "https://portal.example.test";
    let unsubscribe =
        oteryn_notify::Unsubscribe::new(vec![42; 32], format!("{origin}/unsubscribe"))
            .map_err(|e| e.to_string())?;
    register_weekly_reports(&mut registry, reports, sender, unsubscribe, origin.into())?;
    Ok(registry)
}

async fn queue_weekly_delivery(db: &Database, registry: &mut Registry) -> TestResult {
    registry.disabled.push(weekly::DELIVERY_JOB.into());
    db.enqueue(weekly::SCHEDULE_JOB, "weekly-test", 2).await?;
    assert_eq!(registry.batch(&db.pool).await?, 1);
    registry.disabled.clear();
    Ok(())
}

async fn advance_weekly_retry(db: &Database) -> TestResult {
    assert_eq!(
        query("UPDATE outbox SET run_after=now() WHERE kind=$1 AND state='pending'")
            .bind(weekly::DELIVERY_JOB)
            .execute(&db.pool)
            .await?
            .rows_affected(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn postgres_weekly_worker_retries_source_outage_before_handoff() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (account, reports) = weekly_worker_fixture(&db).await?;
    let sender = Arc::new(oteryn_notify::CaptureSender::default());
    let mut recovered = weekly_worker(reports.clone(), sender.clone())?;
    queue_weekly_delivery(&db, &mut recovered).await?;
    let outage = weekly_worker(
        reports::Reports {
            source: Arc::new(WeeklyTestSource {
                unavailable: vec![account],
                interrupted: Uuid::nil(),
                outage: AtomicBool::new(false),
            stalled: false,
            }),
            ..reports
        },
        sender.clone(),
    )?;
    assert_eq!(outage.batch(&db.pool).await?, 1);
    assert!(sender.emails.lock().map_err(|e| e.to_string())?.is_empty());
    advance_weekly_retry(&db).await?;
    assert_eq!(recovered.batch(&db.pool).await?, 1);
    assert_eq!(sender.emails.lock().map_err(|e| e.to_string())?.len(), 1);
    assert_eq!(outbox::counts(&db.pool).await?.done, 2);
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_worker_defers_stalled_source_before_handoff() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (account, reports) = weekly_worker_fixture(&db).await?;
    let sender = Arc::new(oteryn_notify::CaptureSender::default());
    let mut recovered = weekly_worker(reports.clone(), sender.clone())?;
    queue_weekly_delivery(&db, &mut recovered).await?;
    let mut stalled = weekly_worker(
        reports::Reports {
            source: Arc::new(WeeklyTestSource {
                unavailable: vec![],
                interrupted: account,
                outage: AtomicBool::new(false),
            stalled: true,
            }),
            ..reports
        },
        sender.clone(),
    )?;
    stalled.execution_budget = Duration::from_secs(10);
    assert_eq!(stalled.batch(&db.pool).await?, 1);
    let (state, attempts): (String, i32) =
        outbox::query_as("SELECT state, attempts FROM outbox WHERE kind=$1")
            .bind(weekly::DELIVERY_JOB)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!((state.as_str(), attempts), ("pending", 0));
    assert!(sender.emails.lock().map_err(|e| e.to_string())?.is_empty());
    advance_weekly_retry(&db).await?;
    assert_eq!(recovered.batch(&db.pool).await?, 1);
    assert_eq!(sender.emails.lock().map_err(|e| e.to_string())?.len(), 1);
    assert_eq!(outbox::counts(&db.pool).await?.done, 2);
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_worker_never_resubmits_ambiguous_smtp_handoff() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (_, reports) = weekly_worker_fixture(&db).await?;
    let sender = Arc::new(AcceptedWithoutReply::default());
    let mut registry = weekly_worker(reports, sender.clone())?;
    queue_weekly_delivery(&db, &mut registry).await?;
    assert_eq!(registry.batch(&db.pool).await?, 1);
    for _ in 0..4 {
        advance_weekly_retry(&db).await?;
        assert_eq!(registry.batch(&db.pool).await?, 1);
    }
    assert_eq!(sender.0.emails.lock().map_err(|e| e.to_string())?.len(), 1);
    let status: (String, String) =
        sqlx::query_as("SELECT state,last_error FROM outbox WHERE kind=$1")
            .bind(weekly::DELIVERY_JOB)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(status, ("dead".into(), "UnconfirmedHandoff".into()));
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_worker_quarantines_legacy_attempts_on_upgrade() -> TestResult {
    let Some(db) = Database::new_schema().await? else {
        return Ok(());
    };
    let prior = oteryn_db::MIGRATOR
        .iter()
        .filter(|migration| migration.version < 20261202160000)
        .map(|migration| migration.version)
        .max()
        .ok_or("missing pre-upgrade migration")?;
    oteryn_db::MIGRATOR.run_to(prior, &db.pool).await?;

    let (_, reports) = weekly_worker_fixture(&db).await?;
    let sender = Arc::new(oteryn_notify::CaptureSender::default());
    let registry = weekly_worker(reports, sender.clone())?;
    db.enqueue(weekly::SCHEDULE_JOB, "weekly-test", 2).await?;
    let [schedule]: [Job; 1] = oteryn_db::test_support::claim_pre_mail_accounting(&db.pool, 1, 60)
        .await?
        .try_into()
        .map_err(|_| "missing legacy weekly schedule claim")?;
    assert_eq!(schedule.kind, weekly::SCHEDULE_JOB);
    registry.handlers[weekly::SCHEDULE_JOB].run(&schedule).await?;
    assert_eq!(
        query(
            "UPDATE outbox SET state='done', leased_until=NULL, last_error=NULL, updated_at=now()
             WHERE id=$1 AND attempts=$2 AND state='running' AND leased_until>now()",
        )
        .bind(schedule.id)
        .bind(schedule.attempts)
        .execute(&db.pool)
        .await?
        .rows_affected(),
        1,
    );
    // A legacy worker could have called SMTP before losing its lease.
    let [job]: [Job; 1] = oteryn_db::test_support::claim_pre_mail_accounting(&db.pool, 1, 60)
        .await?
        .try_into()
        .map_err(|_| "missing legacy weekly claim")?;
    assert_eq!(job.kind, weekly::DELIVERY_JOB);
    query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE id=$1")
        .bind(job.id)
        .execute(&db.pool)
        .await?;
    let unclaimed = db.enqueue(weekly::DELIVERY_JOB, "unclaimed", 5).await?;
    query("UPDATE outbox SET run_after=now()+interval '1 day' WHERE id=$1")
        .bind(unclaimed)
        .execute(&db.pool)
        .await?;
    oteryn_db::migrate(&db.pool).await?;
    let untouched: (String, i32, i32) =
        sqlx::query_as("SELECT state,attempts,max_attempts FROM outbox WHERE id=$1")
            .bind(unclaimed)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(untouched, ("pending".into(), 0, 5));

    assert_eq!(registry.batch(&db.pool).await?, 1);
    assert!(sender.emails.lock().map_err(|e| e.to_string())?.is_empty());
    let error: String = query_scalar("SELECT last_error FROM outbox WHERE id=$1")
        .bind(job.id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(error, "UnconfirmedHandoff");
    db.close().await
}

#[tokio::test]
async fn retired_support_cleanup_stops_scheduling_and_retires_claimable_work() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let registry = configured(db.pool.clone()).await?;
    let queued = db.enqueue("cleanup.support", "schedule:1", 5).await?;
    let leased = db.enqueue("cleanup.support", "leased", 5).await?;
    query("UPDATE outbox SET schedule_slot=1 WHERE id=$1")
        .bind(queued)
        .execute(&db.pool)
        .await?;
    query("UPDATE outbox SET state='running',attempts=1,leased_until=now()+interval '1 hour' WHERE id=$1")
        .bind(leased).execute(&db.pool).await?;
    registry.schedule(&db.pool).await?;
    let added: i64 = query_scalar(
        "SELECT count(*) FROM outbox WHERE kind='cleanup.support' AND schedule_slot<>1",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(added, 0, "retired cleanup must not schedule a fresh slot");
    registry.batch(&db.pool).await?;
    let state = |id| query_scalar::<_, String>("SELECT state FROM outbox WHERE id=$1").bind(id);
    assert_eq!(state(queued).fetch_one(&db.pool).await?, "dead");
    assert_eq!(state(leased).fetch_one(&db.pool).await?, "running");
    query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE id=$1")
        .bind(leased)
        .execute(&db.pool)
        .await?;
    registry.batch(&db.pool).await?;
    let retired: i64 = query_scalar("SELECT count(*) FROM outbox WHERE kind='cleanup.support' AND state='dead' AND leased_until IS NULL AND last_error='retired job kind: cleanup.support'")
        .fetch_one(&db.pool).await?;
    assert_eq!(retired, 2);
    db.close().await
}

#[tokio::test]
async fn token_retention_prunes_only_eligible_rows() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let accounts: Vec<Uuid> = query_scalar(
        "WITH inserted AS (
           INSERT INTO accounts(email,password_hash,locale)
           SELECT 'retention-'||i||'@example.test','test-only','en' FROM generate_series(1,4) i
           RETURNING id,email
         ) SELECT id FROM inserted ORDER BY email",
    )
    .fetch_all(&db.pool)
    .await?;
    query("INSERT INTO account_password_resets(account_id,token_hash,expires_at,created_at,last_reset_at)
           SELECT id,sha256(id::text::bytea),now()+make_interval(secs=>expiry),
             now()-make_interval(secs=>age),CASE WHEN completed THEN now()-interval '2 hours' END
           FROM unnest($1::uuid[],ARRAY[-60,600,-1,-60],ARRAY[7200,0,1,7200],ARRAY[false,false,false,true])
             AS fixture(id,expiry,age,completed)")
        .bind(&accounts).execute(&db.pool).await?;
    query("INSERT INTO web_sessions(id_hash,csrf_token,user_agent_summary,created_at,idle_expires_at,absolute_expires_at)
           VALUES(sha256('legacy retention fixture'::bytea),repeat('a',64),'legacy session',
                  now()-interval '3 hours',now()+interval '1 hour',now()+interval '2 hours')")
        .execute(&db.pool).await?;
    query("INSERT INTO oauth_authorization_codes(code_hash,account_id,client_id,redirect_uri,challenge,credential_hash,expires_at)
           SELECT sha256(name::bytea),$1,name,'http://127.0.0.1/callback','pkce',sha256('credential'::bytea),
             now()+make_interval(secs=>expiry)
           FROM unnest(ARRAY['expired','live','referenced','released'],ARRAY[-60,600,-60,-180000]) AS fixture(name,expiry)")
        .bind(accounts[0]).execute(&db.pool).await?;
    query("INSERT INTO native_login_challenges(id,code_hash,account_id,client_id,code_challenge,redirect_uri,credential_hash,policy_version,reason,expires_at)
           SELECT uuidv7(),code_hash,account_id,client_id,challenge,redirect_uri,credential_hash,1,'identity',expires_at
           FROM oauth_authorization_codes WHERE client_id IN ('referenced','released')")
        .execute(&db.pool).await?;
    query("INSERT INTO oauth_token_families(id,account_id,client_id,credential_hash,expires_at,revoked_at)
           SELECT uuidv7(),$1,name,sha256('credential'::bytea),now()+make_interval(secs=>expiry),
             CASE WHEN name='revoked-live' THEN now() END
           FROM unnest(ARRAY['expired','live','revoked-live'],ARRAY[-60,600,600]) AS fixture(name,expiry)")
        .bind(accounts[0]).execute(&db.pool).await?;
    query("INSERT INTO oauth_tokens(id,family_id,access_hash,refresh_hash,access_expires_at,used_at)
           SELECT uuidv7(),id,sha256((client_id||':access:'||i)::bytea),sha256((client_id||':refresh:'||i)::bytea),
             now()+make_interval(secs=>expiry),CASE WHEN i=1 THEN now() END
           FROM oauth_token_families CROSS JOIN unnest(ARRAY[1,2],ARRAY[-60,60]) AS fixture(i,expiry)")
        .execute(&db.pool).await?;
    query("INSERT INTO oauth_security_events(account_id,event) VALUES($1,'refresh_reuse_or_credentials_changed')")
        .bind(accounts[0]).execute(&db.pool).await?;

    let registry = configured(db.pool.clone()).await?;
    let resets = || {
        query_scalar::<_, Uuid>(
            "SELECT account_id FROM account_password_resets ORDER BY account_id",
        )
    };
    for (index, kind) in [
        "cleanup.native-login-challenge",
        "cleanup.tokens",
        "cleanup.tokens",
    ]
    .into_iter()
    .enumerate()
    {
        let job = db.enqueue(kind, &index.to_string(), 1).await?;
        registry.batch(&db.pool).await?;
        assert_eq!(
            query_scalar::<_, String>("SELECT state FROM outbox WHERE id=$1")
                .bind(job)
                .fetch_one(&db.pool)
                .await?,
            "done"
        );
        if index == 1 {
            let mut retained = accounts[1..].to_vec();
            retained.sort();
            assert_eq!(resets().fetch_all(&db.pool).await?, retained);
            query("UPDATE web_sessions SET idle_expires_at=now()-interval '1 second'")
                .execute(&db.pool)
                .await?;
        }
    }
    let mut retained = accounts[1..3].to_vec();
    retained.sort();
    assert_eq!(resets().fetch_all(&db.pool).await?, retained);
    let codes: Vec<String> =
        query_scalar("SELECT client_id FROM oauth_authorization_codes ORDER BY client_id")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(codes, ["live", "referenced"]);
    let families: Vec<String> =
        query_scalar("SELECT client_id FROM oauth_token_families ORDER BY client_id")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(families, ["live", "revoked-live"]);
    let tokens: Vec<(String, bool)> = outbox::query_as("SELECT f.client_id,t.used_at IS NOT NULL FROM oauth_tokens t JOIN oauth_token_families f ON f.id=t.family_id ORDER BY 1,2")
        .fetch_all(&db.pool).await?;
    assert_eq!(
        tokens,
        [
            ("live".into(), false),
            ("live".into(), true),
            ("revoked-live".into(), false),
            ("revoked-live".into(), true)
        ]
    );
    assert_eq!(
        query_scalar::<_, i64>("SELECT count(*) FROM oauth_security_events")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    db.close().await
}

fn enforcement_test_exchange() -> [(&'static str, &'static str); 9] {
    [
        ("OTERYN_ENV", "testing"),
        ("PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY", "oteryn:game:primary"),
        ("PORTAL_GAME_RESTORE_NOTICE_IDENTITY", "restore.fixture.test"),
        (enforcement::READER_IDENTITY, "reader.fixture.test"),
        (enforcement::RESULTS_IDENTITY, "results.fixture.test"),
        ("OTERYN_INTERNAL_TLS_BIND", "127.0.0.1:0"),
        ("OTERYN_INTERNAL_TLS_CERT_FILE", "fixture-cert.pem"),
        ("OTERYN_INTERNAL_TLS_KEY_FILE", "fixture-key.pem"),
        ("OTERYN_INTERNAL_TLS_CLIENT_CA_FILE", "fixture-ca.pem"),
    ]
}

#[tokio::test]
async fn configured_enforcement_maintenance_runs_due_work() -> TestResult {
    use oteryn_support::sanctions::enforcement::{
        Command, Intent, Profile, Profiles, Receipt, digest, ingest, record,
    };
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::{Layer, layer::SubscriberExt};

    const TEST: &str = "worker::tests::configured_enforcement_maintenance_runs_due_work";
    if std::env::var_os("PORTAL_TEST_ENFORCEMENT_MAINTENANCE_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", TEST, "--nocapture"])
            .env("PORTAL_TEST_ENFORCEMENT_MAINTENANCE_CHILD", "1")
            .env("PORTAL_GAME_ENFORCEMENT_ENABLED", "true")
            .env("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["MUTE"]"#)
            .envs(enforcement_test_exchange())
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let fixture_profiles = Profiles::parse(Some(r#"["MUTE","JAIL"]"#))?;
    let due_at: i64 =
        query_scalar("SELECT floor(extract(epoch FROM now()-interval '5 minutes')*1000)::bigint")
            .fetch_one(&db.pool)
            .await?;
    let mut tx = db.pool.begin().await?;
    query("ALTER TABLE support_enforcement_commands ALTER COLUMN created_at SET DEFAULT clock_timestamp()-interval '5 minutes'")
        .execute(&mut *tx).await?;
    let mut commands = Vec::new();
    for (index, (profile, expires_at_ms)) in [
        (Profile::Mute, due_at),
        (Profile::Mute, due_at + 900_000),
        (Profile::Mute, due_at),
        (Profile::Jail, due_at),
    ]
    .into_iter()
    .enumerate()
    {
        if index == 1 {
            query("ALTER TABLE support_enforcement_commands ALTER COLUMN created_at SET DEFAULT clock_timestamp()-interval '4 minutes'")
                .execute(&mut *tx).await?;
        }
        if index == 2 {
            query("ALTER TABLE support_enforcement_commands ALTER COLUMN created_at SET DEFAULT clock_timestamp()")
                .execute(&mut *tx).await?;
        }
        let command = Command {
            operation_id: Uuid::now_v7(),
            sanction_stream_id: Uuid::now_v7(),
            intent: Intent::Apply,
            profile,
            decision_revision: 2,
            prior_decision_revision: None,
            policy_revision: 1,
            account_id: Uuid::now_v7(),
            character_id: Uuid::now_v7(),
            effective_at_ms: Some(due_at - 120_000),
            expires_at_ms: Some(expires_at_ms),
            reason_code: Some(1),
            decided_at_ms: due_at - 120_000,
            audit_ref: Uuid::now_v7(),
            correlation_id: Uuid::now_v7(),
        };
        assert!(
            record(&mut tx, &fixture_profiles, &command)
                .await?
                .is_some()
        );
        commands.push(command);
    }
    let replacement = Command {
        operation_id: Uuid::now_v7(),
        intent: Intent::Replace,
        decision_revision: 4,
        prior_decision_revision: Some(2),
        expires_at_ms: Some(due_at + 900_000),
        ..commands[2].clone()
    };
    assert!(
        record(&mut tx, &fixture_profiles, &replacement)
            .await?
            .is_some()
    );
    let typed = Command {
        operation_id: Uuid::now_v7(),
        sanction_stream_id: Uuid::now_v7(),
        account_id: Uuid::now_v7(),
        ..commands[0].clone()
    };
    query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'fixture','active','en')")
        .bind(typed.account_id).bind(format!("{}@fixture.test",typed.account_id))
        .execute(&mut *tx).await?;
    query("INSERT INTO support_enforcement_decisions
           (id,account_id,character_id,profile,revision,command_revision,local_only,revoked,effective_at_ms,expires_at_ms,policy_revision,reason_code,public_reason)
           VALUES($1,$2,$3,'MUTE',2,2,false,false,$4,$5,1,1,'Rule violation')")
        .bind(typed.sanction_stream_id).bind(typed.account_id).bind(typed.character_id)
        .bind(typed.effective_at_ms).bind(typed.expires_at_ms).execute(&mut *tx).await?;
    assert!(record(&mut tx, &fixture_profiles, &typed).await?.is_some());
    tx.commit().await?;

    let accepted = &commands[1];
    let receipt_bytes = format!(
        concat!(
            r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","#,
            r#""sanction_stream_id":"{}","command_digest":"{}","receipt_revision":1,"#,
            r#""state":"ACCEPTED_PENDING","result_code":"PENDING_RUNTIME","accepted_decision_revision":2,"#,
            r#""stream_state":"PENDING","effective_until_ms":{},"runtime_effect":"NONE","#,
            r#""capability_revision":"enforcement.1","recovery_generation":1,"decided_at_ms":{}}}"#,
        ),
        accepted.operation_id,
        accepted.sanction_stream_id,
        digest(&accepted.encode()?),
        due_at + 900_000,
        due_at,
    );
    let receipt = Receipt::decode(&oteryn_internal_api::canonical::decode(
        receipt_bytes.as_bytes(),
        1024,
        4,
    )?)?;
    ingest(&db.pool, &receipt, receipt_bytes.as_bytes()).await?;

    let registry = configured(db.pool.clone()).await?;
    registry.schedule(&db.pool).await?;
    let scheduled: Vec<String> = query_scalar(
        r#"SELECT kind FROM outbox WHERE kind LIKE 'support.enforcement%' ORDER BY kind COLLATE "C""#,
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(
        scheduled,
        ["support.enforcement-result-overdue", "support.enforcement.expire"]
    );
    db.enqueue("support.enforcement.expire", "parallel-expiry", 1)
        .await?;
    db.enqueue("support.enforcement.result-overdue", "retained-alarm", 1)
        .await?;
    query("DELETE FROM outbox WHERE kind NOT LIKE 'support.enforcement%'")
        .execute(&db.pool)
        .await?;

    struct Overdue(Arc<AtomicUsize>);
    impl<S: tracing::Subscriber> Layer<S> for Overdue {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if event.metadata().name() == "support.enforcement_result_overdue" {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
    let overdue = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(Overdue(overdue.clone()));
    let alarm = registry
        .handlers
        .get("support.enforcement.result-overdue")
        .ok_or("missing alarm handler")?;
    let alarm_job = Job {
        id: Uuid::now_v7(),
        kind: "support.enforcement.result-overdue".into(),
        payload: "{}".into(),
        attempts: 1,
    };
    alarm.run(&alarm_job).with_subscriber(subscriber).await?;
    assert_eq!(overdue.load(Ordering::SeqCst), 1);

    assert_eq!(registry.batch(&db.pool).await?, 4);
    assert_eq!(outbox::counts(&db.pool).await?.done, 4);
    let expired: Vec<(Uuid, i64, Vec<u8>)> = outbox::query_as("SELECT sanction_stream_id,decision_revision,command FROM support_enforcement_commands WHERE intent='EXPIRE'")
        .fetch_all(&db.pool).await?;
    assert_eq!(expired.len(), 1);
    assert_eq!(
        (expired[0].0, expired[0].1),
        (commands[0].sanction_stream_id, 2)
    );
    let body: serde_json::Value = serde_json::from_slice(&expired[0].2)?;
    assert_eq!(body["audit_ref"], commands[0].audit_ref.to_string());
    assert!(body["expires_at_ms"].is_null());
    assert!(body["prior_decision_revision"].is_null());
    assert!(body["reason_code"].is_null());
    assert_eq!(
        query_scalar::<_, i64>("SELECT count(*) FROM support_enforcement_results")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    let confirmed = format!(
        concat!(
            r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","#,
            r#""sanction_stream_id":"{}","command_digest":"{}","receipt_revision":1,"#,
            r#""state":"APPLIED","result_code":"OK","accepted_decision_revision":2,"#,
            r#""stream_state":"ACTIVE","effective_until_ms":{},"runtime_effect":"ONLINE_APPLIED","#,
            r#""capability_revision":"enforcement.1","recovery_generation":1,"decided_at_ms":{}}}"#,
        ),
        typed.operation_id, typed.sanction_stream_id, digest(&typed.encode()?), due_at, due_at - 30_000,
    );
    let receipt = Receipt::decode(&oteryn_internal_api::canonical::decode(confirmed.as_bytes(),1024,4)?)?;
    ingest(&db.pool, &receipt, confirmed.as_bytes()).await?;
    db.enqueue("support.enforcement.expire", "typed-expiry", 1).await?;
    assert_eq!(registry.batch(&db.pool).await?, 1);
    assert!(query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM support_enforcement_commands
                          WHERE sanction_stream_id=$1 AND intent='EXPIRE' AND decision_revision=2)")
        .bind(typed.sanction_stream_id).fetch_one(&db.pool).await?);
    db.close().await
}

#[tokio::test]
async fn configured_typed_expiry_waits_for_restore_without_a_staff_listener() -> TestResult {
    use oteryn_support::sanctions::enforcement::{Receipt, digest, ingest, record, reopen_in_tx};

    const TEST: &str =
        "worker::tests::configured_typed_expiry_waits_for_restore_without_a_staff_listener";
    const CHILD: &str = "PORTAL_TEST_TYPED_EXPIRY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let database = std::env::var_os("PORTAL_TEST_DATABASE_URL").ok_or("PostgreSQL required")?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", TEST, "--nocapture"])
            .env_clear()
            .env("PORTAL_TEST_DATABASE_URL", database)
            .env(CHILD, "1")
            .env("PORTAL_GAME_ENFORCEMENT_ENABLED", "true")
            .env("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["MUTE"]"#)
            .envs(enforcement_test_exchange())
            .env("PORTAL_GAME_RESTORE_NOTICE_ENABLED", "true")
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let profiles = Profiles::parse(Some(r#"["MUTE"]"#))?;
    let due_at: i64 =
        query_scalar("SELECT floor(extract(epoch FROM now()-interval '5 minutes')*1000)::bigint")
            .fetch_one(&db.pool)
            .await?;
    let due = Command {
        operation_id: Uuid::now_v7(),
        sanction_stream_id: Uuid::now_v7(),
        intent: Intent::Apply,
        profile: Profile::Mute,
        decision_revision: 1,
        prior_decision_revision: None,
        policy_revision: 1,
        account_id: Uuid::now_v7(),
        character_id: Uuid::now_v7(),
        effective_at_ms: Some(due_at - 120_000),
        expires_at_ms: Some(due_at),
        reason_code: Some(1),
        decided_at_ms: due_at - 120_000,
        audit_ref: Uuid::now_v7(),
        correlation_id: Uuid::now_v7(),
    };
    // The due receipt survives the restore. A second stream needs a replacement.
    let affected = Command {
        operation_id: Uuid::now_v7(),
        sanction_stream_id: Uuid::now_v7(),
        expires_at_ms: Some(due_at + 900_000),
        ..due.clone()
    };
    let mut tx = db.pool.begin().await?;
    query(
        "INSERT INTO accounts(id,email,password_hash,status,locale)
           VALUES($1,'typed-expiry@example.invalid','fixture','active','en')",
    )
    .bind(due.account_id)
    .execute(&mut *tx)
    .await?;
    query(
        "INSERT INTO sanctions(id,account_id,category,status,public_reason,effective_at,expires_at,
                                created_by,enforcement_profile,enforcement_character_id)
           VALUES($1,$2,'restriction','active','Rule violation',to_timestamp($3::float8/1000),
                  to_timestamp($4::float8/1000),$2,'MUTE',$5)",
    )
    .bind(due.sanction_stream_id)
    .bind(due.account_id)
    .bind(due.decided_at_ms as f64)
    .bind(due_at as f64)
    .bind(due.character_id)
    .execute(&mut *tx)
    .await?;
    query("INSERT INTO support_character_enforcement_decisions
           (sanction_id,decision_revision,operation_id,profile,character_id,intent,reason_code,decided_at_ms,expires_at_ms)
           VALUES($1,1,$2,'MUTE',$3,'APPLY',1,$4,$5)")
        .bind(due.sanction_stream_id).bind(due.operation_id).bind(due.character_id)
        .bind(due.decided_at_ms).bind(due_at).execute(&mut *tx).await?;
    for command in [&due, &affected] {
        assert!(record(&mut tx, &profiles, command).await?.is_some());
    }
    tx.commit().await?;

    let receipt_bytes = |command: &Command, generation| -> Result<String, enforcement::Error> {
        Ok(format!(
            concat!(
                r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","#,
                r#""sanction_stream_id":"{}","command_digest":"{}","receipt_revision":1,"#,
                r#""state":"APPLIED","result_code":"OK","accepted_decision_revision":1,"#,
                r#""stream_state":"ACTIVE","effective_until_ms":{},"runtime_effect":"ONLINE_APPLIED","#,
                r#""capability_revision":"enforcement.1","recovery_generation":{},"decided_at_ms":{}}}"#,
            ),
            command.operation_id,
            command.sanction_stream_id,
            digest(&command.encode()?),
            command.expires_at_ms.ok_or(enforcement::Error::Invalid)?,
            generation,
            command.decided_at_ms,
        ))
    };
    for (command, generation) in [(&due, 1), (&affected, 2)] {
        let bytes = receipt_bytes(command, generation)?;
        let receipt = Receipt::decode(&oteryn_internal_api::canonical::decode(
            bytes.as_bytes(),
            1024,
            4,
        )?)?;
        ingest(&db.pool, &receipt, bytes.as_bytes()).await?;
    }

    let mut tx = db.pool.begin().await?;
    let event: Uuid = query_scalar(
        "INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation)
         VALUES(uuidv7(),'{}','00000000000000000003') RETURNING restore_event_id",
    )
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(reopen_in_tx(&mut tx, event, 2, 3).await?, 1);
    tx.commit().await?;

    let registry = configured(db.pool.clone()).await?;
    let expiry = registry
        .handlers
        .get(ENFORCEMENT_EXPIRY_JOB)
        .ok_or("missing expiry handler")?;
    let job = Job {
        id: Uuid::now_v7(),
        kind: ENFORCEMENT_EXPIRY_JOB.into(),
        payload: "{}".into(),
        attempts: 1,
    };
    let published = || {
        query_scalar::<_, i64>(
            "SELECT count(*) FROM support_enforcement_commands WHERE intent='EXPIRE'",
        )
    };
    let timer = || {
        query_scalar::<_, Option<i64>>(
        "SELECT reconcile_at_ms FROM support_character_enforcement_decisions WHERE sanction_id=$1",
    ).bind(due.sanction_stream_id)
    };
    expiry.run(&job).await?;
    assert_eq!(published().fetch_one(&db.pool).await?, 0, "open notice");
    assert_eq!(timer().fetch_one(&db.pool).await?, Some(due_at));

    // The character-only receipt trigger can acknowledge a notice even though
    // the enforcement participant has not received its terminal replacement.
    query("UPDATE character_restore_notices SET acknowledged_at=clock_timestamp() WHERE restore_event_id=$1")
        .bind(event).execute(&db.pool).await?;
    expiry.run(&job).await?;
    assert_eq!(
        published().fetch_one(&db.pool).await?,
        0,
        "enforcement still open"
    );
    assert_eq!(timer().fetch_one(&db.pool).await?, Some(due_at));

    let bytes = receipt_bytes(&affected, 3)?;
    let receipt = Receipt::decode(&oteryn_internal_api::canonical::decode(
        bytes.as_bytes(),
        1024,
        4,
    )?)?;
    ingest(&db.pool, &receipt, bytes.as_bytes()).await?;
    expiry.run(&job).await?;
    expiry.run(&job).await?;
    assert_eq!(
        published().fetch_one(&db.pool).await?,
        1,
        "reconciled notice"
    );
    assert_eq!(timer().fetch_one(&db.pool).await?, None);
    assert_eq!(
        query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log
            WHERE action='game.enforcement.expiry_requested' AND target=$1"
        )
        .bind(due.sanction_stream_id.to_string())
        .fetch_one(&db.pool)
        .await?,
        1
    );
    db.close().await
}

#[tokio::test]
async fn worker_expires_confirmed_sanctions_after_restore() -> TestResult {
    use oteryn_support::sanctions::enforcement::{Receipt, digest, ingest, record, reopen_in_tx};

    const TEST: &str =
        "worker::tests::worker_expires_confirmed_sanctions_after_restore";
    const CHILD: &str = "PORTAL_TEST_CHARACTER_EXPIRY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("PORTAL_GAME_ENFORCEMENT_ENABLED", "true")
            .env("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["MUTE"]"#)
            .envs(enforcement_test_exchange())
            .env("PORTAL_GAME_RESTORE_NOTICE_ENABLED", "true")
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let fixture_profiles = Profiles::parse(Some(r#"["MUTE","JAIL"]"#))?;
    let due_at: i64 =
        query_scalar("SELECT floor(extract(epoch FROM now()-interval '5 minutes')*1000)::bigint")
            .fetch_one(&db.pool)
            .await?;
    let account = Uuid::now_v7();
    let mut tx = db.pool.begin().await?;
    query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'fixture','active','en')")
        .bind(account)
        .bind(format!("{account}@fixture.test"))
        .execute(&mut *tx)
        .await?;
    let mut commands = Vec::new();
    for profile in [Profile::Mute, Profile::Jail] {
        let command = Command {
            operation_id: Uuid::now_v7(),
            sanction_stream_id: Uuid::now_v7(),
            intent: Intent::Apply,
            profile,
            decision_revision: 1,
            prior_decision_revision: None,
            policy_revision: 1,
            account_id: account,
            character_id: Uuid::now_v7(),
            effective_at_ms: Some(due_at - 120_000),
            expires_at_ms: Some(due_at),
            reason_code: Some(1),
            decided_at_ms: due_at - 120_000,
            audit_ref: Uuid::now_v7(),
            correlation_id: Uuid::now_v7(),
        };
        query(
            "WITH sanction AS (
                INSERT INTO sanctions(id,account_id,category,status,public_reason,effective_at,
                                      expires_at,created_by,enforcement_profile,enforcement_character_id)
                VALUES ($1,$2,'restriction','active','Rule violation',to_timestamp($3::bigint::float8/1000),
                        to_timestamp($4::bigint::float8/1000),$2,$5,$6)
                RETURNING id
             )
             INSERT INTO support_character_enforcement_decisions
                (sanction_id,decision_revision,operation_id,profile,character_id,intent,
                 reason_code,decided_at_ms,expires_at_ms)
             SELECT id,1,$7,$5,$6,'APPLY',1,$3,$4 FROM sanction",
        )
        .bind(command.sanction_stream_id)
        .bind(command.account_id)
        .bind(command.decided_at_ms)
        .bind(due_at)
        .bind(profile.as_str())
        .bind(command.character_id)
        .bind(command.operation_id)
        .execute(&mut *tx)
        .await?;
        assert!(
            record(&mut tx, &fixture_profiles, &command)
                .await?
                .is_some()
        );
        commands.push(command);
    }
    tx.commit().await?;

    let confirm = async |command: &Command, generation| -> TestResult {
        let bytes = format!(
            concat!(
                r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","sanction_stream_id":"{}","#,
                r#""command_digest":"{}","receipt_revision":1,"state":"APPLIED","result_code":"OK","#,
                r#""accepted_decision_revision":1,"stream_state":"ACTIVE","effective_until_ms":{},"#,
                r#""runtime_effect":"ONLINE_APPLIED","capability_revision":"enforcement.1","#,
                r#""recovery_generation":{},"decided_at_ms":{}}}"#,
            ),
            command.operation_id,
            command.sanction_stream_id,
            digest(&command.encode()?),
            due_at,
            generation,
            due_at - 30_000,
        );
        let receipt = Receipt::decode(&oteryn_internal_api::canonical::decode(
            bytes.as_bytes(),
            1024,
            4,
        )?)?;
        ingest(&db.pool, &receipt, bytes.as_bytes()).await?;
        Ok(())
    };
    for command in &commands {
        confirm(command, 1).await?;
    }

    let event = Uuid::now_v7();
    let mut tx = db.pool.begin().await?;
    query("SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;
    query("INSERT INTO character_restore_notices
           (restore_event_id,notice_json,new_recovery_generation) VALUES($1,$2,'00000000000000000002')")
        .bind(event)
        .bind(format!(
            r#"{{"contract_version":1,"operation":"PublishGameRestoreNoticeV1","source_authority":"oteryn-game/restore","restore_event_id":"{event}","restored_generation":"1","new_recovery_generation":"2","restore_point":"1792757050","backup_label":"worker-test"}}"#
        ))
        .execute(&mut *tx)
        .await?;
    assert_eq!(reopen_in_tx(&mut tx, event, 1, 2).await?, 2);
    tx.commit().await?;

    let registry = configured(db.pool.clone()).await?;
    let run_expiry = async |key| -> TestResult {
        db.enqueue(ENFORCEMENT_EXPIRY_JOB, key, 1).await?;
        assert_eq!(registry.batch(&db.pool).await?, 1);
        Ok(())
    };
    let expired = || {
        outbox::query_as::<_, (Uuid, i64)>(
            "SELECT sanction_stream_id,decision_revision FROM support_enforcement_commands
             WHERE intent='EXPIRE'",
        )
        .fetch_all(&db.pool)
    };

    run_expiry("awaiting-restored-receipts").await?;
    assert!(expired().await?.is_empty());
    for command in &commands {
        confirm(command, 2).await?;
    }
    // The restore endpoint acknowledges a reconciled notice on the next poll.
    let mut tx = db.pool.begin().await?;
    assert_eq!(
        oteryn_support::sanctions::enforcement::outstanding_count_in_tx(&mut tx, event).await?,
        0
    );
    query("UPDATE character_restore_notices SET acknowledged_at=clock_timestamp() WHERE restore_event_id=$1")
        .bind(event)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    run_expiry("confirmed-after-restore").await?;
    run_expiry("retry-after-expiry").await?;
    assert_eq!(outbox::counts(&db.pool).await?.done, 3);
    assert_eq!(expired().await?, [(commands[0].sanction_stream_id, 1)]);
    assert!(
        query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM support_enforcement_commands c
             JOIN audit_log a ON a.id=(convert_from(c.command,'UTF8')::jsonb->>'audit_ref')::uuid
             WHERE c.sanction_stream_id=$1 AND c.intent='EXPIRE' AND a.actor IS NULL
               AND a.action='game.enforcement.expiry_requested' AND a.target=$1::uuid::text)",
        )
        .bind(commands[0].sanction_stream_id)
        .fetch_one(&db.pool)
        .await?
    );
    db.close().await
}

#[tokio::test]
async fn configured_worker_schedules_and_cancels_unpaid_coin_orders() -> TestResult {
    const CHILD: &str = "PORTAL_TEST_COIN_EXPIRY_WORKER";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "worker::tests::configured_worker_schedules_and_cancels_unpaid_coin_orders", "--nocapture"])
            .env(CHILD, "true")
            .env("PORTAL_COIN_PURCHASES_ENABLED", "true")
            .env("OTERYN_REFUNDS_ENABLED", "true")
            .env("OTERYN_PUBLIC_ORIGIN", "https://checkout.example")
            .env("OTERYN_ENV", "testing")
            .output()?;
        assert!(result.status.success(), "{}\n{}", String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr));
        return Ok(());
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let older = query_scalar::<_, Uuid>("WITH quote AS (
        INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
        VALUES (uuidv7(),uuidv7(),uuidv7(),100,499,'PLN',2,'testing',now()-interval '1 hour')
        RETURNING id,payer_account_id,package_id
    ) INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,
             currency,exponent,environment,payment_intent_id,state,code,checkout_url,created_at)
      SELECT uuidv7(),payer_account_id,uuidv7(),id,package_id,100,499,'PLN',2,'testing',uuidv7(),
             'awaiting_payment','COIN_ORDER_AWAITING_PAYMENT','https://checkout.example',now()-interval '24 hours'
      FROM quote RETURNING id").fetch_one(&db.pool).await?;
    let registry = configured(db.pool.clone()).await?;
    assert_eq!(registry.schedules.get(oteryn_payments::order_expiry::JOB_KIND), Some(&60));
    assert!(registry.handlers.contains_key(oteryn_payments::refund_policy::JOB_KIND));
    registry.schedule(&db.pool).await?;
    for _ in 0..3 {
        registry.batch(&db.pool).await?;
    }
    let (code, checkout_url, audits): (String, Option<String>, i64) = outbox::query_as(
        "SELECT code,checkout_url,(SELECT count(*) FROM audit_log WHERE action='coin_purchase.cancelled')
         FROM coin_purchase_orders WHERE id=$1",
    ).bind(older).fetch_one(&db.pool).await?;
    assert_eq!((code.as_str(), checkout_url, audits), ("COIN_ORDER_CANCELLED", None, 1));
    db.close().await
}


#[tokio::test]
async fn configured_enforcement_alarm_scans_history_and_recovers_after_restart() -> TestResult {
    use oteryn_internal_api::canonical;
    use oteryn_support::sanctions::enforcement::{
        Command, Intent, Profile, Receipt, digest, ingest,
    };
    use tracing_subscriber::{Layer, layer::SubscriberExt};

    const KIND: &str = "support.enforcement-result-overdue";
    const LEGACY_KIND: &str = "support.enforcement.result-overdue";
    const ALARM: &str = "support.enforcement_result_overdue";
    const FLAG: &str = "PORTAL_GAME_ENFORCEMENT_ENABLED";
    const CHILD: &str = "PORTAL_TEST_ENFORCEMENT_ALARM_CHILD";
    const TEST: &str =
        "worker::tests::configured_enforcement_alarm_scans_history_and_recovers_after_restart";
    let mode = std::env::var(CHILD).ok();
    if mode.is_none() {
        if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
            eprintln!("SKIPPED PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(());
        }
        for mode in ["true", "off"] {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, mode)
                .env_remove(FLAG)
                .envs((mode == "true").then_some((FLAG, mode)))
                .output()?;
            assert!(
                output.status.success(),
                "flag {mode}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("running 1 test"));
        }
        return Ok(());
    }

    #[derive(Clone, Default)]
    struct Alarms(Arc<std::sync::Mutex<Vec<String>>>);
    impl<S: tracing::Subscriber> Layer<S> for Alarms {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if event.metadata().name() == ALARM
                && let Ok(mut alarms) = self.0.lock()
            {
                event.record(
                    &mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                        if field.name() == "operation_ref" {
                            alarms.push(format!("{value:?}"));
                        }
                    },
                );
            }
        }
    }

    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let mut registry = configured(db.pool.clone()).await?;
    if mode.as_deref() == Some("off") {
        for kind in [KIND, LEGACY_KIND] {
            assert!(!registry.schedules.contains_key(kind));
            assert!(!registry.handlers.contains_key(kind));
            assert!(registry.disabled.iter().any(|disabled| disabled == kind));
        }
        return db.close().await;
    }
    assert!(
        registry.schedules.contains_key(KIND),
        "enforcement alarm must be scheduled"
    );
    assert!(!registry.schedules.contains_key(LEGACY_KIND));
    assert!(registry.handlers.contains_key(LEGACY_KIND));
    registry.schedules.retain(|kind, _| kind == KIND);
    let alarms = Alarms::default();
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(alarms.clone()))?;

    let overdue = Uuid::now_v7();
    let late_applied = Uuid::now_v7();
    let late_pending = Uuid::now_v7();
    let older_due: Vec<_> = (1..=64).map(|_| Uuid::now_v7()).collect();
    let mut expected_scan: Vec<_> = older_due
        .iter()
        .chain([&overdue])
        .map(Uuid::to_string)
        .collect();
    expected_scan.sort();
    // Late receipts record their alarms during ingestion, before the worker scans.
    let mut expected = expected_scan.clone();
    expected.extend([late_applied.to_string(), late_pending.to_string()]);
    expected.sort();
    // Neither a page of settled history nor the former 64-row cursor limit
    // should delay an alarm when all due candidates fit in one batch.
    const SETTLED_HISTORY_AGE: i32 = 900;
    let settled_history = (1i64..=1024).map(|position| {
        (position, Uuid::now_v7(), SETTLED_HISTORY_AGE, Some(("APPLIED", "OK")))
    });
    let recent = (1025..=2048).map(|position| (position, Uuid::now_v7(), 0, None));
    let older_due = (2049..=2112).zip(older_due).map(|(position, id)| (position, id, 600, None));
    for (position, operation_id, age, result) in settled_history.chain(recent).chain(older_due).chain([
        (2113, overdue, 300, None),
        (2114, Uuid::now_v7(), 240, None),
        (2115, late_applied, 300, Some(("APPLIED", "OK"))),
        (2116, late_pending, 300, Some(("ACCEPTED_PENDING", "PENDING_RUNTIME"))),
    ]) {
        let command = Command {
            operation_id,
            sanction_stream_id: Uuid::now_v7(),
            intent: Intent::Apply,
            profile: Profile::Mute,
            decision_revision: 1,
            prior_decision_revision: None,
            policy_revision: 1,
            account_id: Uuid::now_v7(),
            character_id: Uuid::now_v7(),
            effective_at_ms: Some(1_700_000_000_000),
            expires_at_ms: Some(1_700_003_600_000),
            reason_code: Some(1),
            decided_at_ms: 1_700_000_000_000,
            audit_ref: Uuid::now_v7(),
            correlation_id: Uuid::now_v7(),
        };
        let bytes = command.encode()?;
        let command_digest = digest(&bytes);
        query("INSERT INTO support_enforcement_commands
            (position,operation_id,sanction_stream_id,decision_revision,intent,profile,account_id,
             character_id,command,command_digest,created_at)
            VALUES ($1,$2,$3,1,'APPLY','MUTE',$4,$5,$6,$7,statement_timestamp()-make_interval(secs=>$8))")
            .bind(position).bind(operation_id).bind(command.sanction_stream_id)
            .bind(command.account_id).bind(command.character_id).bind(bytes).bind(&command_digest)
            .bind(f64::from(age)).execute(&db.pool).await?;
        if let Some((state, code)) = result {
            let receipt = include_str!(
                "../../../../docs/contracts/fixtures/game-enforcement-wire-v1/result-applied.json"
            )
            .trim_end()
            .replace(
                "019a0000-0000-7000-8000-000000000101",
                &operation_id.to_string(),
            )
            .replace(
                "019a0000-0000-7000-8000-000000000201",
                &command.sanction_stream_id.to_string(),
            )
            .replace(
                "54184dd57a532cf775eb9096898f9ca22c2f258e33f5693afc3af40a3511035f",
                &command_digest,
            )
            .replace("\"APPLIED\"", &format!("\"{state}\""))
            .replace("\"OK\"", &format!("\"{code}\""));
            let value = canonical::decode(receipt.as_bytes(), 1024, 4)?;
            let decoded = Receipt::decode(&value)?;
            if age == SETTLED_HISTORY_AGE {
                query("INSERT INTO support_enforcement_results
                    (operation_id, receipt_revision, state, terminal, result, result_digest, received_at)
                    SELECT operation_id, $2, $3, $4, $5, $6, created_at + interval '1 minute'
                    FROM support_enforcement_commands WHERE operation_id = $1")
                    .bind(operation_id)
                    .bind(decoded.receipt_revision)
                    .bind(&decoded.state)
                    .bind(decoded.terminal())
                    .bind(receipt.as_bytes())
                    .bind(digest(receipt.as_bytes()))
                    .execute(&db.pool)
                    .await?;
            } else {
                ingest(&db.pool, &decoded, receipt.as_bytes()).await?;
            }
        }
    }
    let journal = async || -> Result<_, sqlx::Error> {
        let commands: Vec<serde_json::Value> = query_scalar(
            "SELECT to_jsonb(c) FROM support_enforcement_commands c ORDER BY position",
        )
        .fetch_all(&db.pool)
        .await?;
        let results: Vec<serde_json::Value> = query_scalar(
            "SELECT to_jsonb(r) FROM support_enforcement_results r ORDER BY operation_id,receipt_revision",
        ).fetch_all(&db.pool).await?;
        Ok((commands, results))
    };
    let before = journal().await?;
    registry.schedule(&db.pool).await?;
    assert_eq!(registry.batch(&db.pool).await?, 1);
    let state: String =
        query_scalar("SELECT state FROM outbox WHERE kind=$1 AND schedule_slot IS NOT NULL")
            .bind(KIND)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(state, "done");
    let logged = || -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let mut operations = alarms.0.lock().map_err(|_| "alarm capture lock poisoned")?.clone();
        operations.sort();
        Ok(operations)
    };
    assert_eq!(logged()?, expected_scan);
    assert_eq!(journal().await?, before);

    // A queued legacy invocation after a worker restart shares the same
    // durable claim and cannot raise the alarm again.
    let restarted = configured(db.pool.clone()).await?;
    let legacy = db.enqueue(LEGACY_KIND, "queued-legacy-alarm", 1).await?;
    assert_eq!(restarted.batch(&db.pool).await?, 1);
    let state: String = query_scalar("SELECT state FROM outbox WHERE id = $1")
        .bind(legacy)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(state, "done");
    let mut targets: Vec<String> = query_scalar("SELECT target FROM audit_log WHERE action = $1")
        .bind(ALARM)
        .fetch_all(&db.pool)
        .await?;
    targets.sort();
    assert_eq!(targets, expected);
    assert_eq!(logged()?, expected_scan);
    assert_eq!(journal().await?, before);
    db.close().await
}

#[tokio::test]
async fn rollback_worker_preserves_new_producer_jobs_without_claiming_them() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let registry = configured(db.pool.clone()).await?;
    db.enqueue("email.staff-invite", "invite", 5).await?;
    db.enqueue("operations.refresh-statistics", "statistics", 1).await?;
    db.enqueue("unknown.fixture-kind", "unknown", 5).await?;

    assert_eq!(registry.batch(&db.pool).await?, 1);
    let rows: Vec<(String, String, i32, bool, Option<String>)> =
        outbox::query_as("SELECT kind,state,attempts,leased_until IS NULL,last_error FROM outbox ORDER BY kind")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(
        rows,
        [
            ("email.staff-invite".into(), "pending".into(), 0, true, None),
            (
                "operations.refresh-statistics".into(),
                "pending".into(),
                0,
                true,
                None,
            ),
            (
                "unknown.fixture-kind".into(),
                "dead".into(),
                1,
                true,
                Some("unknown job kind: unknown.fixture-kind".into()),
            ),
        ]
    );
    db.close().await
}

#[tokio::test]
async fn missing_reset_smtp_refuses_browser_admission_but_preserves_other_jobs() -> TestResult {
    use axum::{
        Extension,
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Request, StatusCode, header},
    };
    use tower::ServiceExt;

    const CASE: &str = "PORTAL_TEST_RESET_SMTP_CASE";
    if let Ok(mode) = std::env::var(CASE) {
        let db = Database::new().await?.ok_or("PostgreSQL is required")?;
        let app = crate::reset_http::configured_router(db.pool.clone()).layer(Extension(
            ConnectInfo("127.0.0.2:2345".parse::<std::net::SocketAddr>()?),
        ));
        let response = app
            .clone()
            .oneshot(Request::get("/en/forgot-password").body(Body::empty())?)
            .await?;
        if mode == "invalid_override" {
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert!(matches!(
                configured(db.pool.clone()).await,
                Err(error) if error.to_string() == "SMTP configuration invalid"
            ));
            return db.close().await;
        }
        let registry = configured(db.pool.clone()).await?;
        let reset_kind = "email.password-reset";
        if mode != "missing" {
            assert_eq!(response.status(), StatusCode::OK);
            assert!(registry.handlers.contains_key(reset_kind));
            assert!(registry.handlers.contains_key(oteryn_notify::EMAIL_JOB));
            if mode == "portal_sender" {
                query(
                    "INSERT INTO accounts (email,password_hash,locale,status,email_verified_at)
                     VALUES ('reset@example.test','unused','en','active',now())",
                )
                .execute(&db.pool)
                .await?;
                let cookie = response.headers()[header::SET_COOKIE]
                    .to_str()?
                    .split(';')
                    .next()
                    .ok_or("reset session cookie missing")?
                    .to_owned();
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
                let csrf = html
                    .split_once("name=\"_csrf\" value=\"")
                    .and_then(|(_, value)| value.split_once('"'))
                    .map(|(token, _)| token)
                    .ok_or("reset form CSRF token missing")?;
                let submit = |csrf| {
                    Request::post("/en/forgot-password")
                        .header(header::COOKIE, &cookie)
                        .header(header::ORIGIN, "https://portal.example.test")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(format!(
                            "_csrf={csrf}&email=reset%40example.test"
                        )))
                };
                let refused = app.clone().oneshot(submit("invalid")?).await?;
                assert_eq!(refused.status(), StatusCode::FORBIDDEN);
                assert_eq!(outbox::counts(&db.pool).await?.pending, 0);
                let accepted = app.oneshot(submit(csrf)?).await?;
                assert_eq!(accepted.status(), StatusCode::FOUND);
                let queued: bool = query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM outbox WHERE kind=$1 AND state='pending')",
                )
                .bind(reset_kind)
                .fetch_one(&db.pool)
                .await?;
                assert!(queued);
            }
        } else {
            assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
            assert!(registry.disabled.iter().any(|kind| kind == reset_kind));
            let completion = app
                .clone()
                .oneshot(
                    axum::http::Request::get("/en/reset-password")
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            assert_eq!(completion.status(), axum::http::StatusCode::OK);
            let post = app
                .oneshot(
                    axum::http::Request::post("/en/forgot-password")
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            assert_eq!(post.status(), axum::http::StatusCode::FORBIDDEN);
            assert_eq!(outbox::counts(&db.pool).await?.pending, 0);
            db.enqueue(reset_kind, "preserved", 5).await?;
            db.enqueue("cleanup.tokens", "unrelated", 1).await?;
            assert_eq!(registry.batch(&db.pool).await?, 1);
            assert_eq!(outbox::counts(&db.pool).await?.done, 1);
            let state: (String, i32) = outbox::query_as(
                "SELECT state,attempts FROM outbox WHERE kind='email.password-reset'",
            )
            .fetch_one(&db.pool)
            .await?;
            assert_eq!(state, ("pending".into(), 0));
        }
        return db.close().await;
    }

    for mode in ["portal_sender", "configured", "invalid_override", "missing"] {
        let mut cmd = std::process::Command::new(std::env::current_exe()?);
        cmd.args([
            "--exact",
            "worker::tests::missing_reset_smtp_refuses_browser_admission_but_preserves_other_jobs",
            "--nocapture",
        ])
        .env(CASE, mode)
        .env_remove("OTERYN_ACCOUNT_SESSIONS")
        .env_remove("OTERYN_ACCOUNT_LOGIN")
        .env_remove("OTERYN_ACCOUNT_PASSKEYS")
        .env_remove("OTERYN_ACCOUNT_CREDENTIALS")
        .env_remove("OTERYN_ACCOUNT_EMAIL_CHANGE")
        .env_remove(weekly::DELIVERY_MODE_ENV)
        .env_remove("OTERYN_SMTP_TLS_MODE")
        .env_remove("OTERYN_SMTP_PORT")
        .env("OTERYN_ACCOUNT_PASSWORD_RESET", "true")
        .env("OTERYN_RESET_DELIVERY_KEY", "11".repeat(32))
        .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
        .env_remove("OTERYN_SMTP_HOST")
        .env_remove("OTERYN_SMTP_USERNAME")
        .env_remove("OTERYN_SMTP_PASSWORD")
        .env_remove("OTERYN_MAIL_FROM")
        .env_remove("OTERYN_SMTP_FROM");
        if mode != "missing" {
            cmd.env("OTERYN_SMTP_HOST", "smtp.example.test")
                .env("OTERYN_SMTP_USERNAME", "fixture")
                .env("OTERYN_SMTP_PASSWORD", "fixture")
                .env("OTERYN_MAIL_FROM", "fixture@example.test");
        }
        match mode {
            "configured" => cmd.env("OTERYN_SMTP_FROM", "security@example.test"),
            "invalid_override" => cmd.env("OTERYN_SMTP_FROM", "invalid sender"),
            _ => &mut cmd,
        };
        let output = cmd.output()?;
        assert!(
            output.status.success(),
            "{mode}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

#[test]
fn staff_invite_recovery_survives_disabled_worker_and_restart() -> TestResult {
    staff_invite_recovery_handoff(false)
}

#[test]
fn staff_invite_recovery_survives_predecessor_killing_current_slot() -> TestResult {
    staff_invite_recovery_handoff(true)
}

fn staff_invite_recovery_handoff(predecessor: bool) -> TestResult {
    use oteryn_admin::staff_invites::{self, DeliveryDecision, MAIL_KIND};
    use oteryn_identity::{reset::DeliveryKey, verify::token_hash};

    const PHASE: &str = "PORTAL_TEST_STAFF_INVITE_RECOVERY_PHASE";
    const SCHEMA: &str = "PORTAL_TEST_STAFF_INVITE_RECOVERY_SCHEMA";
    const RECOVERY: &str = "cleanup.staff-invite-rollback";
    let test_name = if predecessor {
        "worker::tests::staff_invite_recovery_survives_predecessor_killing_current_slot"
    } else {
        "worker::tests::staff_invite_recovery_survives_disabled_worker_and_restart"
    };
    let key_text = "ab".repeat(32);
    let runtime = tokio::runtime::Runtime::new()?;
    if let Ok(phase) = std::env::var(PHASE) {
        return runtime.block_on(async {
            let options: sqlx::postgres::PgConnectOptions =
                std::env::var("PORTAL_TEST_DATABASE_URL")?.parse()?;
            let pool = outbox::PgPoolOptions::new()
                .connect_with(options.options([("search_path", std::env::var(SCHEMA)?)]))
                .await?;
            let mut registry = configured(pool.clone()).await?;
            let enabled = !matches!(phase.as_str(), "off" | "predecessor");
            assert_eq!(registry.handlers.contains_key(RECOVERY), enabled);
            assert_eq!(registry.staff_invite_recovery.is_some(), enabled);
            assert!(!registry.schedules.contains_key(RECOVERY));
            if phase == "off" {
                use axum::{
                    body::Body,
                    http::{Request, StatusCode},
                };
                use tower::ServiceExt;

                assert!(registry.handlers.contains_key("email.verify"));
                assert!(registry.handlers.contains_key("email.account_exists"));
                let app = oteryn_admin::staff_invites::router(
                    pool.clone(),
                    crate::registration_delivery::staff_invite_key(&pool),
                )?
                .merge(oteryn_admin::console::configured_router(pool.clone())?);
                for path in [
                    "/admin",
                    "/admin/staff-invites",
                    "/pl/staff-invite",
                    "/en/staff-invite",
                ] {
                    let request = Request::builder().uri(path).body(Body::empty())?;
                    assert_eq!(
                        app.clone().oneshot(request).await?.status(),
                        StatusCode::NOT_FOUND
                    );
                }
            }
            if phase == "predecessor" {
                // The previous binary's disabled list omitted this kind. Let
                // the actual worker claim it and take its unknown-kind path.
                registry.disabled.retain(|kind| kind != RECOVERY);
                return registry.batch(&pool).await.map(|_| ());
            }
            if phase == "restart" {
                // Observe the committed recovery before handing the mail off to
                // SMTP. Exercise the worker loop with its real configuration.
                registry.disabled.push(MAIL_KIND.into());
                registry.schedules.clear();
                let (stop, shutdown) = tokio::sync::oneshot::channel();
                let worker = run_until(
                    pool.clone(),
                    registry,
                    async {
                        let _ = shutdown.await;
                    },
                    Duration::from_secs(15),
                    || {},
                );
                let observe = async {
                    tokio::time::timeout(Duration::from_secs(8), async {
                        loop {
                            let restored: i64 = query_scalar(
                                "SELECT count(*) FROM outbox WHERE kind=$1 AND state='pending'",
                            )
                            .bind(MAIL_KIND)
                            .fetch_one(&pool)
                            .await?;
                            if restored == 2 {
                                return Ok::<(), sqlx::Error>(());
                            }
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    })
                    .await
                    .map_err(|_| "enabled worker did not restore mail despite the dead schedule slot")??;
                    let _ = stop.send(());
                    Ok(())
                };
                return tokio::try_join!(worker, observe).map(|_| ());
            }
            if phase == "schedule" {
                // Use the historical scheduler to put a legacy slot on disk.
                outbox::schedule(&pool, RECOVERY, 60).await?;
            } else {
                registry.batch(&pool).await?;
            }
            Ok(())
        });
    }

    runtime.block_on(async {
        let db = Database::new().await?.ok_or("PostgreSQL required")?;
        let key = DeliveryKey::parse(&key_text).ok_or("test delivery key")?;
        let mut tx = db.pool.begin().await?;
        let issuer: Uuid = query_scalar(
            "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
             VALUES ('manager@example.test','unused','en','active',now()) RETURNING id",
        )
        .fetch_one(&mut *tx)
        .await?;
        query(
            "INSERT INTO account_roles(account_id,role_id)
             SELECT $1,id FROM roles WHERE key IN ('platform_admin','support')",
        )
        .bind(issuer)
        .execute(&mut *tx)
        .await?;
        let mut mail = Vec::new();
        for (locale, matches, live) in [
            ("pl", true, true),
            ("en", true, true),
            ("en", false, true),
            ("pl", true, false),
        ] {
            let invite = Uuid::now_v7();
            let email = format!("{invite}@example.test");
            let token = oteryn_identity::verify::new_token()?;
            query(
                "INSERT INTO staff_invites(id,email,role_ids,invited_by,token_hash,locale,created_at,expires_at)
                 SELECT $1,$2,ARRAY[id],$3,$4,$5,now()-interval '1 minute',
                        now()+make_interval(secs => $6)
                 FROM roles WHERE key='support'",
            )
            .bind(invite)
            .bind(email)
            .bind(issuer)
            .bind(token_hash(&token))
            .bind(locale)
            .bind(match (live, predecessor) {
                (true, true) => 30.0,
                (true, false) => 300.0,
                (false, _) => -1.0,
            })
            .execute(&mut *tx)
            .await?;
            let ciphertext = key.seal(if matches { &token } else { "different token" })?;
            let payload = serde_json::json!({"invite": invite, "ciphertext": ciphertext}).to_string();
            let id = outbox::enqueue(
                &mut tx, MAIL_KIND, &payload, &invite.to_string(), OffsetDateTime::now_utc(), 5,
            )
            .await?;
            mail.push((id, locale, token, matches && live));
        }
        tx.commit().await?;
        // Recreate what a worker predating staff invites did to these rows.
        let discarded = outbox::claim(&db.pool, 16, 60).await?;
        assert_eq!(discarded.len(), mail.len());
        for job in &discarded {
            assert!(
                outbox::finish(&db.pool, job, Some("unknown job kind: email.staff-invite"), true)
                    .await?
            );
        }
        let unknown = db.enqueue("unknown.staff-invite-test", "unknown", 1).await?;

        let run_phase = |phase| -> TestResult {
            let output = std::process::Command::new(std::env::current_exe()?)
                .env_clear()
                .args(["--exact", test_name])
                .env(PHASE, phase)
                .env(SCHEMA, &db.schema)
                .env("PORTAL_TEST_DATABASE_URL", std::env::var("PORTAL_TEST_DATABASE_URL")?)
                .env("OTERYN_ENV", "testing")
                .env("OTERYN_ADMIN_CONSOLE", "true")
                .env(
                    "OTERYN_ADMIN_PANEL",
                    if matches!(phase, "off" | "predecessor") { "false" } else { "true" },
                )
                .env("OTERYN_SMTP_HOST", "localhost")
                .env("OTERYN_SMTP_USERNAME", "test-sender")
                .env("OTERYN_SMTP_PASSWORD", "test-password")
                .env("OTERYN_SMTP_FROM", "security@example.test")
                .env("OTERYN_MAIL_FROM", "portal@example.test")
                .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
                .env("OTERYN_RESET_DELIVERY_KEY", &key_text)
                .output()?;
            assert!(
                output.status.success(),
                "{phase}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(())
        };
        run_phase("schedule")?;
        let slot: Uuid =
            query_scalar("SELECT id FROM outbox WHERE kind=$1 AND schedule_slot IS NOT NULL")
                .bind(RECOVERY)
                .fetch_one(&db.pool)
                .await?;
        run_phase("off")?;
        let row: (String, i32, Option<String>) =
            outbox::query_as("SELECT state,attempts,last_error FROM outbox WHERE id=$1")
                .bind(slot)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(row, ("pending".into(), 0, None));
        let refused: String =
            query_scalar("SELECT last_error FROM outbox WHERE id=$1 AND state='dead'")
                .bind(unknown)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(refused, "unknown job kind: unknown.staff-invite-test");

        if predecessor {
            // Also poison the next minute key so a clock boundary during this
            // test cannot accidentally give the restart a fresh slot.
            query(
                "INSERT INTO outbox(kind,payload,idempotency_key,schedule_slot)
                 SELECT kind,payload,'schedule:'||(schedule_slot+1),schedule_slot+1
                 FROM outbox WHERE id=$1",
            )
            .bind(slot)
            .execute(&db.pool)
            .await?;
            run_phase("predecessor")?;
            let poisoned: i64 = query_scalar(
                "SELECT count(*) FROM outbox WHERE kind=$1 AND state='dead'
                   AND last_error='unknown job kind: '||kind",
            )
            .bind(RECOVERY)
            .fetch_one(&db.pool)
            .await?;
            assert_eq!(poisoned, 2);

            // Roll back the first recovery update. A sequence survives the
            // rollback and lets the same worker's next pass succeed.
            sqlx::raw_sql(
                "CREATE SEQUENCE invite_recovery_attempts;
                 CREATE FUNCTION fail_first_invite_recovery() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN
                     IF nextval('invite_recovery_attempts') = 1 THEN
                         RAISE EXCEPTION 'simulated transient recovery error';
                     END IF;
                     RETURN NEW;
                 END;
                 $$;
                 CREATE TRIGGER fail_first_invite_recovery BEFORE UPDATE ON outbox
                 FOR EACH ROW WHEN (
                     OLD.kind='email.staff-invite' AND OLD.state='dead' AND NEW.state='pending'
                 ) EXECUTE FUNCTION fail_first_invite_recovery()",
            )
            .execute(&db.pool)
            .await?;
            run_phase("restart")?;
            run_phase("restart")?;
            let update_attempts: i64 =
                query_scalar("SELECT last_value FROM invite_recovery_attempts")
                    .fetch_one(&db.pool)
                    .await?;
            assert_eq!(update_attempts, 3);
            let terminal_slots: Vec<String> = query_scalar(
                "SELECT state FROM outbox WHERE kind=$1 ORDER BY schedule_slot",
            )
            .bind(RECOVERY)
            .fetch_all(&db.pool)
            .await?;
            assert_eq!(terminal_slots, ["dead", "dead"]);
        } else {
            // Leave an expired lease as if an enabled worker stopped after claiming.
            let interrupted = outbox::claim(&db.pool, 16, 60).await?;
            assert_eq!(interrupted.len(), 1);
            assert_eq!(interrupted[0].id, slot);
            query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE id=$1")
                .bind(slot)
                .execute(&db.pool)
                .await?;
            run_phase("resume")?;
            assert!(!outbox::finish(&db.pool, &interrupted[0], None, false).await?);
            let row: (String, i32) =
                outbox::query_as("SELECT state,attempts FROM outbox WHERE id=$1")
                    .bind(slot)
                    .fetch_one(&db.pool)
                    .await?;
            assert_eq!(row, ("done".into(), 2));
        }

        for (id, locale, token, matches) in mail {
            let (state, attempts, payload, due): (String, i32, String, bool) = outbox::query_as(
                "SELECT state,attempts,payload::text,run_after<=now() FROM outbox WHERE id=$1",
            )
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
            assert_eq!(attempts, 1);
            if matches {
                assert_eq!(state, "pending");
                assert!(due);
                let DeliveryDecision::Send { locale: actual, token: recovered, .. } =
                    staff_invites::delivery(&db.pool, &key, &payload).await?
                else {
                    return Err("recovered mail should be deliverable".into());
                };
                assert_eq!(actual, locale);
                assert!(recovered == token);
            } else {
                assert_eq!(state, "dead");
                assert!(matches!(
                    staff_invites::delivery(&db.pool, &key, &payload).await?,
                    DeliveryDecision::Closed
                ));
            }
        }
        db.close().await
    })
}

#[tokio::test]
async fn weekly_email_without_unsubscribe_routes_disables_only_weekly_jobs() -> TestResult {
    use oteryn_playerdata::reports::{Flags, Reports};

    let reports = Reports {
        pool: sqlx::PgPool::connect_lazy("postgres://weekly.invalid/portal")?,
        source: Arc::new(WeeklyTestSource {
            unavailable: Vec::new(),
            interrupted: Uuid::nil(),
            outage: std::sync::atomic::AtomicBool::new(false),
            stalled: false,
        }),
        flags: Flags {
            enabled: true,
            weekly_email: true,
        },
    };
    // A valid HTTPS origin with an unsubscribe URL that has no localized route.
    let unsubscribe = oteryn_notify::Unsubscribe::new(
        vec![42; 32],
        "https://portal.example.test/en/account".into(),
    )
    .map_err(|e| e.to_string())?;
    assert!(!unsubscribe.operational_ready());
    let mut registry = Registry::default();
    register_weekly_reports(
        &mut registry,
        reports,
        Arc::new(oteryn_notify::CaptureSender::default()),
        unsubscribe,
        "https://portal.example.test".into(),
    )?;
    assert!(
        !registry
            .schedules
            .contains_key("journal.weekly-email.schedule")
    );
    assert!(
        !registry
            .handlers
            .contains_key("journal.weekly-email.deliver")
    );
    for job in ["journal.weekly-email.schedule", "journal.weekly-email.deliver"] {
        assert!(registry.disabled.iter().any(|name| name == job), "{job}");
    }
    Ok(())
}

#[tokio::test]
async fn postgres_periodic_scans_coalesce_and_preserve_retries() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let mut registry = Registry::default();
    registry.cleanup("scan", 60, Arc::new(Counter(Arc::default())))?;
    query("INSERT INTO outbox(kind,payload,idempotency_key,schedule_slot,attempts)
        SELECT 'scan','{}','schedule:'||n,n,CASE WHEN n=1 THEN 1 ELSE 0 END FROM generate_series(1,80) n")
        .execute(&db.pool).await?;
    db.enqueue("scan","domain",5).await?;
    tokio::try_join!(registry.schedule(&db.pool),registry.schedule(&db.pool))?;
    registry.schedule(&db.pool).await?;
    let keys: Vec<String> = query_scalar("SELECT idempotency_key FROM outbox WHERE kind='scan' ORDER BY idempotency_key").fetch_all(&db.pool).await?;
    assert_eq!(keys, ["domain","schedule:1","schedule:80"]);
    db.close().await
}

#[tokio::test]
async fn postgres_locked_scheduler_keeps_consuming_and_recovers() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let mut registry = Registry::default();
    let processed = Arc::new(AtomicUsize::new(0));
    registry.cleanup("blocked", 3600, Arc::new(Counter(Arc::default())))?;
    registry.cleanup("other", 3600, Arc::new(Counter(processed.clone())))?;
    let mut lock = db.pool.begin().await?;
    query("SELECT pg_advisory_xact_lock(hashtextextended('outbox-schedule:' || current_schema() || ':blocked', 0))")
        .execute(&mut *lock).await?;
    let stop = tokio::sync::Notify::new();
    let observe = async {
        while processed.load(Ordering::SeqCst)==0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!query_scalar::<_,bool>("SELECT EXISTS(SELECT FROM outbox WHERE kind='blocked')").fetch_one(&db.pool).await?);
        lock.rollback().await?;
        while !query_scalar::<_,bool>("SELECT EXISTS(SELECT FROM outbox WHERE kind='blocked' AND state='done')").fetch_one(&db.pool).await? {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stop.notify_one();
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    tokio::time::timeout(Duration::from_secs(8),async {
        tokio::try_join!(run_until(db.pool.clone(),registry,stop.notified(),Duration::from_millis(50),||{}),observe)
    }).await??;
    db.close().await
}
