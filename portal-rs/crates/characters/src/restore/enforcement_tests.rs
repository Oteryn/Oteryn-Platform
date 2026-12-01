use super::{Error, PgPool, Restore, Settings};
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

const NOTICE: &str = include_str!("fixtures/notice.json");
const COMMAND: &[u8] = include_bytes!(
    "../../../../../docs/contracts/fixtures/game-enforcement-wire-v1/command-apply.json"
);
const RESULT: &[u8] = include_bytes!(
    "../../../../../docs/contracts/fixtures/game-enforcement-wire-v1/result-applied.json"
);

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn database(options: PgConnectOptions) -> TestResult<(PgPool, PgPool, String)> {
    let admin = PgPoolOptions::new().connect_with(options.clone()).await?;
    let schema = format!("restore_enforcement_{}", uuid::Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options.options([("search_path", &schema)]))
        .await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../../migrations/20261105160001_t22_character_commands.sql"),
        include_str!("../../../../migrations/20261105160020_t23_restore_reconciliation.sql"),
        include_str!("../../../../migrations/20261115100001_support_enforcement_commands.sql"),
    ))
    .execute(&pool)
    .await?;
    Ok((pool, admin, schema))
}

async fn cleanup(pool: PgPool, admin: PgPool, schema: String) -> TestResult {
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    Ok(())
}

fn settings() -> Settings {
    Settings {
        enabled: true,
        source_authority: "oteryn-game-eu1".into(),
        exchange_available: true,
        ..Settings::default()
    }
}

async fn seed_result(pool: &PgPool, generation: u64) -> TestResult {
    sqlx::query(
        "INSERT INTO support_enforcement_commands(
            position,operation_id,sanction_stream_id,decision_revision,intent,profile,
            account_id,character_id,command,command_digest)
         SELECT 1,operation_id,sanction_stream_id,decision_revision,intent,profile,
            account_id,character_id,$2,$3
         FROM jsonb_to_record($1) AS c(operation_id uuid,sanction_stream_id uuid,
             decision_revision bigint,intent text,profile text,account_id uuid,character_id uuid)",
    )
    .bind(serde_json::from_slice::<serde_json::Value>(COMMAND)?)
    .bind(COMMAND)
    .bind(format!("{:x}", Sha256::digest(COMMAND)))
    .execute(pool)
    .await?;
    let result = std::str::from_utf8(RESULT)?.replace(
        "\"recovery_generation\":1",
        &format!("\"recovery_generation\":{generation}"),
    );
    let result = result.as_bytes();
    sqlx::query(
        "INSERT INTO support_enforcement_results(
             operation_id,receipt_revision,state,terminal,result,result_digest)
         SELECT operation_id,receipt_revision,state,true,$2,$3
         FROM jsonb_to_record($1) AS r(operation_id uuid,receipt_revision int,state text)",
    )
    .bind(serde_json::from_slice::<serde_json::Value>(result)?)
    .bind(result)
    .bind(format!("{:x}", Sha256::digest(result)))
    .execute(pool)
    .await?;
    Ok(())
}

#[tokio::test]
async fn enforcement_evidence_without_adapter_cannot_acknowledge_new_notice() -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED DB test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let (pool, admin, schema) = database(url.parse()?).await?;
    let restore = Restore::new(pool.clone(), settings());
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261128134200_gap_contract_7_enforcement_result_generations.sql"
    ))
    .execute(&pool)
    .await?;
    let acknowledged = restore.notice(NOTICE.as_bytes()).await?;
    seed_result(&pool, 4).await?;
    let next = NOTICE
        .replace(
            "\"restored_generation\":\"3\"",
            "\"restored_generation\":\"4\"",
        )
        .replace(
            "\"new_recovery_generation\":\"4\"",
            "\"new_recovery_generation\":\"5\"",
        )
        .replace(
            "018f2a10-0000-7000-8000-000000000001",
            &uuid::Uuid::now_v7().to_string(),
        );
    let refused = restore.notice(next.as_bytes()).await;
    let replay = restore.notice(NOTICE.as_bytes()).await?;
    let recorded: i64 = sqlx::query_scalar("SELECT count(*) FROM character_restore_notices")
        .fetch_one(&pool)
        .await?;
    cleanup(pool, admin, schema).await?;

    assert!(matches!(refused, Err(Error::Unavailable)), "{refused:?}");
    assert_eq!(recorded, 1);
    assert_eq!(replay, acknowledged);
    Ok(())
}

