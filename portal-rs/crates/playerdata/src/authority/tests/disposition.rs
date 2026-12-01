//! Exercise journal admission and readers against a concurrent restore disposition.
use super::*;
use oteryn_characters::restore::operator::{Decision, Operator, Recorded};

async fn with_restore_disposition<T: Send + 'static>(
    db: &Db,
    subject: &str,
    decision: Decision,
    request: impl Future<Output = T> + Send + 'static,
) -> T {
    use std::time::Duration;

    db.exec(
        "INSERT INTO roles (key) VALUES ('journal_restore_operator') ON CONFLICT DO NOTHING",
        &[],
    )
    .await;
    db.exec(
        "INSERT INTO role_permissions (role_id, permission)
         SELECT id, permission FROM roles CROSS JOIN unnest(ARRAY['admin.access','game.player.manage']) permission
         WHERE key='journal_restore_operator' ON CONFLICT DO NOTHING",
        &[],
    )
    .await;
    db.exec(
        "INSERT INTO account_roles (account_id, role_id)
         SELECT $1::uuid, id FROM roles WHERE key='journal_restore_operator' ON CONFLICT DO NOTHING",
        &[BUYER],
    )
    .await;
    let event = Uuid::now_v7().to_string();
    if decision == Decision::Resolve {
        db.exec(
            "INSERT INTO character_restore_notices (restore_event_id,notice_json,new_recovery_generation,acknowledged_at)
             VALUES ($1::uuid,'{}','00000000000000000003',now())",
            &[&event],
        )
        .await;
    }
    let queue_id: i64 = sqlx::query_scalar(
        "INSERT INTO character_restore_queue (reason,restore_event_id)
         VALUES ('character_authority.restore_notice_exchange_unavailable',$1::uuid)
         RETURNING id",
    )
    .bind(id(&event))
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let operator = Operator::new(db.pool.clone(), true);
    let actor = id(BUYER);
    let review = operator
        .inspect(actor, queue_id - 1, 1)
        .await
        .unwrap()
        .remove(0);

    // Pause the operator after it obtains exclusive restore, before it asks for issuance.
    let mut pause = db.pool.begin().await.unwrap();
    let blocker: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(actor)
            .fetch_one(&mut *pause)
            .await
            .unwrap();
    let operator = tokio::spawn(async move {
        operator
            .record(actor, queue_id, &review.version, decision)
            .await
    });
    let restore_holder = restore_test_waiter(&db.admin, blocker).await;
    let request = tokio::spawn(request);
    restore_test_waiter(&db.admin, restore_holder).await;

    // The waiting request must have neither the subject row nor issuance.
    let mut probe = db.pool.begin().await.unwrap();
    let account_free = sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE NOWAIT")
        .bind(id(subject))
        .fetch_one(&mut *probe)
        .await;
    probe.rollback().await.unwrap();
    let issuance_free: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(22005160000)")
        .fetch_one(&mut *pause)
        .await
        .unwrap();
    pause.rollback().await.unwrap();

    let (operator, response) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(operator, request)
    })
    .await
    .expect("disposition and journal request did not finish");
    assert!(
        issuance_free,
        "journal request held issuance while waiting for restore: disposition={:?}",
        operator.as_ref()
    );
    account_free.expect("journal request held the account row while waiting for restore");
    assert_eq!(operator.unwrap().unwrap(), Recorded::Applied);
    assert_eq!(
        db.count(&format!(
            "SELECT count(*) FROM character_restore_dispositions WHERE queue_id={queue_id}"
        ))
        .await,
        1
    );
    response.unwrap()
}

