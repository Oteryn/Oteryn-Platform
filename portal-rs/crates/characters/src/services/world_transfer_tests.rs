#![allow(clippy::unwrap_used)]

use super::*;
use crate::services::Settings;
use oteryn_db::test_support::{create_fixture_schema, global_lock_guard};
use sqlx::{PgPool, postgres::PgPoolOptions};

struct Fixture {
    admin: PgPool,
    schema: String,
    store: Store,
    payer: Uuid,
    request: ConfirmedRequest,
}

impl Fixture {
    async fn new(coins: i64) -> Self {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL").unwrap();
        let admin = PgPool::connect(&url).await.unwrap();
        let schema = format!("placement_{}", Uuid::now_v7().simple());
        create_fixture_schema(&admin, &schema).await.unwrap();
        let search = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .after_connect(move |conn, _| {
                let search = search.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(search)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        oteryn_db::migrate(&pool).await.unwrap();
        let payer = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
                     VALUES($1,'payer@example.invalid','test','active',now(),'en')",
        )
        .bind(payer)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
            .bind(payer)
            .execute(&pool)
            .await
            .unwrap();
        let source_world_id = Uuid::now_v7();
        let destination_world_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO world_status(id,name,world_transfer_eligible)
                     VALUES($1,'Antica',true),($2,'Secura',true)",
        )
        .bind(source_world_id)
        .bind(destination_world_id)
        .execute(&pool)
        .await
        .unwrap();
        let mut tx = pool.begin().await.unwrap();
        let expires_at = super::super::now(&mut tx).await.unwrap() + 600;
        tx.commit().await.unwrap();
        let services = Services::new(
            pool,
            Settings {
                enabled: true,
                wallet_enabled: true,
                ..Settings::default()
            },
        );
        let store = Store::new(
            services,
            Flags {
                world_transfer: true,
                sex_change: true,
            },
        );
        let fixture = Self {
            admin,
            schema,
            store,
            payer,
            request: ConfirmedRequest {
                request_id: Uuid::now_v7(),
                operation_id: Uuid::now_v7(),
                character_id: Uuid::now_v7(),
                source_world_id,
                change: Change::WorldTransfer {
                    destination_world_id,
                },
                expected_character_revision: 8,
                policy_revision: 2,
                expires_at,
            },
        };
        if coins > 0 {
            fixture.fund(coins).await;
        }
        fixture
    }