#[tokio::test]
async fn disabled_enforcement_does_not_block_replay_of_character_restore() -> TestResult {
    use super::tests::{app, response};
    use axum::http::StatusCode;

    let (pool, admin, schema) =
        database(std::env::var("PORTAL_TEST_DATABASE_URL")?.parse()?).await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261128134200_gap_contract_7_enforcement_result_generations.sql"
    ))
    .execute(&pool)
    .await?;
    seed_character(&pool).await?;
    let event = super::wire::decode(NOTICE.as_bytes())?.id;
    let expected = (StatusCode::OK, super::wire::status(event, 1, 1));
    assert_eq!(
        response(app(pool.clone()), super::PATH, NOTICE, Some(1)).await,
        expected
    );

    // The result arrived after the notice, while enforcement was enabled.
    // Replaying the character notice after disabling it cannot reopen that result.
    seed_result(&pool, 4).await?;
    let restarted = app(pool.clone());
    assert_eq!(
        response(restarted.clone(), super::PATH, NOTICE, Some(3))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        response(restarted.clone(), super::PATH, "{}", Some(1))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let (replay, concurrent_replay) = tokio::join!(
        response(restarted.clone(), super::PATH, NOTICE, Some(1)),
        response(restarted.clone(), super::PATH, NOTICE, Some(1)),
    );
    assert_eq!(replay, expected);
    assert_eq!(concurrent_replay, expected);
    let replacement = CHARACTER_RECEIPT
        .replace("oteryn:character-authority:primary", "oteryn-game-eu1")
        .replace(
            "\"recovery_generation\":\"3\"",
            "\"recovery_generation\":\"4\"",
        );
    assert_eq!(
        response(
            restarted.clone(),
            "/internal/v1/game-auth/character-commands/receipt",
            &replacement,
            Some(2),
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        response(restarted, super::PATH, NOTICE, Some(1)).await,
        (StatusCode::OK, super::wire::status(event, 1, 0))
    );
    let durable: (i64, bool, i64) = sqlx::query_as(
        "SELECT reopened_count, acknowledged_at IS NOT NULL,
                (SELECT count(*) FROM support_enforcement_reopens)
         FROM character_restore_notices WHERE restore_event_id=$1",
    )
    .bind(event)
    .fetch_one(&pool)
    .await?;
    assert_eq!(durable, (1, true, 0));
    assert!(
        Restore::new(pool.clone(), settings())
            .queue()
            .await?
            .is_empty()
    );
    cleanup(pool, admin, schema).await
}

#[derive(Debug)]
struct EnforcementLedger {
    fail_outstanding: bool,
}

impl super::EnforcementReconciliation for EnforcementLedger {
    fn reopen<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: uuid::Uuid,
        restored: u64,
        generation: u64,
    ) -> super::ReconciliationCountFuture<'a> {
        Box::pin(async move {
            let result: serde_json::Value =
                serde_json::from_slice(RESULT).map_err(|_| Error::Unavailable)?;
            assert_eq!(Some(restored), result["recovery_generation"].as_u64());
            let generation = i64::try_from(generation).map_err(|_| Error::Unavailable)?;
            // Ordinary INSERTs make an unexpected second reopen fail the retry.
            sqlx::query(
                "INSERT INTO support_enforcement_restore_events
                    (restore_event_id,restored_generation,new_generation) VALUES ($1,$2,$3)",
            )
            .bind(event)
            .bind(i64::try_from(restored).map_err(|_| Error::Unavailable)?)
            .bind(generation)
            .execute(&mut **tx)
            .await?;
            Ok(sqlx::query(
                "INSERT INTO support_enforcement_reopens(operation_id,new_generation)
                 SELECT operation_id,$1 FROM support_enforcement_commands",
            )
            .bind(generation)
            .execute(&mut **tx)
            .await?
            .rows_affected())
        })
    }

    fn outstanding<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: uuid::Uuid,
    ) -> super::ReconciliationCountFuture<'a> {
        Box::pin(async move {
            if self.fail_outstanding {
                return Err(Error::Unavailable);
            }
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM support_enforcement_outstanding_restore_operations
                 WHERE restore_event_id=$1",
            )
            .bind(event)
            .fetch_one(&mut **tx)
            .await?;
            u64::try_from(count).map_err(|_| Error::Unavailable)
        })
    }
}

