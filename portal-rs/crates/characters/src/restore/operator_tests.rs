use super::operator::{Decision, Error, Operator, Recorded};
use crate::{commands, services};
use sqlx::{AssertSqlSafe, PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn records_authorized_dispositions_once_and_leaves_unproven_holds() -> TestResult {
    database(exercise).await
}

#[tokio::test]
async fn postgres_restore_free_rename_waits_for_retry_claim() -> TestResult {
    database(free_rename).await
}

#[tokio::test]
async fn postgres_restore_refused_rename_resolves_after_its_retry_committed() -> TestResult {
    database(async |pool: &PgPool, actor, _| free_rename_case(pool, actor, false).await).await
}

async fn database(case: impl AsyncFnOnce(&PgPool, Uuid, Uuid) -> TestResult) -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED DB test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("restore_operator_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    let result = async {
        let (actor, denied) = operators(&pool).await?;
        case(&pool, actor, denied).await
    }
    .await;
    pool.close().await;
    crate::test_support::drop_migrated_schema(&root, &schema).await?;
    result
}

async fn operators(pool: &PgPool) -> Result<(Uuid, Uuid), Box<dyn std::error::Error>> {
    oteryn_db::migrate(pool).await?;
    let actor = account(pool, "operator@example.test").await?;
    let denied = account(pool, "support@example.test").await?;
    sqlx::query("INSERT INTO roles (key) VALUES ('restore_operator')")
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO role_permissions (role_id, permission)
         SELECT id, permission FROM roles CROSS JOIN unnest(ARRAY['admin.access','game.player.manage']) permission
         WHERE key='restore_operator'",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_roles (account_id, role_id)
         SELECT $1,id FROM roles WHERE key='restore_operator'
         UNION ALL SELECT $2,id FROM roles WHERE key='support'",
    )
    .bind(actor)
    .bind(denied)
    .execute(pool)
    .await?;

    Ok((actor, denied))
}

fn restore_service(pool: &PgPool) -> super::Restore {
    super::Restore::new(
        pool.clone(),
        super::Settings {
            source_authority: "oteryn-game-eu1".into(),
            enabled: true,
            exchange_available: true,
            ..Default::default()
        },
    )
}