async fn journal_http_during_restore(
    db: &Db,
    subject: &str,
    san: &'static str,
    path: &'static str,
    body: &str,
    decision: Decision,
) -> String {
    let now = if san == ITEMS_SAN {
        ITEMS_NOW
    } else {
        PROGRESS_NOW
    };
    let router = |enabled| app(db, Arc::new(FixedClock(now)), enabled);
    let app = router(true);
    let wrong_san = if san == ITEMS_SAN {
        PROGRESS_SAN
    } else {
        ITEMS_SAN
    };
    assert_eq!(
        post(&router(false), san, path, body).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        post(&app, wrong_san, path, body).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(post(&app, san, path, "{}").await.0, StatusCode::BAD_REQUEST);
    let sent = body.to_owned();
    let accepted = with_restore_disposition(db, subject, decision, async move {
        post(&app, san, path, &sent).await
    })
    .await;
    assert_eq!(accepted.0, StatusCode::OK);
    // Recreate the router and pool to replay without process-local state.
    let pool = PgPool::connect_with(
        db.pool
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", &db.schema)]),
    )
    .await
    .unwrap();
    let restarted = router_with(
        pool.clone(),
        Arc::new(DbAuthority),
        Arc::new(FixedClock(now)),
        Vec::new(),
        &settings(true),
        identities(),
    );
    assert_eq!(post(&restarted, san, path, body).await, accepted);
    pool.close().await;
    accepted.1
}

const BANK_ACCOUNT: &str = "019a0000-0000-7000-8000-000000000001";

#[tokio::test]
async fn postgres_restore_disposition_g10_record() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    db.account(BANK_ACCOUNT, "1", "1").await;
    let accepted = journal_http_during_restore(
        &db,
        BANK_ACCOUNT,
        ITEMS_SAN,
        http::RECORDS_PATH,
        &items("record-bank-entry.valid.json"),
        Decision::Retain,
    )
    .await;
    assert_eq!(accepted, r#"{"contract_version":1,"result":"accepted"}"#);
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 1);
    assert_eq!(
        db.count("SELECT count(*) FROM pd_streams WHERE family='BANK' AND stored_through=1")
            .await,
        1
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_restore_disposition_g10_cursor() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    db.account(BANK_ACCOUNT, "1", "1").await;
    let app = app(&db, Arc::new(FixedClock(ITEMS_NOW)), true);
    let body = items("cursor-request.valid.json");
    assert_eq!(
        post(&app, ITEMS_SAN, http::CURSOR_PATH, &body).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(
            &app,
            ITEMS_SAN,
            http::RECORDS_PATH,
            &items("record-bank-entry.valid.json")
        )
        .await
        .0,
        StatusCode::OK
    );
    let cursor = journal_http_during_restore(
        &db,
        BANK_ACCOUNT,
        ITEMS_SAN,
        http::CURSOR_PATH,
        &body,
        Decision::Retain,
    )
    .await;
    assert_eq!(
        cursor,
        r#"{"contract_version":1,"after_source_revision":"1","last_record_id":"019a0000-0000-7000-8000-000000000007"}"#
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 1);
    assert_eq!(db.count("SELECT count(*) FROM pd_streams").await, 1);
    db.close().await;
}

#[tokio::test]
async fn postgres_restore_disposition_g11_record() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    let accepted = journal_http_during_restore(
        &db,
        SELLER,
        PROGRESS_SAN,
        http::PROGRESS_RECORD_PATH,
        &progress("record-stamina.valid.json"),
        Decision::Retain,
    )
    .await;
    assert_eq!(accepted, progress("response-accepted.valid.json"));
    assert_eq!(db.count("SELECT count(*) FROM pd_records").await, 1);
    assert_eq!(db.count("SELECT count(*) FROM pd_streams WHERE family='stamina' AND stored_through=1 AND published_through=0").await, 1);
    db.close().await;
}