const CHARACTER_RECEIPT: &str = include_str!("../commands/fixtures/create-receipt.json");

async fn publish_character_receipt(pool: &PgPool, receipt: &str) -> TestResult {
    let mut tx = pool.begin().await?;
    super::storage::lock(&mut tx, false).await?;
    let affected = sqlx::query(
        "UPDATE character_commands SET receipt_json=$1,state='TERMINAL'
         WHERE id=($1::text::jsonb->>'operation_id')::uuid",
    )
    .bind(receipt)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    assert_eq!(affected, 1);
    tx.commit().await?;
    Ok(())
}

async fn seed_character(pool: &PgPool) -> TestResult {
    let intent = super::tests::CURRENT_CREATE;
    sqlx::query(
        "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
         SELECT operation_id,issuer_decision_id,'enforcement-mixed',command,account_id,$1,$1
         FROM jsonb_to_record($1::text::jsonb) AS c(operation_id uuid,issuer_decision_id uuid,command text,account_id uuid)",
    )
    .bind(intent)
    .execute(pool)
    .await?;
    publish_character_receipt(pool, CHARACTER_RECEIPT).await
}

#[tokio::test]
async fn notice_replays_wait_for_replacement_enforcement_evidence() -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED DB test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let (pool, admin, schema) = database(url.parse()?).await?;
    seed_result(&pool, 1).await?;
    seed_character(&pool).await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../../migrations/20261128134200_gap_contract_7_enforcement_result_generations.sql"),
        include_str!("../../../../migrations/20261204111001_restore_enforcement_acknowledgements.sql")
    ))
    .execute(&pool)
    .await?;
    let notice = NOTICE.replace(
        "\"restored_generation\":\"3\"",
        "\"restored_generation\":\"1\"",
    );
    let restore = Restore::new(pool.clone(), settings());

    let unavailable = restore
        .clone()
        .with_enforcement_reconciliation(Some(std::sync::Arc::new(EnforcementLedger {
            fail_outstanding: true,
        })));
    assert!(matches!(
        unavailable.notice(notice.as_bytes()).await,
        Err(Error::Unavailable)
    ));
    let persisted: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM character_restore_notices)")
            .fetch_one(&pool)
            .await?;
    assert!(!persisted);

    let coordinated = restore
        .clone()
        .with_enforcement_reconciliation(Some(std::sync::Arc::new(EnforcementLedger {
            fail_outstanding: false,
        })));
    let (first, retry) = tokio::join!(
        coordinated.notice(notice.as_bytes()),
        coordinated.notice(notice.as_bytes()),
    );
    let reconciling = include_str!("fixtures/reconciling.json");
    let both_pending = reconciling.replace("\"outstanding\":1", "\"outstanding\":2");
    assert_eq!(first?, both_pending);
    assert_eq!(retry?, both_pending);
    assert!(matches!(
        restore.notice(notice.as_bytes()).await,
        Err(Error::Unavailable)
    ));

    let character_replacement = CHARACTER_RECEIPT.replace(
        "\"recovery_generation\":\"3\"",
        "\"recovery_generation\":\"4\"",
    );
    publish_character_receipt(&pool, &character_replacement).await?;
    assert_eq!(coordinated.notice(notice.as_bytes()).await?, reconciling);

    let mut replacement = pool.begin().await?;
    super::storage::lock(&mut replacement, false).await?;
    let result = std::str::from_utf8(RESULT)?
        .replace("\"recovery_generation\":1", "\"recovery_generation\":4");
    sqlx::query(
        "INSERT INTO support_enforcement_replacement_results
             (operation_id,receipt_revision,state,terminal,result,result_digest,result_epoch)
         SELECT operation_id,1,'APPLIED',true,$1,$2,4 FROM support_enforcement_reopens
         WHERE new_generation=4",
    )
    .bind(result.as_bytes())
    .bind(format!("{:x}", Sha256::digest(result.as_bytes())))
    .execute(&mut *replacement)
    .await?;
    replacement.commit().await?;

    let acknowledged = include_str!("fixtures/acknowledged.json");
    assert_eq!(coordinated.notice(notice.as_bytes()).await?, acknowledged);
    let first_ack: String =
        sqlx::query_scalar("SELECT acknowledged_at::text FROM character_restore_notices")
            .fetch_one(&pool)
            .await?;
    assert_eq!(coordinated.notice(notice.as_bytes()).await?, acknowledged);
    assert_eq!(restore.notice(notice.as_bytes()).await?, acknowledged);
    let last_ack: String =
        sqlx::query_scalar("SELECT acknowledged_at::text FROM character_restore_notices")
            .fetch_one(&pool)
            .await?;
    assert_eq!(first_ack, last_ack);

    cleanup(pool, admin, schema).await
}