    async fn fund(&self, coins: i64) {
        sqlx::query(
            "WITH funding AS (
                INSERT INTO wallet_operations(id,kind,account_id,amount)
                VALUES(uuidv7(),'adjustment',$1,$2) RETURNING id
             ) INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
               SELECT uuidv7(),id,$1,$2,0 FROM funding",
        )
        .bind(self.payer)
        .bind(coins)
        .execute(self.pool())
        .await
        .unwrap();
    }

    fn pool(&self) -> &PgPool {
        &self.store.services.pool
    }

    async fn bind(&self) -> Result<Record, Error> {
        self.store.bind_request(self.payer, self.request).await
    }

    async fn settle(&self, outcome: ServiceOutcome) -> Result<Record, Error> {
        self.store.settle(self.request.operation_id, outcome).await
    }

    async fn counts(&self) -> (i64, i64, i64) {
        sqlx::query_as(
            "SELECT (SELECT count(*) FROM character_placement_requests),
                    (SELECT count(*) FROM character_placement_orders),
                    (SELECT count(*) FROM wallet_reservations)",
        )
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    async fn balance(&self) -> (i64, i64) {
        sqlx::query_as(
            "SELECT coalesce(sum(available_delta),0)::bigint, coalesce(sum(reserved_delta),0)::bigint
             FROM wallet_entries WHERE account_id=$1",
        )
        .bind(self.payer)
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    async fn close(self) {
        self.pool().close().await;
        crate::test_support::drop_migrated_schema(&self.admin, &self.schema)
            .await
            .unwrap();
        self.admin.close().await;
    }
}

#[tokio::test]
async fn binding_replay_and_capture_are_atomic_and_concurrent() {
    let Some(_guard) = global_lock_guard().await.unwrap() else {
        eprintln!("PostgreSQL test requires PORTAL_TEST_DATABASE_URL");
        return;
    };
    let f = Fixture::new(1_000).await;
    let (first, replay) = tokio::join!(f.bind(), f.bind());
    let first = first.unwrap();
    assert_eq!(replay.unwrap(), first);
    assert_eq!(f.counts().await, (1, 1, 1));
    assert_eq!(f.balance().await, (250, 750));

    let mut legacy = f.pool().begin().await.unwrap();
    let rename = wire::Intent {
        character_id: f.request.character_id,
        account_id: f.payer,
        expected_character_revision: f.request.expected_character_revision,
        action: wire::Action::Rename {
            requested_name: "Aldric Vale".into(),
        },
    };
    let key = format!("character-service:{}", Uuid::now_v7());
    assert!(
        wire::enqueue_in(&mut legacy, Uuid::now_v7(), &key, &rename)
            .await
            .is_err()
    );
    legacy.rollback().await.unwrap();

    let keys: (String, String, String, Uuid, Uuid, Uuid) = sqlx::query_as(
        "SELECT reserve_key,capture_key,release_key,reservation_id,capture_id,release_id
         FROM character_placement_orders WHERE operation_id=$1",
    )
    .bind(f.request.operation_id)
    .fetch_one(f.pool())
    .await
    .unwrap();
    let operation = f.request.operation_id;
    assert_eq!(keys.0, format!("world-transfer:reserve:{operation}"));
    assert_eq!(keys.1, format!("world-transfer:capture:{operation}"));
    assert_eq!(keys.2, format!("world-transfer:release:{operation}"));
    assert_eq!(Some(keys.3), first.reservation_id);
    assert!(keys.3 != keys.4 && keys.4 != keys.5 && keys.3 != keys.5);

    let mut changed = f.request;
    changed.operation_id = Uuid::now_v7();
    assert!(matches!(
        f.store.bind_request(f.payer, changed).await,
        Err(Error::Conflict)
    ));
    changed = f.request;
    changed.policy_revision += 1;
    assert!(matches!(
        f.store.bind_request(f.payer, changed).await,
        Err(Error::Conflict)
    ));

    for outcome in [ServiceOutcome::Pending, ServiceOutcome::Conflict] {
        let record = f.settle(outcome).await.unwrap();
        assert_eq!(record.state, State::Reconcile);
        assert_eq!(record.request.operation_id, operation);
        assert!(record.fenced);
        assert_eq!(f.balance().await, (250, 750));
    }

    let outcome = ServiceOutcome::Committed {
        character_revision: 9,
    };
    // Hold the order row while starting two independent settlement transactions.
    let mut blocker = f.pool().begin().await.unwrap();
    lock_record(&mut blocker, operation).await.unwrap();
    let settle = async { tokio::join!(f.settle(outcome.clone()), f.settle(outcome.clone())) };
    let release = async {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE pid <> pg_backend_pid() AND wait_event_type='Lock'
                       AND query LIKE '%character_placement_requests%FOR UPDATE OF o'",
                )
                .fetch_one(f.pool())
                .await
                .unwrap();
                if waiting == 2 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        blocker.commit().await.unwrap();
    };
    let ((a, b), ()) = tokio::join!(settle, release);
    let a = a.unwrap();
    assert_eq!(a, b.unwrap());
    assert_eq!(
        a.state,
        State::Committed {
            character_revision: 9
        }
    );
    assert_eq!(f.bind().await.unwrap(), a);
    assert_eq!(f.balance().await, (250, 0));

    let effects: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id,kind FROM wallet_operations WHERE reference_id=$1 ORDER BY kind")
            .bind(keys.3)
            .fetch_all(f.pool())
            .await
            .unwrap();
    assert_eq!(effects, vec![(keys.4, "capture".into())]);
    let capacity: i64 = sqlx::query_scalar(
        "SELECT amount FROM wallet_incoming_capacity WHERE id=$1 AND account_id=$2",
    )
    .bind(operation)
    .bind(f.payer)
    .fetch_one(f.pool())
    .await
    .unwrap();
    assert_eq!(capacity, 750);
    let code = "CHAR_CMD_INTENT_EXPIRED".to_owned();
    assert!(matches!(
        f.settle(ServiceOutcome::Refused { code: code.clone() })
            .await,
        Err(Error::Conflict)
    ));
    let (first, replay) = tokio::join!(
        f.store.compensate_after_restore(operation, code.clone()),
        f.store.compensate_after_restore(operation, code.clone()),
    );
    let first = first.unwrap();
    assert_eq!(first, replay.unwrap());
    assert_eq!(
        first.state,
        State::Compensated {
            character_revision: 9,
            code
        }
    );
    assert_eq!(f.settle(outcome).await.unwrap(), first);
    assert_eq!(f.balance().await, (1_000, 0));
    let (credits, remaining_capacity): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM wallet_operations WHERE reference_id=$1 AND kind='adjustment'),
                (SELECT count(*) FROM wallet_incoming_capacity WHERE id=$2)",
    )
    .bind(keys.4)
    .bind(operation)
    .fetch_one(f.pool())
    .await
    .unwrap();
    assert_eq!((credits, remaining_capacity), (1, 0));
    assert!(first.fenced);
    assert!(matches!(
        f.store.clear_fence(operation, &a.state).await,
        Err(Error::Conflict)
    ));
    assert!(
        !f.store
            .clear_fence(operation, &first.state)
            .await
            .unwrap()
            .fenced
    );
    f.close().await;
}