async fn exercise(pool: &PgPool, actor: Uuid, denied: Uuid) -> TestResult {
    let exchange_event = Uuid::now_v7();
    let exchange = alarm(
        pool,
        "character_authority.restore_notice_exchange_unavailable",
        Some(exchange_event),
        None,
    )
    .await?;
    let conflict = alarm(
        pool,
        "character_authority.operation_conflict",
        None,
        Some(Uuid::now_v7()),
    )
    .await?;
    let settings = services::Settings {
        exchange_enabled: true,
        command_authority: "oteryn-game-eu1".into(),
        ..Default::default()
    };
    let services = services::Services::new(pool.clone(), settings);
    let free = service_order(pool, actor, services::Action::Schedule).await?;
    let paid = service_order(
        pool,
        actor,
        services::Action::Rename {
            requested_name: "Aldric Vale".into(),
        },
    )
    .await?;
    for command in [&free, &paid] {
        receive(&services, command, 3, "CHAR_CMD_OPERATION_CONFLICT").await?;
    }
    let (free_conflict, paid_conflict) = (
        conflict_id(pool, free.operation_id).await?,
        conflict_id(pool, paid.operation_id).await?,
    );
    let reversal = alarm(
        pool,
        "character_authority.restore_outcome_reversed",
        Some(exchange_event),
        Some(Uuid::now_v7()),
    )
    .await?;

    let off = Operator::new(pool.clone(), false);
    let operator = Operator::new(pool.clone(), true);
    assert!(matches!(
        off.inspect(actor, 0, 1).await,
        Err(Error::Disabled)
    ));
    assert!(matches!(
        operator.inspect(denied, 0, 1).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        operator.inspect(actor, 0, 101).await,
        Err(Error::BadInput)
    ));
    let page = operator.inspect(actor, 0, 1).await?;
    let [review] = page.as_slice() else {
        return Err("expected exactly one queue row".into());
    };
    assert_eq!(review.id, exchange);
    assert!(!review.releasable);
    assert!(matches!(
        operator
            .record(actor, exchange, &review.version, Decision::Resolve)
            .await,
        Err(Error::MissingEvidence)
    ));
    assert!(matches!(
        operator
            .record(denied, exchange, &review.version, Decision::Retain)
            .await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        off.record(actor, exchange, &review.version, Decision::Retain)
            .await,
        Err(Error::Disabled)
    ));

    let raw = include_str!("fixtures/notice.json").replace(
        "018f2a10-0000-7000-8000-000000000001",
        &exchange_event.to_string(),
    );
    let restore = restore_service(pool);
    restore.notice(raw.as_bytes()).await?;
    for command in [&free, &paid] {
        receive(&services, command, 4, "CHAR_CMD_INTENT_EXPIRED").await?;
    }
    restore.notice(raw.as_bytes()).await?;
    assert!(matches!(
        operator
            .record(actor, exchange, &review.version, Decision::Resolve)
            .await,
        Err(Error::StaleReview)
    ));
    assert!(held(pool, exchange).await?);

    let page = operator.inspect(actor, 0, 1).await?;
    let [review] = page.as_slice() else {
        return Err("expected one queue row after notice acknowledgement".into());
    };
    assert!(review.releasable);
    let (first, second) = tokio::join!(
        operator.record(actor, exchange, &review.version, Decision::Resolve),
        operator.record(actor, exchange, &review.version, Decision::Resolve),
    );
    assert!(matches!(
        (first?, second?),
        (Recorded::Applied, Recorded::Replay) | (Recorded::Replay, Recorded::Applied)
    ));
    assert!(!held(pool, exchange).await?);

    let page = operator.inspect(actor, exchange, 4).await?;
    assert_eq!(
        page.iter().map(|item| item.id).collect::<Vec<_>>(),
        [conflict, free_conflict, paid_conflict, reversal]
    );
    for review in page {
        if review.id == free_conflict {
            assert!(review.releasable);
            let receipt_id: i64 = sqlx::query_scalar(
                "SELECT id FROM character_restore_receipts WHERE operation_id=$1 AND superseded_at IS NULL",
            )
            .bind(free.operation_id)
            .fetch_one(pool)
            .await?;
            assert_eq!(review.evidence_receipt_id, Some(receipt_id));
            assert_eq!(
                operator
                    .record(actor, review.id, &review.version, Decision::Resolve)
                    .await?,
                Recorded::Applied
            );
            assert!(!held(pool, review.id).await?);
            let audit_receipt: i64 = sqlx::query_scalar(
                "SELECT (before->>'evidence_receipt_id')::bigint FROM audit_log WHERE target=$1",
            )
            .bind(format!("character_restore_queue:{}", review.id))
            .fetch_one(pool)
            .await?;
            assert_eq!(audit_receipt, receipt_id);
            continue;
        }
        assert!(matches!(
            operator
                .record(actor, review.id, &review.version, Decision::Resolve)
                .await,
            Err(Error::MissingEvidence)
        ));
        assert_eq!(
            operator
                .record(actor, review.id, &review.version, Decision::Retain)
                .await?,
            Recorded::Applied
        );
        assert_eq!(
            operator
                .record(actor, review.id, &review.version, Decision::Retain)
                .await?,
            Recorded::Replay
        );
        assert!(held(pool, review.id).await?);
    }
    let retained = operator.inspect(actor, exchange, 1).await?;
    assert!(
        retained
            .first()
            .is_some_and(|review| review.id == conflict && review.retained)
    );
    let audit_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='character.restore_queue.disposition' AND actor=$1",
    )
    .bind(actor)
    .fetch_one(pool)
    .await?;
    assert_eq!(audit_count, 5);
    let store_exchange = alarm(
        pool,
        "character_authority.restore_notice_store_exchange_unavailable",
        Some(exchange_event),
        None,
    )
    .await?;
    let page = operator.inspect(actor, store_exchange - 1, 1).await?;
    let [review] = page.as_slice() else {
        return Err("expected one Store exchange queue row".into());
    };
    assert_eq!(review.id, store_exchange);
    assert!(review.releasable);
    assert_eq!(
        operator
            .record(actor, review.id, &review.version, Decision::Resolve)
            .await?,
        Recorded::Applied
    );
    assert!(!held(pool, store_exchange).await?);
    let financial: String = sqlx::query_scalar(
        "SELECT financial_state FROM character_service_orders WHERE operation_id=$1",
    )
    .bind(paid.operation_id)
    .fetch_one(pool)
    .await?;
    assert_eq!(financial, "RESERVED");
    Ok(())
}

async fn account(pool: &PgPool, email: &str) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO accounts (id,email,password_hash,status,locale)
         VALUES (uuidv7(),$1,'test-only','active','en') RETURNING id",
    )
    .bind(email)
    .fetch_one(pool)
    .await
}