#[tokio::test]
async fn round2_historical_ack_requires_terminal_enforcement_replacement() -> TestResult {
    let options: PgConnectOptions = std::env::var("PORTAL_TEST_DATABASE_URL")?.parse()?;
    let (pool, admin, schema) = database(options).await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../../migrations/20261117200005_r7_chr.sql"),
        include_str!("../../../../migrations/20261128134200_gap_contract_7_enforcement_result_generations.sql"),
    ))
    .execute(&pool)
    .await?;
    seed_result(&pool, 3).await?;
    seed_character(&pool).await?;
    let event = super::wire::decode(NOTICE.as_bytes())?.id;
    sqlx::query(
        "INSERT INTO character_restore_notices
        (restore_event_id,notice_json,new_recovery_generation,reopened_count)
        VALUES($1,$2,'00000000000000000004',2)",
    )
    .bind(event)
    .bind(NOTICE)
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO support_enforcement_restore_events VALUES($1,3,4)")
        .bind(event)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO support_enforcement_reopens
        SELECT operation_id,4 FROM support_enforcement_commands",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO character_restore_reopens(restore_event_id,operation_id,superseded_receipt_id)
         SELECT $1,operation_id,id FROM character_restore_receipts",
    )
    .bind(event)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE character_commands SET state='PENDING',receipt_json=NULL")
        .execute(&pool)
        .await?;
    let character_replacement = CHARACTER_RECEIPT.replace(
        "\"recovery_generation\":\"3\"",
        "\"recovery_generation\":\"4\"",
    );
    publish_character_receipt(&pool, &character_replacement).await?;
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT acknowledged_at IS NOT NULL FROM character_restore_notices WHERE restore_event_id=$1",
    ).bind(event).fetch_one(&pool).await?);
    let restore = Restore::new(pool.clone(), settings());
    assert!(matches!(
        restore.notice(NOTICE.as_bytes()).await,
        Err(Error::Unavailable)
    ));
    let replacement = std::str::from_utf8(RESULT)?
        .replace("\"recovery_generation\":1", "\"recovery_generation\":4");
    sqlx::query(
        "INSERT INTO support_enforcement_replacement_results
        (operation_id,receipt_revision,state,terminal,result,result_digest,result_epoch)
        SELECT operation_id,receipt_revision,state,true,$1,$2,4 FROM support_enforcement_results",
    )
    .bind(replacement.as_bytes())
    .bind(format!("{:x}", Sha256::digest(replacement.as_bytes())))
    .execute(&pool)
    .await?;
    assert!(
        restore
            .notice(NOTICE.as_bytes())
            .await?
            .contains("ACKNOWLEDGED")
    );
    cleanup(pool, admin, schema).await
}