#[tokio::test]
async fn refusal_releases_once_and_late_commit_conflicts() {
    let Some(_guard) = global_lock_guard().await.unwrap() else {
        eprintln!("PostgreSQL test requires PORTAL_TEST_DATABASE_URL");
        return;
    };
    let f = Fixture::new(750).await;
    f.bind().await.unwrap();
    let code = "CHAR_CMD_WORLD_NOT_ACCEPTED".to_owned();
    let outcome = ServiceOutcome::Refused { code: code.clone() };
    let (a, b) = tokio::join!(f.settle(outcome.clone()), f.settle(outcome));
    let a = a.unwrap();
    assert_eq!(a, b.unwrap());
    assert_eq!(a.state, State::Refused { code });
    assert!(matches!(
        f.settle(ServiceOutcome::Committed {
            character_revision: 9
        })
        .await,
        Err(Error::Conflict)
    ));
    assert_eq!(f.balance().await, (750, 0));
    let operations: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM wallet_operations WHERE reference_id=$1")
            .bind(a.reservation_id)
            .fetch_all(f.pool())
            .await
            .unwrap();
    assert_eq!(operations, ["release"]);
    f.close().await;
}

#[tokio::test]
async fn disabled_one_world_and_failed_reserve_leave_no_writes() {
    let Some(_guard) = global_lock_guard().await.unwrap() else {
        eprintln!("PostgreSQL test requires PORTAL_TEST_DATABASE_URL");
        return;
    };
    let f = Fixture::new(0).await;
    let disabled = Store::new(f.store.services.clone(), Flags::default());
    let mut sex = f.request;
    sex.change = Change::SexChange {
        requested_sex: Sex::Female,
    };
    for request in [f.request, sex] {
        assert!(matches!(
            disabled.bind_request(f.payer, request).await,
            Err(Error::Unavailable)
        ));
    }
    assert_eq!(f.counts().await, (0, 0, 0));
    assert!(matches!(f.bind().await, Err(Error::Denied)));
    assert_eq!(f.counts().await, (0, 0, 0));
    let mut invalid = f.request;
    invalid.change = Change::WorldTransfer {
        destination_world_id: invalid.source_world_id,
    };
    assert!(matches!(
        f.store.bind_request(f.payer, invalid).await,
        Err(Error::BadInput)
    ));
    let mut expired = f.request;
    expired.expires_at = 1;
    assert!(matches!(
        f.store.bind_request(f.payer, expired).await,
        Err(Error::Denied)
    ));
    assert_eq!(f.counts().await, (0, 0, 0));

    f.fund(750).await;
    sqlx::query("UPDATE world_status SET world_transfer_eligible=false WHERE id<>$1")
        .bind(f.request.source_world_id)
        .execute(f.pool())
        .await
        .unwrap();
    assert!(matches!(f.bind().await, Err(Error::Denied)));
    assert_eq!(f.counts().await, (0, 0, 0));
    let world_only = Store::new(
        f.store.services.clone(),
        Flags {
            world_transfer: true,
            sex_change: false,
        },
    );
    assert!(matches!(
        world_only.bind_request(f.payer, sex).await,
        Err(Error::Unavailable)
    ));
    let sex_only = Store::new(
        f.store.services.clone(),
        Flags {
            world_transfer: false,
            sex_change: true,
        },
    );
    assert_eq!(
        sex_only
            .bind_request(f.payer, sex)
            .await
            .unwrap()
            .reservation_id,
        None
    );
    assert_eq!(f.counts().await, (1, 1, 0));
    f.close().await;
}

#[test]
fn optional_receipts_map_all_outcomes() {
    let cases = [
        (
            Some(
                include_bytes!("../commands/fixtures-v2/world-transfer-committed.json").as_slice(),
            ),
            ServiceOutcome::Committed {
                character_revision: 18,
            },
        ),
        (
            Some(
                include_bytes!("../commands/fixtures-v2/world-transfer-world-not-accepted.json")
                    .as_slice(),
            ),
            ServiceOutcome::Refused {
                code: "CHAR_CMD_WORLD_NOT_ACCEPTED".into(),
            },
        ),
        (
            Some(
                include_bytes!("../commands/fixtures-v2/world-transfer-operation-conflict.json")
                    .as_slice(),
            ),
            ServiceOutcome::Conflict,
        ),
        (None, ServiceOutcome::Pending),
    ];
    for (raw, expected) in cases {
        let receipt =
            OptionalReceipt::decode(codec_capabilities(), OptionalCommand::WorldTransfer, raw)
                .unwrap();
        assert_eq!(ServiceOutcome::try_from(receipt).unwrap(), expected);
    }
}
