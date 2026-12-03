use super::Maintenance;
use crate::sanctions::enforcement::{self, Command, Intent, Profile, Receipt, Settings};
use oteryn_db::outbox::Cleanup;
use oteryn_internal_api::canonical;
use sqlx::{
    PgPool,
    postgres::{PgListener, PgPoolOptions},
};
use time::{Duration, OffsetDateTime};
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
            sqlx::raw_sql(migration.sql.as_ref()).execute(&pool).await?;
        }
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }

    async fn migrate_maintenance(&self) -> TestResult {
        self.migrate_version(20261128130600).await
    }

    async fn migrate_version(&self, version: i64) -> TestResult {
        let migration = oteryn_db::MIGRATOR
            .iter()
            .find(|entry| entry.version == version)
            .ok_or("enforcement maintenance migration missing")?;
        let mut tx = self.pool.begin().await?;
        sqlx::raw_sql(migration.sql.as_ref())
            .execute(&mut *tx)
            .await?;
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
    db.migrate_version(20261202161600).await?;
    db.migrate_version(20261207200220).await?;
    db.migrate_version(20261207200221).await?;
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
    db.migrate_version(20261202161600).await?;
    db.migrate_version(20261207200220).await?;
    db.migrate_version(20261207200221).await?;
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
async fn overdue_alarm_uses_current_restore_epoch_and_retires_on_replacement_receipt() -> TestResult
{
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    db.migrate_maintenance().await?;
    db.migrate_version(20261202161600).await?;
    let missing = timed(Profile::Mute);
    let replaced = timed(Profile::Mute);
    let receipt = async |command: &Command, command_digest: &str, generation| {
        let body = format!(
            concat!(
                r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","sanction_stream_id":"{}","#,
                r#""command_digest":"{}","receipt_revision":1,"state":"APPLIED","result_code":"OK","#,
                r#""accepted_decision_revision":{},"stream_state":"ACTIVE","effective_until_ms":{},"#,
                r#""runtime_effect":"ONLINE_APPLIED","capability_revision":"test","recovery_generation":{},"decided_at_ms":{}}}"#
            ),
            command.operation_id,
            command.sanction_stream_id,
            command_digest,
            command.decision_revision,
            END_MS,
            generation,
            command.decided_at_ms,
        );
        let value = canonical::decode(body.as_bytes(), 1024, 4)
            .map_err(|_| enforcement::Error::Encoding)?;
        let receipt = Receipt::decode(&value)?;
        enforcement::ingest(&db.pool, &receipt, body.as_bytes()).await
    };
    let missing_stored = db.record(&missing).await?;
    let replaced_stored = db.record(&replaced).await?;
    receipt(&missing, &missing_stored.command_digest, 1).await?;
    receipt(&replaced, &replaced_stored.command_digest, 1).await?;

    let candidates: i64 =
        sqlx::query_scalar("SELECT count(*) FROM support_enforcement_result_candidates")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(candidates, 0);
    let worker = Maintenance::new(db.pool.clone(), settings("[]"));

    for (restored, generation) in [(1, 2), (2, 3)] {
        let event = Uuid::now_v7();
        let notice = format!(
            r#"{{"contract_version":1,"operation":"PublishGameRestoreNoticeV1","source_authority":"oteryn-game/restore","restore_event_id":"{event}","restored_generation":"{restored}","new_recovery_generation":"{generation}","restore_point":"1792757050","backup_label":"test"}}"#
        );
        let mut tx = db.pool.begin().await?;
        sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE")
            .fetch_one(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO character_restore_notices(restore_event_id, notice_json, new_recovery_generation) VALUES ($1, $2, $3)")
            .bind(event)
            .bind(notice)
            .bind(format!("{generation:020}"))
            .execute(&mut *tx)
            .await?;
        assert_eq!(
            enforcement::reopen_in_tx(&mut tx, event, restored, generation).await?,
            2
        );
        tx.commit().await?;

        if generation == 2 {
            // Apply the fix to a database that already has a restored epoch.
            for version in [20261207200220, 20261207200221] {
                db.migrate_version(version).await?;
            }
        }

        assert!(matches!(
            receipt(&missing, &missing_stored.command_digest, generation - 1).await,
            Err(enforcement::Error::Conflict)
        ));
        receipt(&replaced, &replaced_stored.command_digest, generation).await?;
        let boundary: OffsetDateTime = sqlx::query_scalar("SELECT received_at + interval '5 minutes' FROM character_restore_notices WHERE restore_event_id=$1")
            .bind(event).fetch_one(&db.pool).await?;
        assert_eq!(
            worker
                .alarm_overdue(boundary - Duration::microseconds(1))
                .await?,
            0
        );
        assert_eq!(worker.alarm_overdue(boundary).await?, 1);
        assert_eq!(worker.alarm_overdue(boundary).await?, 0);
    }

    let alarms: Vec<String> = sqlx::query_scalar(
        "SELECT target FROM audit_log WHERE action = 'support.enforcement_result_overdue'",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(alarms, vec![missing.operation_id.to_string(); 2]);
    db.cleanup().await
}
