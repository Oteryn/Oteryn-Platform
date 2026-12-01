use super::Maintenance;
use crate::sanctions::enforcement::{self, Command, Intent, Profile, Receipt, Settings};
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use oteryn_db::outbox::Cleanup;
use oteryn_internal_api::{
    canonical,
    guard::{Binding, Identity, IdentityMap, VerifiedClient},
};
use sqlx::{
    PgPool,
    postgres::{PgListener, PgPoolOptions},
};
use std::sync::Arc;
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
    async fn new() -> TestResult<Option<Self>> {
        Self::open(None).await
    }

    async fn open(through: Option<i64>) -> TestResult<Option<Self>> {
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
        if let Some(version) = through {
            oteryn_db::MIGRATOR.run_to(version, &pool).await?;
        } else {
            // The current receipt writer needs the restore fence and result epochs.
            // Keep maintenance separate so tests can exercise its legacy backfill.
            for version in [
                20261105160001,
                20261105160020,
                20261105170000,
                20261115100001,
                20261128130659,
                20261128130700,
                20261128130701,
                20261128134200,
                20261128134801,
            ] {
                sqlx::raw_sql(migration_sql(version)?)
                    .execute(&pool)
                    .await?;
            }
        }
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }

    async fn migrate_maintenance(&self) -> TestResult {
        let mut tx = self.pool.begin().await?;
        for version in [
            20261128130600,
            20261204107001,
            20261204109001,
            20261205091300,
        ] {
            sqlx::raw_sql(migration_sql(version)?)
                .execute(&mut *tx)
                .await?;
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

fn migration_sql(version: i64) -> TestResult<&'static str> {
    Ok(oteryn_db::MIGRATOR
        .iter()
        .find(|entry| entry.version == version)
        .ok_or("enforcement maintenance migration missing")?
        .sql
        .as_ref())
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
    sqlx::query(
        "ALTER TABLE support_enforcement_commands
                 ALTER COLUMN created_at SET DEFAULT clock_timestamp() - interval '5 minutes'",
    )
    .execute(&db.pool)
    .await?;
    let settled = timed(Profile::Mute);
    let recorded = db.record(&settled).await?;
    let (receipt, body) = applied_receipt(&settled, &recorded.command_digest, 1)?;
    enforcement::ingest(&db.pool, &receipt, body.as_bytes()).await?;
    let pool = &db.pool;
    let reopened = |generation: i64| {
        let event = Uuid::now_v7();
        let stamp = format!("{generation:020}");
        let operation = settled.operation_id;
        async move {
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO character_restore_notices
                    (restore_event_id, notice_json, new_recovery_generation, reopened_count)
                 VALUES ($1, '{}', $2, 1)",
            )
            .bind(event)
            .bind(stamp)
            .execute(&mut *tx)
            .await?;
            sqlx::query("INSERT INTO support_enforcement_restore_events VALUES ($1,$2,$3)")
                .bind(event)
                .bind(generation - 1)
                .bind(generation)
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO support_enforcement_reopens VALUES ($1,$2)")
                .bind(operation)
                .bind(generation)
                .execute(&mut *tx)
                .await?;
            tx.commit().await
        }
    };
    // A pre-existing reopen must be backfilled even though its original receipt
    // preceded deployment. Leave all other settled history out of the scan.
    reopened(2).await?;
    let mut upgrade = db.pool.begin().await?;
    for version in [
        20261128130600,
        20261204107000,
        20261204107001,
        20261204109001,
    ] {
        sqlx::raw_sql(migration_sql(version)?)
            .execute(&mut *upgrade)
            .await?;
    }
    upgrade.commit().await?;
    let scan = Scan::new(db.pool.clone());
    assert_eq!(scan.overdue().await?, [settled.operation_id]);

    reopened(3).await?;
    sqlx::query(
        r#"INSERT INTO support_enforcement_replacement_results
          (operation_id, receipt_revision, state, terminal, result, result_digest, result_epoch)
          VALUES ($1, 1, 'APPLIED', true, convert_to('{"recovery_generation":3}', 'UTF8'),
                  repeat('a', 64), 3)"#,
    )
    .bind(settled.operation_id)
    .execute(&db.pool)
    .await?;
    assert!(scan.overdue().await?.is_empty());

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

    sqlx::raw_sql(migration_sql(20261205091300)?)
        .execute(&db.pool)
        .await?;
    let first_worker = Scan::new(db.pool.clone());
    let second_worker = Scan::new(db.pool.clone());
    let (first, second) = tokio::join!(first_worker.overdue(), second_worker.overdue());
    let mut emitted = first?;
    emitted.extend(second?);
    assert_eq!(emitted, [old.operation_id]);
    assert!(Scan::new(db.pool.clone()).overdue().await?.is_empty());

    let alarms: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT request_id, target FROM audit_log WHERE action='support.enforcement_result_overdue' ORDER BY (after->>'result_epoch')::int",
    ).fetch_all(&db.pool).await?;
    assert_eq!(
        alarms,
        [
            (old.operation_id, old.operation_id.to_string()),
            (settled.operation_id, settled.operation_id.to_string())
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

const RESULT_PEER: &str = "maintenance-results.game.example.invalid";

async fn post_result(app: &Router, body: &str, peer: &str) -> TestResult<StatusCode> {
    let mut request = Request::post(enforcement::RESULTS_PATH)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))?;
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(Identity::san(
            peer,
        )?));
    Ok(app.clone().oneshot(request).await?.status())
}

