use super::Maintenance;
use crate::sanctions::enforcement::{self, Command, Intent, Profile, Receipt, Settings};
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use oteryn_db::outbox::Cleanup;
use oteryn_internal_api::canonical;
use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
use sqlx::{
    PgPool,
    postgres::{PgListener, PgPoolOptions},
};
use time::{Duration, OffsetDateTime};
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const END_MS: i64 = 1_700_007_200_000;

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}

impl Database {
    async fn isolated() -> TestResult<Option<Self>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!(
                "SKIP enforcement maintenance PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset"
            );
            return Ok(None);
        };
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        let schema = format!("enforcement_maintenance_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .after_connect(move |connection, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(path)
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

    async fn new() -> TestResult<Option<Self>> {
        let Some(db) = Self::isolated().await? else {
            return Ok(None);
        };
        // The current receipt writer needs the restore fence and result epochs.
        // Keep maintenance separate so tests can exercise its legacy backfill.
        for migration in oteryn_db::MIGRATOR.iter().filter(|entry| {
            matches!(
                entry.version,
                20261105160001
                    | 20261105160020
                    | 20261105170000
                    | 20261115100001
                    | 20261128130659
                    | 20261128130700
                    | 20261128130701
                    | 20261128134200
                    | 20261128134801
            )
        }) {
            sqlx::raw_sql(migration.sql.as_ref())
                .execute(&db.pool)
                .await?;
        }
        Ok(Some(db))
    }

    async fn migrate_maintenance(&self) -> TestResult {
        let mut tx = self.pool.begin().await?;
        for version in [
            20261128130600,
            20261204107000,
            20261204107001,
            20261204109001,
            20261205091300,
        ] {
            apply_migration(&mut tx, version).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn record(&self, command: &Command) -> TestResult<enforcement::Recorded> {
        let mut tx = self.pool.begin().await?;
        let stored =
            enforcement::record(&mut tx, &settings(r#"["MUTE","JAIL"]"#).profiles, command)
                .await?
                .ok_or("command was not published")?;
        tx.commit().await?;
        Ok(stored)
    }

    async fn cleanup(self) -> TestResult {
        self.pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
        self.admin.close().await;
        Ok(())
    }
}

async fn apply_migration(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    version: i64,
) -> TestResult {
    let migration = oteryn_db::MIGRATOR
        .iter()
        .find(|entry| entry.version == version)
        .ok_or("enforcement or audit migration missing")?;
    sqlx::raw_sql(migration.sql.as_ref())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn settings(profiles: &str) -> Settings {
    Settings::from_lookup(|key| match key {
        "PORTAL_GAME_ENFORCEMENT_ENABLED" => Some("true".into()),
        "PORTAL_GAME_ENFORCEMENT_PROFILES" => Some(profiles.into()),
        _ => None,
    })
}

fn timed(profile: Profile) -> Command {
    Command {
        operation_id: Uuid::now_v7(),
        sanction_stream_id: Uuid::now_v7(),
        intent: Intent::Apply,
        profile,
        decision_revision: 2,
        prior_decision_revision: None,
        policy_revision: 7,
        account_id: Uuid::now_v7(),
        character_id: Uuid::now_v7(),
        effective_at_ms: Some(END_MS - 600_000),
        expires_at_ms: Some(END_MS),
        reason_code: Some(10),
        decided_at_ms: END_MS - 600_001,
        audit_ref: Uuid::now_v7(),
        correlation_id: Uuid::now_v7(),
    }
}

fn at(milliseconds: i64) -> TestResult<OffsetDateTime> {
    Ok(OffsetDateTime::from_unix_timestamp_nanos(
        i128::from(milliseconds) * 1_000_000,
    )?)
}

#[tokio::test]
async fn concurrent_workers_expire_only_the_current_due_enabled_decision() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let applied = timed(Profile::Mute);
    db.record(&applied).await?;
    let replacement = Command {
        operation_id: Uuid::now_v7(),
        audit_ref: Uuid::now_v7(),
        correlation_id: Uuid::now_v7(),
        intent: Intent::Replace,
        decision_revision: 5,
        prior_decision_revision: Some(applied.decision_revision),
        expires_at_ms: Some(END_MS + 1),
        ..applied
    };
    db.record(&replacement).await?;
    let revoked = timed(Profile::Mute);
    db.record(&revoked).await?;
    db.record(&Command {
        operation_id: Uuid::now_v7(),
        intent: Intent::Revoke,
        decision_revision: 3,
        prior_decision_revision: Some(revoked.decision_revision),
        effective_at_ms: None,
        expires_at_ms: None,
        ..revoked
    })
    .await?;
    db.record(&timed(Profile::Jail)).await?;
    db.migrate_maintenance().await?;

    let disabled = Maintenance::new(
        db.pool.clone(),
        Settings {
            profiles: settings(r#"["MUTE"]"#).profiles,
            ..Settings::default()
        },
    );
    assert_eq!(disabled.expire_due(at(END_MS + 2)?).await?, 0);
    let worker = Maintenance::new(db.pool.clone(), settings(r#"["MUTE"]"#));
    assert_eq!(worker.expire_due(at(END_MS)?).await?, 0);
    let now = at(END_MS + 2)?;
    let (first, second) = tokio::join!(worker.expire_due(now), worker.expire_due(now));
    assert_eq!(first? + second?, 1);
    assert_eq!(worker.expire_due(now).await?, 0);

    let (bytes, digest): (Vec<u8>, String) = sqlx::query_as(
        "SELECT command, command_digest FROM support_enforcement_commands WHERE intent = 'EXPIRE'",
    )
    .fetch_one(&db.pool)
    .await?;
    let json: serde_json::Value = serde_json::from_slice(&bytes)?;
    let operation_id: Uuid = serde_json::from_value(json["operation_id"].clone())?;
    let correlation_id: Uuid = serde_json::from_value(json["correlation_id"].clone())?;
    assert_ne!(operation_id, replacement.operation_id);
    let expected = Command {
        operation_id,
        intent: Intent::Expire,
        prior_decision_revision: None,
        effective_at_ms: None,
        expires_at_ms: None,
        reason_code: None,
        correlation_id,
        ..replacement
    };
    assert_ne!(correlation_id, replacement.correlation_id);
    assert_eq!(bytes, expected.encode()?);
    assert_eq!(digest, enforcement::digest(&bytes));
    let remaining: Vec<String> =
        sqlx::query_scalar("SELECT profile FROM support_enforcement_expiry_candidates")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(remaining, ["JAIL"]);
    db.cleanup().await
}

#[tokio::test]
async fn expiry_processes_one_bounded_batch_per_run() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    db.migrate_maintenance().await?;
    for _ in 0..101 {
        db.record(&timed(Profile::Mute)).await?;
    }
    let worker = Maintenance::new(db.pool.clone(), settings(r#"["MUTE"]"#));
    assert_eq!(worker.expire_due(at(END_MS)?).await?, 0);
    worker.clean().await?;
    let expires: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM support_enforcement_commands WHERE intent = 'EXPIRE'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(expires, 100);
    let now = at(END_MS + 1)?;
    assert_eq!(worker.expire_due(now).await?, 1);
    assert_eq!(worker.expire_due(now).await?, 0);
    db.cleanup().await
}

#[tokio::test]
async fn overdue_alarm_at_five_minutes_for_resultless_operations_only() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    for (state, result_code, stream_state, runtime_effect) in [
        ("ACCEPTED_PENDING", "PENDING_RUNTIME", "PENDING", "NONE"),
        ("APPLIED", "OK", "ACTIVE", "ONLINE_APPLIED"),
    ] {
        let command = timed(Profile::Mute);
        let stored = db.record(&command).await?;
        let body = format!(
            concat!(
                r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","sanction_stream_id":"{}","#,
                r#""command_digest":"{}","receipt_revision":1,"state":"{}","result_code":"{}","#,
                r#""accepted_decision_revision":{},"stream_state":"{}","effective_until_ms":{},"#,
                r#""runtime_effect":"{}","capability_revision":"test","recovery_generation":1,"decided_at_ms":{}}}"#
            ),
            command.operation_id,
            command.sanction_stream_id,
            stored.command_digest,
            state,
            result_code,
            command.decision_revision,
            stream_state,
            END_MS,
            runtime_effect,
            command.decided_at_ms,
        );
        let receipt = Receipt::decode(&canonical::decode(body.as_bytes(), 1024, 4)?)?;
        enforcement::ingest(&db.pool, &receipt, body.as_bytes()).await?;
        if state == "ACCEPTED_PENDING" {
            db.migrate_maintenance().await?;
        }
    }
    let missing = timed(Profile::Mute);
    db.record(&missing).await?;
    let published: OffsetDateTime = sqlx::query_scalar(
        "SELECT created_at FROM support_enforcement_commands WHERE operation_id = $1",
    )
    .bind(missing.operation_id)
    .fetch_one(&db.pool)
    .await?;
    let boundary = published + Duration::minutes(5);
    let disabled = Maintenance::new(db.pool.clone(), Settings::default());
    assert_eq!(disabled.alarm_overdue(boundary).await?, 0);
    let worker = Maintenance::new(db.pool.clone(), settings("[]"));
    assert_eq!(
        worker
            .alarm_overdue(boundary - Duration::microseconds(1))
            .await?,
        0
    );
    // A3 owns the command row while admitting a receipt. Leave that operation
    // for another scan instead of blocking ingress or alarming over its write.
    let mut ingress = db.pool.begin().await?;
    sqlx::query("SELECT 1 FROM support_enforcement_commands WHERE operation_id = $1 FOR UPDATE")
        .bind(missing.operation_id)
        .execute(&mut *ingress)
        .await?;
    assert_eq!(worker.alarm_overdue(boundary).await?, 0);
    ingress.rollback().await?;
    let mut listener = PgListener::connect_with(&db.pool).await?;
    listener.listen("oteryn_operator_alerts").await?;
    let (first, second) = tokio::join!(
        worker.alarm_overdue(boundary),
        worker.alarm_overdue(boundary)
    );
    assert_eq!(first? + second?, 1);
    assert_eq!(
        worker
            .alarm_overdue(boundary + Duration::seconds(1))
            .await?,
        0
    );
    let alarms: Vec<(Uuid, String, OffsetDateTime)> = sqlx::query_as(
        "SELECT id, target, created_at FROM audit_log
         WHERE actor IS NULL AND action = 'support.enforcement_result_overdue'",
    )
    .fetch_all(&db.pool)
    .await?;
    let [(id, target, created_at)] = alarms.as_slice() else {
        return Err("expected one durable overdue alarm".into());
    };
    assert_eq!(target, &missing.operation_id.to_string());
    assert_eq!(*created_at, boundary);
    let notification =
        tokio::time::timeout(std::time::Duration::from_secs(2), listener.recv()).await??;
    assert_eq!(notification.payload(), id.to_string());
    drop(listener);
    let (commands, results, candidates): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM support_enforcement_commands),
                (SELECT count(*) FROM support_enforcement_results),
                (SELECT count(*) FROM support_enforcement_result_candidates)",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!((commands, results, candidates), (3, 2, 0));
    db.cleanup().await
}

#[tokio::test]
async fn overdue_alarm_is_durable_across_worker_restarts() -> TestResult {
    use crate::enforcement_overdue::Scan;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    // Populate history before the upgrade. A journal pager would use its
    // entire first slot on these finished operations after each restart.
    sqlx::raw_sql(
        "INSERT INTO support_enforcement_commands
             (position,operation_id,sanction_stream_id,decision_revision,intent,profile,
              account_id,character_id,command,command_digest,created_at)
         SELECT position,uuidv7(),uuidv7(),1,'REVOKE','MUTE',uuidv7(),uuidv7(),
                '{}'::bytea,repeat('0',64),now()-interval '1 day'
         FROM generate_series(1,1024) position;
         UPDATE support_enforcement_counter SET position=1024;
         INSERT INTO support_enforcement_results
             (operation_id,receipt_revision,state,terminal,result,result_digest)
         SELECT operation_id,1,'REVOKED',true,
                jsonb_build_object('recovery_generation',1)::text::bytea,repeat('0',64)
         FROM support_enforcement_commands",
    )
    .execute(&db.pool)
    .await?;
    let settled = timed(Profile::Mute);
    let recorded = db.record(&settled).await?;
    // The settled command is in a newer generation than the bulk history, so
    // restoring it leaves the first 1024 operations settled.
    let (receipt, body) = applied_receipt(&settled, &recorded.command_digest, 2)?;
    enforcement::ingest(&db.pool, &receipt, body.as_bytes()).await?;
    let settled_due_at: OffsetDateTime = sqlx::query_scalar(
        "SELECT created_at + interval '5 minutes'
         FROM support_enforcement_commands WHERE operation_id = $1",
    )
    .bind(settled.operation_id)
    .fetch_one(&db.pool)
    .await?;

    let reopen = async |restored, generation| -> TestResult {
        let event = Uuid::now_v7();
        let mut tx = db.pool.begin().await?;
        sqlx::query(
            "INSERT INTO character_restore_notices
                (restore_event_id, notice_json, new_recovery_generation, reopened_count)
             VALUES ($1, '{}', $2, 1)",
        )
        .bind(event)
        .bind(format!("{generation:020}"))
        .execute(&mut *tx)
        .await?;
        assert_eq!(
            enforcement::reopen_in_tx(&mut tx, event, restored, generation).await?,
            1
        );
        tx.commit().await?;
        Ok(())
    };
    // The upgrade must backfill the reopen even though the original receipt
    // preceded deployment. Leave the older settled history out of the scan.
    reopen(2, 3).await?;
    db.migrate_maintenance().await?;
    let scan = Scan::new(db.pool.clone());
    assert_eq!(
        scan.overdue_at(Some(settled_due_at)).await?,
        [settled.operation_id]
    );

    reopen(3, 4).await?;
    assert!(matches!(
        enforcement::ingest(&db.pool, &receipt, body.as_bytes()).await,
        Err(enforcement::Error::Conflict)
    ));
    // The scan above used a future deadline. Ingest a timely replacement at
    // the database clock, then scan at the deadline again to prove retirement.
    let (receipt, body) = applied_receipt(&settled, &recorded.command_digest, 4)?;
    enforcement::ingest(&db.pool, &receipt, body.as_bytes()).await?;
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM support_enforcement_result_candidates
                        WHERE operation_id = $1)",
    )
    .bind(settled.operation_id)
    .fetch_one(&db.pool)
    .await?;
    assert!(!pending);
    assert!(scan.overdue_at(Some(settled_due_at)).await?.is_empty());

    sqlx::query(
        "ALTER TABLE support_enforcement_commands
                 ALTER COLUMN created_at SET DEFAULT clock_timestamp() - interval '5 minutes'",
    )
    .execute(&db.pool)
    .await?;
    let old = timed(Profile::Mute);
    db.record(&old).await?;
    sqlx::query(
        "ALTER TABLE support_enforcement_commands
                 ALTER COLUMN created_at SET DEFAULT clock_timestamp()",
    )
    .execute(&db.pool)
    .await?;
    let young = timed(Profile::Mute);
    db.record(&young).await?;

    let first_worker = Scan::new(db.pool.clone());
    let second_worker = Scan::new(db.pool.clone());
    let (first, second) = tokio::join!(first_worker.overdue(), second_worker.overdue());
    let mut emitted = first?;
    emitted.extend(second?);
    assert_eq!(emitted, [old.operation_id]);
    assert!(Scan::new(db.pool.clone()).overdue().await?.is_empty());

    let alarms: Vec<(Uuid, String, i32)> = sqlx::query_as(
        "SELECT request_id, target, (after->>'result_epoch')::int AS epoch
         FROM audit_log WHERE action = 'support.enforcement_result_overdue' ORDER BY epoch",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(
        alarms,
        [
            (old.operation_id, old.operation_id.to_string(), 0),
            (settled.operation_id, settled.operation_id.to_string(), 3)
        ]
    );
    let due_at: OffsetDateTime = sqlx::query_scalar(
        "SELECT created_at+interval '5 minutes' FROM support_enforcement_commands WHERE operation_id=$1",
    )
    .bind(young.operation_id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        second_worker.overdue_at(Some(due_at)).await?,
        [young.operation_id]
    );
    db.cleanup().await
}

#[tokio::test]
async fn overdue_alarm_uses_current_restore_epoch_and_retires_on_replacement_receipt() -> TestResult
{
    use crate::enforcement_overdue::Scan;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    db.migrate_maintenance().await?;
    sqlx::query(
        "ALTER TABLE support_enforcement_commands
         ALTER COLUMN created_at SET DEFAULT clock_timestamp() - interval '6 minutes'",
    )
    .execute(&db.pool)
    .await?;
    let command = timed(Profile::Mute);
    let recorded = db.record(&command).await?;
    let scan = Scan::new(db.pool.clone());

    assert_eq!(scan.overdue().await?, [command.operation_id]);
    let ingest = async |generation| -> TestResult {
        let (receipt, body) = applied_receipt(&command, &recorded.command_digest, generation)?;
        enforcement::ingest(&db.pool, &receipt, body.as_bytes()).await?;
        Ok(())
    };
    let reopen = async |restored, generation| -> TestResult {
        let event = Uuid::now_v7();
        let mut tx = db.pool.begin().await?;
        sqlx::query("INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation)
                     VALUES($1,'{}',$2)")
            .bind(event).bind(format!("{generation:020}")).execute(&mut *tx).await?;
        assert_eq!(
            enforcement::reopen_in_tx(&mut tx, event, restored, generation).await?,
            1
        );
        tx.commit().await?;
        Ok(())
    };

    ingest(3).await?;
    reopen(3, 4).await?;
    assert_eq!(
        Scan::new(db.pool.clone()).overdue().await?,
        [command.operation_id]
    );
    assert!(scan.overdue().await?.is_empty());
    ingest(4).await?;
    reopen(4, 5).await?;
    ingest(5).await?;
    assert!(scan.overdue().await?.is_empty());
    let epochs: Vec<String> = sqlx::query_scalar(
        "SELECT after->>'result_epoch' FROM audit_log WHERE request_id=$1 ORDER BY created_at",
    )
    .bind(command.operation_id)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(epochs, ["0", "4", "5"]);
    db.cleanup().await
}

fn applied_receipt(
    command: &Command,
    digest: &str,
    generation: i64,
) -> TestResult<(Receipt, String)> {
    let body = format!(
        concat!(
            r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","sanction_stream_id":"{}","#,
            r#""command_digest":"{}","receipt_revision":1,"state":"APPLIED","result_code":"OK","#,
            r#""accepted_decision_revision":{},"stream_state":"ACTIVE","effective_until_ms":{},"#,
            r#""runtime_effect":"ONLINE_APPLIED","capability_revision":"test","recovery_generation":{},"decided_at_ms":{}}}"#,
        ),
        command.operation_id,
        command.sanction_stream_id,
        digest,
        command.decision_revision,
        END_MS,
        generation,
        command.decided_at_ms,
    );
    let receipt = Receipt::decode(&canonical::decode(body.as_bytes(), 1024, 4)?)?;
    Ok((receipt, body))
}

#[tokio::test]
async fn overdue_alarm_survives_late_first_receipt_between_scans() -> TestResult {
    use crate::enforcement_overdue::Scan;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    db.migrate_maintenance().await?;
    sqlx::query(
        "ALTER TABLE support_enforcement_commands
         ALTER COLUMN created_at SET DEFAULT clock_timestamp() - interval '5 minutes'",
    )
    .execute(&db.pool)
    .await?;
    let late = timed(Profile::Mute);
    let recorded = db.record(&late).await?;
    sqlx::query(
        "ALTER TABLE support_enforcement_commands
         ALTER COLUMN created_at SET DEFAULT clock_timestamp()",
    )
    .execute(&db.pool)
    .await?;
    let timely = timed(Profile::Mute);
    let timely_recorded = db.record(&timely).await?;

    let scan = Scan::new(db.pool.clone());
    let before_deadline: OffsetDateTime = sqlx::query_scalar(
        "SELECT published_at + interval '5 minutes' - interval '1 microsecond'
         FROM support_enforcement_result_candidates WHERE operation_id=$1",
    )
    .bind(late.operation_id)
    .fetch_one(&db.pool)
    .await?;
    assert!(scan.overdue_at(Some(before_deadline)).await?.is_empty());
    let mut listener = PgListener::connect_with(&db.pool).await?;
    listener.listen("oteryn_operator_alerts").await?;

    let (invalid, body) = applied_receipt(&late, &"0".repeat(64), 1)?;
    assert!(matches!(
        enforcement::ingest(&db.pool, &invalid, body.as_bytes()).await,
        Err(enforcement::Error::Conflict)
    ));
    let (candidates, results, alarms): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM support_enforcement_result_candidates WHERE operation_id=$1),
                (SELECT count(*) FROM support_enforcement_current_results WHERE operation_id=$1),
                (SELECT count(*) FROM audit_log WHERE request_id=$1)",
    )
    .bind(late.operation_id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!((candidates, results, alarms), (1, 0, 0));

    let (receipt, body) = applied_receipt(&late, &recorded.command_digest, 1)?;
    enforcement::ingest(&db.pool, &receipt, body.as_bytes()).await?;
    enforcement::ingest(&db.pool, &receipt, body.as_bytes()).await?;
    let (receipt, body) = applied_receipt(&timely, &timely_recorded.command_digest, 1)?;
    enforcement::ingest(&db.pool, &receipt, body.as_bytes()).await?;
    assert!(scan.overdue().await?.is_empty());
    let alarms: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT id, request_id, after->>'result_epoch' FROM audit_log
         WHERE action='support.enforcement_result_overdue'",
    )
    .fetch_all(&db.pool)
    .await?;
    let [(id, operation, epoch)] = alarms.as_slice() else {
        return Err(format!("expected one alarm for the late receipt, got {alarms:?}").into());
    };
    assert_eq!(*operation, late.operation_id);
    assert_eq!(epoch, "0");
    let notification =
        tokio::time::timeout(std::time::Duration::from_secs(2), listener.recv()).await??;
    assert_eq!(notification.payload(), id.to_string());
    drop(listener);
    db.cleanup().await
}

const LEGACY_RESULT_TRIGGER: i64 = 20261204109001;
const ALARM_BACKFILL: i64 = 20261209101180;
const RESULTS_IDENTITY: &str = "enforcement-results.game.example.invalid";
const READER_IDENTITY: &str = "enforcement-reader.game.example.invalid";

fn results_router(pool: &PgPool, enabled: bool) -> TestResult<Router> {
    let identities = IdentityMap::new(vec![
        Binding {
            identity: Identity::san(RESULTS_IDENTITY)?,
            group: enforcement::RESULTS_GROUP.into(),
        },
        Binding {
            identity: Identity::san(READER_IDENTITY)?,
            group: enforcement::READER_GROUP.into(),
        },
    ])?;
    let settings = if enabled {
        settings(r#"["MUTE"]"#)
    } else {
        Settings::default()
    };
    Ok(enforcement::router(
        pool.clone(),
        settings,
        identities.into(),
    ))
}

async fn post_receipt(app: &Router, identity: &str, body: &str) -> TestResult<StatusCode> {
    let request = Request::post(enforcement::RESULTS_PATH)
        .header("content-type", "application/json")
        .extension(VerifiedClient::from_verified_tls13_http11(Identity::san(
            identity,
        )?))
        .body(Body::from(body.to_owned()))?;
    Ok(app.clone().oneshot(request).await?.status())
}

#[derive(Clone)]
struct AuditStaff(Uuid);

impl AuditStaff {
    async fn with_role(pool: &PgPool, role: &str) -> TestResult<Self> {
        let actor = Self(Uuid::now_v7());
        sqlx::query(
            "INSERT INTO account_roles(account_id, role_id) SELECT $1, id FROM roles WHERE key = $2",
        )
        .bind(actor.0)
        .bind(role)
        .execute(pool)
        .await?;
        Ok(actor)
    }
}

impl oteryn_admin::web::StaffSession for AuditStaff {
    async fn resolve(
        &self,
        _: &oteryn_web::session::BrowserSession,
    ) -> Option<oteryn_admin::web::StaffIdentity> {
        Some(oteryn_admin::web::StaffIdentity {
            account: self.0,
            mfa_satisfied: true,
        })
    }
}

impl oteryn_admin::rbac::AccountStateReader for AuditStaff {
    async fn authenticated_in(
        &self,
        _: &mut sqlx::PgConnection,
        actor: oteryn_admin::rbac::CheckContext,
    ) -> Result<bool, oteryn_admin::rbac::AccountStateUnavailable> {
        Ok(actor.account == self.0 && actor.mfa_verified)
    }

    async fn state(
        &self,
        _: Uuid,
    ) -> Result<oteryn_admin::rbac::AccountState, oteryn_admin::rbac::AccountStateUnavailable> {
        Ok(oteryn_admin::rbac::AccountState::Active)
    }
}

async fn check_audit_list(pool: &PgPool, operation_id: Uuid) -> TestResult {
    use oteryn_admin::console::access::{Flags, StoredMetadata, router};
    use oteryn_admin::web::PanelConfig;

    for (role, expected) in [
        ("security_admin", StatusCode::OK),
        ("support", StatusCode::FORBIDDEN),
    ] {
        let actor = AuditStaff::with_role(pool, role).await?;
        let flags = Flags { console: true };
        let app = router(
            pool.clone(),
            flags,
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            actor.clone(),
            actor.clone(),
            StoredMetadata::new(pool.clone(), flags, actor, Default::default()),
        );
        for (lang, heading) in [
            ("en", "Platform · audit log"),
            ("pl", "Platforma · dziennik audytu"),
        ] {
            let request = Request::get(format!(
                "/admin/console/audit?lang={lang}&request_id={operation_id}"
            ))
            .header("host", "staff.test")
            .body(Body::empty())?;
            let response = app.clone().oneshot(request).await?;
            assert_eq!(response.status(), expected);
            let html = axum::body::to_bytes(response.into_body(), 200_000).await?;
            let html = std::str::from_utf8(&html)?;
            assert_eq!(html.contains(heading), expected == StatusCode::OK);
            assert_eq!(
                html.contains("support.enforcement_result_overdue"),
                expected == StatusCode::OK
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn upgrade_recovers_only_first_late_original_receipts() -> TestResult {
    use crate::enforcement_overdue::Scan;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::isolated()
        .await?
        .ok_or("PostgreSQL is required")?;
    oteryn_db::MIGRATOR
        .run_to(LEGACY_RESULT_TRIGGER, &db.pool)
        .await?;
    let mut evidence = db.pool.begin().await?;
    sqlx::raw_sql(
        "INSERT INTO audit_evidence_seals(day, head, entry_count)
         VALUES ('2024-01-01', decode(repeat('00', 32), 'hex'), 0);
         ALTER TABLE support_enforcement_commands ALTER COLUMN created_at
             SET DEFAULT TIMESTAMPTZ '2024-01-01 00:00:00+00';
         ALTER TABLE support_enforcement_results ALTER COLUMN received_at
             SET DEFAULT TIMESTAMPTZ '2024-01-01 00:04:59.999999+00'",
    )
    .execute(&mut *evidence)
    .await?;
    evidence.commit().await?;

    let late = timed(Profile::Mute);
    let late_recorded = db.record(&late).await?;
    let timely = timed(Profile::Mute);
    let timely_recorded = db.record(&timely).await?;
    let (_, timely_body) = applied_receipt(&timely, &timely_recorded.command_digest, 1)?;
    let timely_terminal = timely_body.replace("\"receipt_revision\":1", "\"receipt_revision\":2");
    let app = results_router(&db.pool, true)?;
    assert_eq!(
        post_receipt(&app, RESULTS_IDENTITY, &timely_terminal).await?,
        StatusCode::OK
    );
    let published = at(1_704_067_200_000)?;
    let deadline = published + Duration::minutes(5);
    let worker = Scan::new(db.pool.clone());
    assert!(
        worker
            .overdue_at(Some(deadline - Duration::microseconds(1)))
            .await?
            .is_empty()
    );
    sqlx::query(
        "ALTER TABLE support_enforcement_results ALTER COLUMN received_at
         SET DEFAULT TIMESTAMPTZ '2024-01-01 00:05:00+00'",
    )
    .execute(&db.pool)
    .await?;
    // A lower pending revision may arrive after the terminal. Receipt revision
    // order differs from arrival order, and this epoch received a timely result.
    let timely_later = timely_body
        .replace("\"APPLIED\"", "\"ACCEPTED_PENDING\"")
        .replace("\"OK\"", "\"PENDING_RUNTIME\"")
        .replace("\"ACTIVE\"", "\"PENDING\"")
        .replace("\"ONLINE_APPLIED\"", "\"NONE\"");
    assert_eq!(
        post_receipt(&app, RESULTS_IDENTITY, &timely_later).await?,
        StatusCode::OK
    );
    let (_, body) = applied_receipt(&late, &late_recorded.command_digest, 1)?;
    assert_eq!(
        post_receipt(&results_router(&db.pool, false)?, RESULTS_IDENTITY, &body).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        post_receipt(&app, READER_IDENTITY, &body).await?,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post_receipt(&app, RESULTS_IDENTITY, "{}").await?,
        StatusCode::BAD_REQUEST
    );
    let (_, invalid_digest) = applied_receipt(&late, &"0".repeat(64), 1)?;
    assert_eq!(
        post_receipt(&app, RESULTS_IDENTITY, &invalid_digest).await?,
        StatusCode::CONFLICT
    );
    let results: i64 = sqlx::query_scalar("SELECT count(*) FROM support_enforcement_results")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(results, 2);
    assert_eq!(
        post_receipt(&app, RESULTS_IDENTITY, &body).await?,
        StatusCode::OK
    );
    assert!(worker.overdue_at(Some(deadline)).await?.is_empty());

    oteryn_db::MIGRATOR.run_to(20261206103040, &db.pool).await?;
    let mut listener = PgListener::connect_with(&db.pool).await?;
    listener.listen("oteryn_operator_alerts").await?;
    let mut tx = db.pool.begin().await?;
    apply_migration(&mut tx, ALARM_BACKFILL).await?;
    tx.rollback().await?;
    let alarms: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(alarms, 0);
    oteryn_db::migrate(&db.pool).await?;
    let mut replay = db.pool.begin().await?;
    apply_migration(&mut replay, ALARM_BACKFILL).await?;
    replay.commit().await?;
    assert_eq!(
        post_receipt(&results_router(&db.pool, true)?, RESULTS_IDENTITY, &body).await?,
        StatusCode::OK
    );
    let alarms: Vec<(
        Uuid,
        Uuid,
        String,
        String,
        OffsetDateTime,
        OffsetDateTime,
        bool,
    )> = sqlx::query_as(
        "SELECT a.id, a.request_id, a.target, a.after->>'result_epoch',
                    (a.after->>'published_at')::timestamptz, a.created_at,
                    a.evidence_day > (a.created_at AT TIME ZONE 'UTC')::date
                      AND e.day = a.evidence_day AND e.digest = audit_evidence_digest(a)
             FROM audit_log a JOIN audit_evidence_records e USING (id)
             WHERE a.action='support.enforcement_result_overdue' AND a.actor IS NULL",
    )
    .fetch_all(&db.pool)
    .await?;
    let [(id, operation, target, epoch, published_at, received_at, sealed_evidence_preserved)] =
        alarms.as_slice()
    else {
        return Err(format!("expected one recovered original alarm, got {alarms:?}").into());
    };
    assert_eq!(*operation, late.operation_id);
    assert_eq!(target, &late.operation_id.to_string());
    assert_eq!(epoch, "0");
    assert_eq!((*published_at, *received_at), (published, deadline));
    assert!(*sealed_evidence_preserved);
    let notification =
        tokio::time::timeout(std::time::Duration::from_secs(2), listener.recv()).await??;
    assert_eq!(notification.payload(), id.to_string());
    drop(listener);
    check_audit_list(&db.pool, late.operation_id).await?;
    db.cleanup().await
}

async fn check_audit_export(pool: &PgPool, operation: Uuid, day: &str) -> TestResult {
    use oteryn_admin::web::{PanelConfig, router};

    const PATH: &str = "/admin/audit-evidence";
    let actor = AuditStaff::with_role(pool, "security_admin").await?;
    let app = router(
        pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        actor.clone(),
        actor,
    );
    let page = app
        .clone()
        .oneshot(
            Request::get(PATH)
                .header("host", "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    let cookie = page
        .headers()
        .get("set-cookie")
        .ok_or("missing audit export session")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing audit export cookie")?
        .to_owned();
    let html = axum::body::to_bytes(page.into_body(), 200_000).await?;
    let csrf = std::str::from_utf8(&html)?
        .split_once("name=\"_csrf\" value=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("missing audit export CSRF token")?
        .0;
    let post = |day, token| {
        Request::post(PATH)
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("cookie", &cookie)
            .header("x-csrf-token", token)
            .body(Body::from(format!("day={day}")))
    };
    let refused = app.clone().oneshot(post(day, "")?).await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let malformed = app.clone().oneshot(post("bad", csrf)?).await?;
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    let response = app.oneshot(post(day, csrf)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 200_000).await?;
    let export: serde_json::Value = serde_json::from_slice(&bytes)?;
    let entries = export["entries"]
        .as_array()
        .ok_or("missing exported records")?;
    assert_eq!(entries.len(), 2);
    for entry in entries {
        let record = &entry["record"];
        assert_eq!(record["action"], "support.enforcement_result_overdue");
        assert_eq!(record["request_id"], operation.to_string());
        assert_eq!(record["actor_kind"], "system");
    }
    Ok(())
}

#[tokio::test]
async fn upgrade_recovers_historical_and_current_replacement_alarms() -> TestResult {
    use crate::enforcement_overdue::Scan;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::isolated()
        .await?
        .ok_or("PostgreSQL is required")?;
    oteryn_db::MIGRATOR
        .run_to(LEGACY_RESULT_TRIGGER, &db.pool)
        .await?;
    let day: String =
        sqlx::query_scalar("SELECT ((clock_timestamp() AT TIME ZONE 'UTC')::date - 1)::text")
            .fetch_one(&db.pool)
            .await?;
    sqlx::raw_sql(
        "ALTER TABLE support_enforcement_commands ALTER COLUMN created_at
             SET DEFAULT date_trunc('day', clock_timestamp(), 'UTC') - interval '20 hours';
         ALTER TABLE support_enforcement_replacement_results ALTER COLUMN received_at
             SET DEFAULT date_trunc('day', clock_timestamp(), 'UTC') - interval '19 hours'",
    )
    .execute(&db.pool)
    .await?;
    let command = timed(Profile::Mute);
    let stored = db.record(&command).await?;
    let worker = Scan::new(db.pool.clone());
    assert_eq!(worker.overdue().await?, [command.operation_id]);

    let app = results_router(&db.pool, true)?;
    let (_, original) = applied_receipt(&command, &stored.command_digest, 3)?;
    assert_eq!(
        post_receipt(&app, RESULTS_IDENTITY, &original).await?,
        StatusCode::OK
    );
    let reopen = async |restored, generation| -> TestResult {
        let event = Uuid::now_v7();
        let mut tx = db.pool.begin().await?;
        sqlx::query(
            "INSERT INTO character_restore_notices
                (restore_event_id, notice_json, new_recovery_generation) VALUES ($1, '{}', $2)",
        )
        .bind(event)
        .bind(format!("{generation:020}"))
        .execute(&mut *tx)
        .await?;
        assert_eq!(
            enforcement::reopen_in_tx(&mut tx, event, restored, generation).await?,
            1
        );
        tx.commit().await?;
        Ok(())
    };
    reopen(3, 4).await?;
    let (_, historical) = applied_receipt(&command, &stored.command_digest, 5)?;
    assert_eq!(
        post_receipt(&app, RESULTS_IDENTITY, &historical).await?,
        StatusCode::OK
    );
    reopen(5, 6).await?;
    let (_, current) = applied_receipt(&command, &stored.command_digest, 6)?;
    assert_eq!(
        post_receipt(&app, RESULTS_IDENTITY, &current).await?,
        StatusCode::OK
    );

    oteryn_db::migrate(&db.pool).await?;

    let restarted = results_router(&db.pool, true)?;
    assert_eq!(
        post_receipt(&restarted, RESULTS_IDENTITY, &historical).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(
        post_receipt(&restarted, RESULTS_IDENTITY, &current).await?,
        StatusCode::OK
    );
    assert!(Scan::new(db.pool.clone()).overdue().await?.is_empty());
    let alarms: Vec<i64> = sqlx::query_scalar(
        "SELECT (a.after->>'result_epoch')::bigint AS epoch
         FROM audit_log a
         WHERE a.request_id = $1 AND a.action = 'support.enforcement_result_overdue'
         ORDER BY epoch",
    )
    .bind(command.operation_id)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(alarms, [0, 4, 6]);
    check_audit_export(&db.pool, command.operation_id, &day).await?;
    db.cleanup().await
}