#[tokio::test]
async fn restore_replay_refuses_premature_acknowledgement_until_enforcement_is_resolved()
-> TestResult {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (pool, admin, schema) = database(url.parse()?).await?;
    sqlx::raw_sql(concat!(include_str!(
        "../../../../migrations/20261128134200_gap_contract_7_enforcement_result_generations.sql"
    ),))
    .execute(&pool)
    .await?;
    seed_result(&pool, 3).await?;
    let event = super::wire::decode(NOTICE.as_bytes())?.id;
    sqlx::query(
        "INSERT INTO character_restore_notices
              (restore_event_id,notice_json,new_recovery_generation,reopened_count,acknowledged_at)
         VALUES($1,$2,'00000000000000000004',1,now())",
    )
    .bind(event)
    .bind(NOTICE)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO support_enforcement_restore_events
              (restore_event_id,restored_generation,new_generation) VALUES($1,3,4)",
    )
    .bind(event)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO support_enforcement_reopens(operation_id,new_generation)
         SELECT operation_id,4 FROM support_enforcement_commands",
    )
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261204109002_restore_enforcement_acknowledgement.sql"
    ))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let acknowledged = async |event| -> TestResult<bool> {
        Ok(sqlx::query_scalar("SELECT acknowledged_at IS NOT NULL FROM character_restore_notices WHERE restore_event_id=$1")
            .bind(event).fetch_one(&pool).await?)
    };
    assert!(!acknowledged(event).await?);

    // Exercise the replay guard as well as the repair. Even an acknowledged
    // row cannot substitute for the missing receipt.
    sqlx::query(
        "UPDATE character_restore_notices SET acknowledged_at=now() WHERE restore_event_id=$1",
    )
    .bind(event)
    .execute(&pool)
    .await?;
    let restore = Restore::new(pool.clone(), settings());
    assert!(matches!(
        restore.notice(NOTICE.as_bytes()).await,
        Err(Error::Unavailable)
    ));
    let changed = NOTICE.replace("nas-2026-11-05.base", "other-backup");
    assert!(matches!(
        restore.notice(changed.as_bytes()).await,
        Err(Error::Conflict)
    ));
    let later = |restored: u64, new: u64| {
        NOTICE
            .replace(
                "\"restored_generation\":\"3\"",
                &format!("\"restored_generation\":\"{restored}\""),
            )
            .replace(
                "\"new_recovery_generation\":\"4\"",
                &format!("\"new_recovery_generation\":\"{new}\""),
            )
            .replace(&event.to_string(), &uuid::Uuid::now_v7().to_string())
    };
    let above_all = later(5, 6);
    // A higher cut still needs the exchange while it would carry open work.
    assert!(matches!(
        restore.notice(above_all.as_bytes()).await,
        Err(Error::Unavailable)
    ));

    sqlx::query(
        "UPDATE character_restore_notices SET acknowledged_at=NULL WHERE restore_event_id=$1",
    )
    .bind(event)
    .execute(&pool)
    .await?;
    let body = std::str::from_utf8(RESULT)?
        .replace("\"recovery_generation\":1", "\"recovery_generation\":4");
    sqlx::query(
        "INSERT INTO support_enforcement_replacement_results
             (operation_id,receipt_revision,state,terminal,result,result_digest,result_epoch)
         SELECT operation_id,1,'APPLIED',true,$1,$2,4 FROM support_enforcement_commands",
    )
    .bind(body.as_bytes())
    .bind(format!("{:x}", Sha256::digest(body.as_bytes())))
    .execute(&pool)
    .await?;
    assert_eq!(
        restore.notice(NOTICE.as_bytes()).await?,
        super::wire::status(event, 1, 0)
    );
    assert!(acknowledged(event).await?);
    // The replacement, even though it is in a different table, is current
    // evidence and is affected by an inclusive cut at its generation.
    assert!(matches!(
        restore.notice(later(4, 5).as_bytes()).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM character_restore_notices")
            .fetch_one(&pool)
            .await?,
        1
    );
    let later_event = super::wire::decode(above_all.as_bytes())?.id;
    assert_eq!(
        restore.notice(above_all.as_bytes()).await?,
        super::wire::status(later_event, 0, 0)
    );
    assert!(acknowledged(later_event).await?);
    cleanup(pool, admin, schema).await
}