#[tokio::test]
async fn overdue_alarm_upgrade_recovers_original_and_superseded_replacement_receipts() -> TestResult
{
    use crate::enforcement_overdue::Scan;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open(Some(20261204109001))
        .await?
        .ok_or("PostgreSQL is required")?;
    let identities = Arc::new(IdentityMap::new(vec![Binding {
        identity: Identity::san(RESULT_PEER)?,
        group: enforcement::RESULTS_GROUP.into(),
    }])?);
    let app = enforcement::router(db.pool.clone(), settings(r#"["MUTE"]"#), identities.clone());
    let disabled = enforcement::router(db.pool.clone(), Settings::default(), identities);
    let timely = timed(Profile::Mute);
    let timely_stored = db.record(&timely).await?;
    let (_, timely_body) = applied_receipt(&timely, &timely_stored.command_digest, 1)?;
    let first = timely_body.replace(
        r#""receipt_revision":1,"state":"APPLIED","result_code":"OK""#,
        r#""receipt_revision":2,"state":"ACCEPTED_PENDING","result_code":"PENDING_RUNTIME""#,
    );
    assert_eq!(
        post_result(&app, &first, RESULT_PEER).await?,
        StatusCode::OK
    );

    sqlx::query(
        "ALTER TABLE support_enforcement_commands
         ALTER COLUMN created_at SET DEFAULT clock_timestamp() - interval '1 day 5 minutes'",
    )
    .execute(&db.pool)
    .await?;
    let late = timed(Profile::Mute);
    let late_stored = db.record(&late).await?;
    sqlx::query(
        "ALTER TABLE support_enforcement_results
         ALTER COLUMN received_at SET DEFAULT clock_timestamp() - interval '1 day'",
    )
    .execute(&db.pool)
    .await?;
    let (_, original) = applied_receipt(&late, &late_stored.command_digest, 3)?;
    assert_eq!(
        post_result(&disabled, &original, RESULT_PEER).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        post_result(&app, &original, "other.game.example.invalid").await?,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post_result(&app, "{}", RESULT_PEER).await?,
        StatusCode::BAD_REQUEST
    );
    let wrong_digest = original.replace(&late_stored.command_digest, &"0".repeat(64));
    assert_eq!(
        post_result(&app, &wrong_digest, RESULT_PEER).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(
        post_result(&app, &original, RESULT_PEER).await?,
        StatusCode::OK
    );
    assert_eq!(
        post_result(&app, &original, RESULT_PEER).await?,
        StatusCode::OK
    );

    // Arrivals can be out of revision order. A lower, nonterminal late
    // receipt must not make the already timely epoch overdue.
    sqlx::query(
        "ALTER TABLE support_enforcement_results
         ALTER COLUMN received_at SET DEFAULT clock_timestamp() + interval '6 minutes'",
    )
    .execute(&db.pool)
    .await?;
    let later = timely_body.replace(
        r#""state":"APPLIED","result_code":"OK""#,
        r#""state":"ACCEPTED_PENDING","result_code":"PENDING_RUNTIME""#,
    );
    assert_eq!(
        post_result(&app, &later, RESULT_PEER).await?,
        StatusCode::OK
    );

    let reopen = async |restored, generation| -> TestResult {
        let event = Uuid::now_v7();
        let mut tx = db.pool.begin().await?;
        sqlx::query("INSERT INTO character_restore_notices(restore_event_id, notice_json, new_recovery_generation) VALUES ($1,'{}',$2)")
            .bind(event).bind(format!("{generation:020}")).execute(&mut *tx).await?;
        assert_eq!(
            enforcement::reopen_in_tx(&mut tx, event, restored, generation).await?,
            1
        );
        tx.commit().await?;
        Ok(())
    };
    let scan = Scan::new(db.pool.clone());
    assert!(scan.overdue().await?.is_empty());
    reopen(3, 4).await?;
    assert_eq!(
        post_result(&app, &original, RESULT_PEER).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(scan.overdue().await?, [late.operation_id]);
    let (_, replacement) = applied_receipt(&late, &late_stored.command_digest, 4)?;
    assert_eq!(
        post_result(&app, &replacement, RESULT_PEER).await?,
        StatusCode::OK
    );
    reopen(4, 5).await?;
    let (_, replacement) = applied_receipt(&late, &late_stored.command_digest, 5)?;
    assert_eq!(
        post_result(&app, &replacement, RESULT_PEER).await?,
        StatusCode::OK
    );
    assert!(scan.overdue().await?.is_empty());
    reopen(5, 6).await?;

    let alarms = async || -> TestResult<Vec<(Uuid, String)>> {
        Ok(sqlx::query_as(
            "SELECT request_id, after->>'result_epoch' FROM audit_log
             WHERE action='support.enforcement_result_overdue' ORDER BY request_id, (after->>'result_epoch')::bigint",
        ).fetch_all(&db.pool).await?)
    };
    oteryn_db::MIGRATOR.run_to(20261206103040, &db.pool).await?;
    assert_eq!(alarms().await?, [(late.operation_id, "4".into())]);

    let backfill = migration_sql(20261215000710)?;
    let mut tx = db.pool.begin().await?;
    sqlx::raw_sql(backfill).execute(&mut *tx).await?;
    tx.rollback().await?;
    assert_eq!(alarms().await?, [(late.operation_id, "4".into())]);

    let mut listener = PgListener::connect_with(&db.pool).await?;
    listener.listen("oteryn_operator_alerts").await?;
    oteryn_db::migrate(&db.pool).await?;
    let mut tx = db.pool.begin().await?;
    sqlx::raw_sql(backfill).execute(&mut *tx).await?;
    tx.commit().await?;
    let expected: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM audit_log WHERE action='support.enforcement_result_overdue'
         AND request_id=$1 AND after->>'result_epoch' IN ('0','5') ORDER BY id",
    )
    .bind(late.operation_id)
    .fetch_all(&db.pool)
    .await?;
    let mut notifications = Vec::new();
    assert_eq!(
        alarms().await?,
        ["0", "4", "5"].map(|epoch| (late.operation_id, epoch.into()))
    );
    for _ in 0..2 {
        let notice =
            tokio::time::timeout(std::time::Duration::from_secs(2), listener.recv()).await??;
        notifications.push(notice.payload().to_owned());
    }
    notifications.sort();
    assert_eq!(notifications, expected);
    drop(listener);
    let recorded_now: bool = sqlx::query_scalar(
        "SELECT a.created_at > r.received_at + interval '12 hours'
            AND (a.after->>'received_at')::timestamptz = r.received_at
            AND e.day = (a.created_at AT TIME ZONE 'UTC')::date
            AND e.digest = audit_evidence_digest(a)
         FROM audit_log a JOIN support_enforcement_results r ON r.operation_id=a.request_id
         JOIN audit_evidence_records e ON e.id=a.id
         WHERE a.action='support.enforcement_result_overdue' AND a.request_id=$1
           AND a.after->>'result_epoch'='0'",
    )
    .bind(late.operation_id)
    .fetch_one(&db.pool)
    .await?;
    assert!(recorded_now);
    assert_recovered_alarms_in_staff_audit(&db.pool, late.operation_id).await?;

    let restarted = Scan::new(db.pool.clone());
    assert_eq!(restarted.overdue().await?, [late.operation_id]);
    assert!(restarted.overdue().await?.is_empty());
    assert_eq!(
        alarms().await?,
        ["0", "4", "5", "6"].map(|epoch| (late.operation_id, epoch.into()))
    );
    db.cleanup().await
}

async fn assert_recovered_alarms_in_staff_audit(pool: &PgPool, operation: Uuid) -> TestResult {
    use oteryn_admin::{
        console::access::{Flags, StoredMetadata, router},
        web::{PanelConfig, PortalIdentity},
    };
    use sha2::{Digest, Sha256};

    let identity = PortalIdentity::configured_from(pool.clone(), &|name| {
        (name == "OTERYN_MFA_KEY").then(|| "aa".repeat(32))
    });
    let flags = Flags { console: true };
    let app = router(
        pool.clone(),
        flags,
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        identity.clone(),
        identity.clone(),
        StoredMetadata::new(pool.clone(), flags, identity, Default::default()),
    );
    for (role, token, expected) in [
        ("platform_admin", "a".repeat(64), StatusCode::OK),
        ("support", "b".repeat(64), StatusCode::FORBIDDEN),
    ] {
        let actor = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
                     VALUES($1,$2,'test-hash','active','en',now())",
        )
        .bind(actor)
        .bind(format!("{actor}@example.invalid"))
        .execute(pool)
        .await?;
        let granted = sqlx::query(
            "INSERT INTO account_roles(account_id,role_id)
                     SELECT $1,id FROM roles WHERE key=$2 AND built_in",
        )
        .bind(actor)
        .bind(role)
        .execute(pool)
        .await?;
        assert_eq!(granted.rows_affected(), 1);
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at)
                     VALUES($1,$2,'staff audit',$3,now()+interval '1 hour',now()+interval '2 hours')")
            .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(actor).bind("c".repeat(64)).execute(pool).await?;
        let cookie = format!("__Host-oteryn_session={token}");
        crate::test_staff::browser(pool, actor, &cookie).await?;
        for lang in ["en", "pl"] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(format!(
                        "/admin/console/audit?lang={lang}&request_id={operation}"
                    ))
                    .header(header::HOST, "staff.test")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), expected);
            let body = axum::body::to_bytes(response.into_body(), 200_000).await?;
            let html = std::str::from_utf8(&body)?;
            assert_eq!(
                html.matches("support.enforcement_result_overdue").count(),
                if expected == StatusCode::OK { 3 } else { 0 }
            );
        }
    }
    Ok(())
}