async fn alarm(
    pool: &PgPool,
    reason: &str,
    event: Option<Uuid>,
    operation: Option<Uuid>,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO character_restore_queue (reason,restore_event_id,operation_id)
         VALUES ($1,$2,$3) RETURNING id",
    )
    .bind(reason)
    .bind(event)
    .bind(operation)
    .fetch_one(pool)
    .await
}

async fn held(pool: &PgPool, id: i64) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT resolved_at IS NULL FROM character_restore_queue WHERE id=$1")
        .bind(id)
        .fetch_one(pool)
        .await
}

async fn conflict_id(pool: &PgPool, operation: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM character_restore_queue
         WHERE restore_event_id IS NULL AND operation_id=$1
           AND reason='character_authority.operation_conflict'",
    )
    .bind(operation)
    .fetch_one(pool)
    .await
}

async fn service_order(
    pool: &PgPool,
    actor: Uuid,
    action: services::Action,
) -> Result<commands::CommandStatus, Box<dyn std::error::Error>> {
    order(pool, actor, action, Uuid::now_v7(), None).await
}

async fn order(
    pool: &PgPool,
    actor: Uuid,
    action: services::Action,
    character_id: Uuid,
    stream: Option<Uuid>,
) -> Result<commands::CommandStatus, Box<dyn std::error::Error>> {
    let paid = stream.is_none() && matches!(action, services::Action::Rename { .. });
    let request = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    let command = commands::services::enqueue_in(
        &mut tx,
        request,
        &request.to_string(),
        &services::Intent {
            account_id: actor,
            character_id,
            expected_character_revision: 1,
            action,
        },
    )
    .await?;
    sqlx::query(
        "INSERT INTO character_service_orders
         (operation_id,account_id,character_id,request_id,action_json,settlement_id,
          intent_digest, financial_state, reservation_id, product_id, product_version, amount)
         VALUES ($1,$2,$3,$4,'{}',uuidv7(),sha256(convert_to($5,'UTF8')),
                 CASE WHEN $6 THEN 'RESERVED' ELSE 'FREE' END,
                 CASE WHEN $6 THEN uuidv7() END, CASE WHEN $6 THEN 'character.rename' END,
                 CASE WHEN $6 THEN 1 END, CASE WHEN $6 THEN 70 END)",
    )
    .bind(command.operation_id)
    .bind(actor)
    .bind(character_id)
    .bind(request)
    .bind(&command.intent_json)
    .bind(paid)
    .execute(&mut *tx)
    .await?;
    if let Some(stream) = stream {
        sqlx::query(
            "UPDATE character_service_orders SET namelock_stream_id=$2,
                     namelock_revision=1, namelock_claim='pending' WHERE operation_id=$1",
        )
        .bind(command.operation_id)
        .bind(stream)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(command)
}

async fn receive(
    service: &services::Services,
    command: &commands::CommandStatus,
    generation: u64,
    code: &str,
) -> TestResult {
    let receipt = format!(
        r#"{{"contract_version":2,"operation":"PublishCharacterCommandReceiptV2","source_authority":"oteryn-game-eu1","command":"{}","operation_id":"{}","outcome":"REJECTED","result_code":"{code}","recovery_generation":"{generation}","decided_at":"1790000002"}}"#,
        command.command, command.operation_id
    );
    service.receive(receipt.as_bytes()).await?;
    Ok(())
}

async fn free_rename(pool: &PgPool, actor: Uuid, _: Uuid) -> TestResult {
    free_rename_case(pool, actor, true).await
}

async fn free_rename_case(pool: &PgPool, actor: Uuid, restored_commit: bool) -> TestResult {
    let character = Uuid::now_v7();
    let stream = Uuid::now_v7();
    sqlx::query("INSERT INTO character_namelocks(character_id,stream_id,decision_revision,state,reason_code)
                 VALUES ($1,$2,1,'active','OFFENSIVE_NAME')")
        .bind(character).bind(stream).execute(pool).await?;
    let issue = || {
        order(
            pool,
            actor,
            services::Action::Rename {
                requested_name: "Aldric Vale".into(),
            },
            character,
            Some(stream),
        )
    };
    // Receipt exchange remains available with new name-lock submissions off.
    let service = services::Services::new(
        pool.clone(),
        services::Settings {
            exchange_enabled: true,
            command_authority: "oteryn-game-eu1".into(),
            ..Default::default()
        },
    );
    let committed = |operation: Uuid, generation: u64| {
        format!(
            r#"{{"contract_version":2,"operation":"PublishCharacterCommandReceiptV2","source_authority":"oteryn-game-eu1","command":"RenameCharacter","operation_id":"{operation}","outcome":"COMMITTED","result_code":"CHAR_CMD_OK","character_id":"{character}","account_id":"{actor}","character_revision":"2","projection_epoch":"1","projection_revision":"2","previous_name":"Aldric","name":"Aldric Vale","recovery_generation":"{generation}","decided_at":"1790000002"}}"#
        )
    };
    let first = issue().await?;
    receive(&service, &first, 3, "CHAR_CMD_INTENT_EXPIRED").await?;
    let retry = issue().await?;
    service
        .receive(committed(retry.operation_id, 3).as_bytes())
        .await?;
    let restore = restore_service(pool);
    restore
        .notice(include_bytes!("fixtures/notice.json"))
        .await?;
    receive(&service, &first, 4, "CHAR_CMD_OPERATION_CONFLICT").await?;
    service
        .receive(committed(retry.operation_id, 4).as_bytes())
        .await?;
    let later = include_str!("fixtures/notice.json")
        .replace(
            "018f2a10-0000-7000-8000-000000000001",
            &Uuid::now_v7().to_string(),
        )
        .replace(
            r#""new_recovery_generation":"4""#,
            r#""new_recovery_generation":"5""#,
        );
    restore.notice(later.as_bytes()).await?;
    let operator = Operator::new(pool.clone(), true);
    let id = conflict_id(pool, first.operation_id).await?;
    if !restored_commit {
        // A refused original never needs the lock that the retry used.
        receive(&service, &first, 5, "CHAR_CMD_INTENT_EXPIRED").await?;
        let review = operator.inspect(actor, id - 1, 1).await?.remove(0);
        assert!(review.releasable);
        assert_eq!(
            operator
                .record(actor, id, &review.version, Decision::Resolve)
                .await?,
            Recorded::Applied
        );
        let claims: Vec<(Uuid, Option<String>)> = sqlx::query_as(
            "SELECT operation_id,namelock_claim FROM character_service_orders
             WHERE namelock_stream_id=$1 ORDER BY namelock_claim",
        )
        .bind(stream)
        .fetch_all(pool)
        .await?;
        assert_eq!(
            claims,
            [
                (retry.operation_id, Some("consumed".into())),
                (first.operation_id, Some("released".into())),
            ]
        );
        return Ok(());
    }
    service
        .receive(committed(first.operation_id, 5).as_bytes())
        .await?;

    let review = operator.inspect(actor, id - 1, 1).await?.remove(0);
    assert_eq!(review.id, id);
    assert!(!review.releasable);
    assert_eq!(review.evidence_receipt_id, None);
    assert!(matches!(
        operator
            .record(actor, id, &review.version, Decision::Resolve)
            .await,
        Err(Error::MissingEvidence)
    ));
    let retain = || operator.record(actor, id, &review.version, Decision::Retain);
    let (one, two) = tokio::join!(retain(), retain());
    assert!(matches!(
        (one?, two?),
        (Recorded::Applied, Recorded::Replay) | (Recorded::Replay, Recorded::Applied)
    ));
    receive(&service, &retry, 5, "CHAR_CMD_INTENT_EXPIRED").await?;
    let updated = operator.inspect(actor, id - 1, 1).await?.remove(0);
    assert!(updated.releasable && !updated.retained);
    assert_ne!(review.version, updated.version);
    let pending = issue().await?;
    assert!(
        !operator
            .inspect(actor, id - 1, 1)
            .await?
            .remove(0)
            .releasable
    );
    assert!(matches!(
        operator
            .record(actor, id, &updated.version, Decision::Resolve)
            .await,
        Err(Error::StaleReview)
    ));
    receive(&service, &pending, 5, "CHAR_CMD_INTENT_EXPIRED").await?;
    let updated = operator.inspect(actor, id - 1, 1).await?.remove(0);
    assert_eq!(
        operator
            .record(actor, id, &updated.version, Decision::Resolve)
            .await?,
        Recorded::Applied
    );
    let owner: Uuid = sqlx::query_scalar(
        "SELECT operation_id FROM character_service_orders
        WHERE namelock_stream_id=$1 AND namelock_claim='consumed'",
    )
    .bind(stream)
    .fetch_one(pool)
    .await?;
    assert_eq!(owner, first.operation_id);
    Ok(())
}