#[tokio::test]
async fn postgres_restore_disposition_g11_stamina_watermark() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    assert_eq!(
        record(&app, &progress("record-stamina.valid.json")).await.0,
        StatusCode::OK
    );
    let accepted = journal_http_during_restore(
        &db,
        SELLER,
        PROGRESS_SAN,
        http::PROGRESS_WATERMARK_PATH,
        &progress("watermark-baseline.valid.json"),
        Decision::Resolve,
    )
    .await;
    assert_eq!(
        accepted,
        r#"{"contract_version":1,"result":"accepted","complete_through":"1"}"#
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_streams WHERE family='stamina' AND baseline_complete AND published_through=1 AND watermark_recovery=3").await, 1);
    assert_eq!(
        db.count("SELECT count(*) FROM character_restore_queue WHERE resolved_at IS NOT NULL")
            .await,
        1
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_restore_disposition_g9_record() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    let (app, body) = session_fixture(&db, 9).await;
    let body = body.replace(r#""rare_drop_count":1"#, r#""rare_drop_count":0"#);
    let identities = Arc::new(
        IdentityMap::new(vec![Binding {
            identity: Identity::san("sessions.oteryn.internal").unwrap(),
            group: crate::sessions::GROUP.into(),
        }])
        .unwrap(),
    );
    let router = |ingest| {
        crate::sessions::router_with_party(
            db.pool.clone(),
            crate::sessions::Settings {
                ingest,
                commands: false,
                source: "game.test".into(),
            },
            identities.clone(),
            true,
        )
    };
    assert_eq!(
        publish_segment(&router(false), &body).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(publish_segment(&app, "{}").await, StatusCode::BAD_REQUEST);
    assert_eq!(
        post(&app, PROGRESS_SAN, crate::sessions::RECORDS, &body)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let sent = body.clone();
    let accepted = with_restore_disposition(&db, SELLER, Decision::Retain, async move {
        publish_segment(&app, &sent).await
    })
    .await;
    assert_eq!(accepted, StatusCode::OK);
    assert_eq!(publish_segment(&router(true), &body).await, StatusCode::OK);
    assert_eq!(db.count("SELECT count(*) FROM pd_g9_records").await, 1);
    assert_eq!(
        db.count("SELECT count(*) FROM pd_g9_streams WHERE stored_through=1 AND applied_through=1")
            .await,
        1
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_restore_disposition_progress_observation() {
    use crate::authority::progress_read::read_character_progress;
    use crate::store::Freshness;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    db.create(SELLER, CHARACTER, WORLD, ["9", "12", "1789998000"])
        .await;
    let app = app(&db, Arc::new(FixedClock(PROGRESS_NOW)), true);
    assert_eq!(
        record(&app, &progress("record-stamina.valid.json")).await.0,
        StatusCode::OK
    );
    assert_eq!(
        post(
            &app,
            PROGRESS_SAN,
            http::PROGRESS_WATERMARK_PATH,
            &progress("watermark-baseline.valid.json")
        )
        .await
        .0,
        StatusCode::OK
    );
    let read = |actor| {
        let pool = db.pool.clone();
        async move {
            read_character_progress(
                &pool,
                actor,
                id(CHARACTER),
                PROGRESS_AUTHORITY,
                "stamina",
                TrustedTime {
                    unix_ms: PROGRESS_NOW,
                    uncertainty_ms: 0,
                },
            )
            .await
        }
    };
    let result = with_restore_disposition(&db, SELLER, Decision::Retain, read(id(SELLER))).await;
    let (freshness, rows) = result.unwrap();
    assert!(matches!(freshness, Freshness::Fresh));
    assert_eq!(
        serde_json::to_value(&rows[0].payload).unwrap()["stamina_minutes"],
        2400
    );
    assert!(matches!(read(id(BUYER)).await, Err(Error::Denied)));
    db.close().await;
}

#[tokio::test]
async fn postgres_restore_disposition_item_evidence() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    let resolve = |actor| {
        let pool = db.pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            JournalEvidence {
                source: ITEMS_AUTHORITY.into(),
            }
            .resolve(&mut tx, actor, id(WORLD), Some(id(CHARACTER)), "ITEMS")
            .await
        }
    };
    let scope = with_restore_disposition(&db, SELLER, Decision::Retain, resolve(id(SELLER)))
        .await
        .unwrap();
    assert_eq!(scope.account_id, SELLER);
    assert_eq!(scope.character_id.as_deref(), Some(CHARACTER));
    assert!(matches!(
        resolve(id(BUYER)).await,
        Err(crate::items::model::Error::Denied)
    ));
    db.close().await;
}

async fn collection_restore_fixture(db: &Db) {
    seller(db).await;
    db.exec("UPDATE accounts SET email_verified_at=now()", &[])
        .await;
}

#[tokio::test]
async fn postgres_restore_disposition_collection_list() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    collection_restore_fixture(&db).await;
    let list = |actor| {
        let pool = db.pool.clone();
        async move { CollectionEvidence::characters(pool.begin().await.unwrap(), actor).await }
    };
    assert_eq!(
        with_restore_disposition(&db, SELLER, Decision::Retain, list(id(SELLER)))
            .await
            .unwrap(),
        vec![(id(CHARACTER), "Hero".into())]
    );
    assert!(list(id(BUYER)).await.unwrap().is_empty());
    db.close().await;
}

#[tokio::test]
async fn postgres_restore_disposition_collection_detail() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    collection_restore_fixture(&db).await;
    let read = |actor| {
        let pool = db.pool.clone();
        async move {
            CollectionEvidence::read(
                pool.begin().await.unwrap(),
                actor,
                id(CHARACTER),
                ITEMS_AUTHORITY,
                PROGRESS_AUTHORITY,
            )
            .await
        }
    };
    let evidence = with_restore_disposition(&db, SELLER, Decision::Retain, read(id(SELLER)))
        .await
        .unwrap();
    assert_eq!(evidence.inventory_updated_ms, None);
    assert_eq!(evidence.bestiary_feed_updated_ms, None);
    assert!(matches!(read(id(BUYER)).await, Err(Error::Denied)));
    db.close().await;
}

#[tokio::test]
async fn postgres_restore_disposition_collection_bestiary() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    collection_restore_fixture(&db).await;
    let read = |actor| {
        let pool = db.pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            // Collection mutations protect the journal before taking the account row.
            CollectionEvidence::lock_bestiary(&mut tx, actor, PROGRESS_AUTHORITY).await?;
            sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(actor)
                .execute(&mut *tx)
                .await?;
            CollectionEvidence::bestiary(&mut tx, actor, id(CHARACTER), PROGRESS_AUTHORITY).await
        }
    };
    assert!(matches!(read(id(SELLER)).await, Err(Error::Unavailable)));
    // Publish an empty baseline without admitting any unproven catalogue records.
    let now = db_now(&db).await;
    let mut settings = settings(true);
    settings.families.insert("bestiary".into());
    let router = crate::journal::configured_router(db.pool.clone(), &settings, identities());
    let watermark = progress("watermark-baseline.valid.json")
        .replace(r#""stamina""#, r#""bestiary""#)
        .replace(r#""complete_through":"1""#, r#""complete_through":"0""#)
        .replace(&PROGRESS_NOW.to_string(), &now.to_string());
    assert_eq!(
        post(
            &router,
            PROGRESS_SAN,
            http::PROGRESS_WATERMARK_PATH,
            &watermark
        )
        .await
        .0,
        StatusCode::OK
    );
    assert!(
        with_restore_disposition(&db, SELLER, Decision::Retain, read(id(SELLER)))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(read(id(BUYER)).await, Err(Error::Denied)));
    db.close().await;
}

#[tokio::test]
async fn postgres_restore_disposition_g9_hunt_read() {
    use crate::hunts::{Filter, journal::Journal};

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL must be set");
    seller(&db).await;
    let (app, segment) = session_fixture(&db, 9).await;
    let segment = segment.replace(r#""rare_drop_count":1"#, r#""rare_drop_count":0"#);
    assert_eq!(publish_segment(&app, &segment).await, StatusCode::OK);
    let now = db_now(&db).await / 1000;
    let read = |actor| {
        let journal = Journal {
            pool: db.pool.clone(),
            source: "game.test".into(),
        };
        async move { journal.read(actor, now, &Filter::default(), &[]).await }
    };
    let hunts = with_restore_disposition(&db, SELLER, Decision::Retain, read(id(SELLER)))
        .await
        .unwrap();
    assert_eq!(hunts.len(), 1);
    assert!(read(id(BUYER)).await.is_err());
    db.close().await;
}