#[tokio::test]
async fn legacy_enforcement_acknowledgement_requires_terminal_evidence() -> TestResult {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (pool, admin, schema) = database(url.parse()?).await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../../migrations/20261117200005_r7_chr.sql"),
        include_str!("../../../../migrations/20261128130700_gap_ctl_18_enforcement_recovery.sql"),
        include_str!("../../../../migrations/20261128130701_integration_reconcile_enforcement_generations.sql"),
        include_str!("../../../../migrations/20261128134200_gap_contract_7_enforcement_result_generations.sql"),
        include_str!("../../../../migrations/20261128134801_integration_enforcement_result_history.sql"),
    ))
    .execute(&pool)
    .await?;
    seed_result(&pool, 3).await?;
    let intent = include_str!(
        "../../../../../docs/contracts/fixtures/character-create-v2/create-intent-knight.json"
    );
    sqlx::query(
        "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
         SELECT operation_id,issuer_decision_id,'legacy-enforcement',command,account_id,$1,$1
         FROM jsonb_to_record($1::text::jsonb) AS c(operation_id uuid,issuer_decision_id uuid,command text,account_id uuid)",
    )
    .bind(intent)
    .execute(&pool)
    .await?;
    publish_character_receipt(&pool, CHARACTER_RECEIPT).await?;
    let restore = Restore::new(pool.clone(), settings());
    let event = super::wire::decode(NOTICE.as_bytes())?.id;
    let unrelated = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO character_restore_notices
            (restore_event_id,notice_json,new_recovery_generation,reopened_count,acknowledged_at)
         VALUES ($1,$2,'00000000000000000004',2,NULL),($3,'{}','00000000000000000002',0,now())",
    )
    .bind(event)
    .bind(NOTICE)
    .bind(unrelated)
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO support_enforcement_restore_events VALUES ($1,3,4)")
        .bind(event)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO support_enforcement_reopens SELECT operation_id,4 FROM support_enforcement_commands")
        .execute(&pool)
        .await?;

    sqlx::query(
        "INSERT INTO character_restore_reopens(restore_event_id,operation_id,superseded_receipt_id)
         SELECT $1,operation_id,id FROM character_restore_receipts",
    )
    .bind(event)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE character_commands SET receipt_json=NULL,state='PENDING'")
        .execute(&pool)
        .await?;
    let character_replacement = CHARACTER_RECEIPT.replace(
        "\"recovery_generation\":\"3\"",
        "\"recovery_generation\":\"4\"",
    );
    publish_character_receipt(&pool, &character_replacement).await?;

    let acknowledged = async |event| {
        sqlx::query_scalar::<_, bool>(
            "SELECT acknowledged_at IS NOT NULL FROM character_restore_notices WHERE restore_event_id=$1",
        )
        .bind(event)
        .fetch_one(&pool)
        .await
    };
    assert!(
        acknowledged(event).await?,
        "the historical trigger must reproduce the premature acknowledgement"
    );
    sqlx::raw_sql(concat!(
        include_str!(
            "../../../../migrations/20261204111000_support_enforcement_unsigned_generations.sql"
        ),
        include_str!(
            "../../../../migrations/20261204111001_restore_enforcement_acknowledgements.sql"
        ),
    ))
    .execute(&pool)
    .await?;
    assert!(!acknowledged(event).await?);
    assert!(acknowledged(unrelated).await?);
    // Simulate a persisted acknowledgement from an older binary after the repair.
    sqlx::query(
        "UPDATE character_restore_notices SET acknowledged_at=now() WHERE restore_event_id=$1",
    )
    .bind(event)
    .execute(&pool)
    .await?;
    assert!(matches!(
        restore.notice(NOTICE.as_bytes()).await,
        Err(Error::Unavailable)
    ));

    let result = std::str::from_utf8(RESULT)?
        .replace("\"recovery_generation\":1", "\"recovery_generation\":4");
    sqlx::query(
        "INSERT INTO support_enforcement_replacement_results
             (operation_id,receipt_revision,state,terminal,result,result_digest,result_epoch)
         SELECT operation_id,1,'APPLIED',true,$1,$2,4 FROM support_enforcement_commands",
    )
    .bind(result.as_bytes())
    .bind(format!("{:x}", Sha256::digest(result.as_bytes())))
    .execute(&pool)
    .await?;
    let replay: serde_json::Value =
        serde_json::from_str(&restore.notice(NOTICE.as_bytes()).await?)?;
    assert_eq!(replay["status"], "ACKNOWLEDGED");
    cleanup(pool, admin, schema).await
}
