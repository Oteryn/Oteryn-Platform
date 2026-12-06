#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use oteryn_wallet::*;
use sqlx::{PgConnection, PgPool, postgres::PgPoolOptions};
use std::{sync::Arc, time::Duration};
use tokio::sync::Barrier;
use uuid::Uuid;

#[derive(Debug, Clone)]
struct Accounts(Vec<Uuid>);
impl AccountStateReader for Accounts {
    async fn state(&self, _: &mut PgConnection, account: Uuid) -> AccountState {
        if self.0.contains(&account) {
            AccountState::Active
        } else {
            AccountState::Unknown
        }
    }
}
#[derive(Debug, Clone)]
struct Blocks {
    blocked: Option<Uuid>,
    unknown: bool,
}
impl TransferBlockCheck for Blocks {
    async fn permission(&self, _: &mut PgConnection, account: Uuid) -> TransferPermission {
        if self.unknown {
            TransferPermission::Unknown
        } else if self.blocked == Some(account) {
            TransferPermission::Blocked
        } else {
            TransferPermission::Allowed
        }
    }
}
#[derive(Debug, Clone)]
struct Audit(bool);
impl AuditHook for Audit {
    async fn adjustment(&self, connection: &mut PgConnection, event: &AdjustmentAudit) -> bool {
        let inserted = sqlx::query("INSERT INTO test_audit (id, actor, reason, before_amount, after_amount) VALUES ($1,$2,$3,$4,$5)")
            .bind(event.operation_id).bind(event.actor_id).bind(&event.reason).bind(event.before.available).bind(event.after.available)
            .execute(connection).await.is_ok();
        inserted && self.0
    }
}
#[derive(Debug)]
struct Inactive;
impl AccountStateReader for Inactive {
    async fn state(&self, _: &mut PgConnection, _: Uuid) -> AccountState {
        AccountState::Inactive
    }
}
type TestLedger = Ledger<Accounts, Blocks, Audit>;
struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    async fn open() -> Option<Self> {
        Self::open_at(None).await
    }
    async fn open_at(version: Option<i64>) -> Option<Self> {
        Self::open_with_clock(version, false).await
    }

    async fn open_with_clock(version: Option<i64>, fixed_clock: bool) -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED PostgreSQL wallet test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let admin = PgPool::connect(&url).await.unwrap();
        // SQL identifiers below contain only this fixed prefix and generated UUID hex.
        let schema = format!("wallet_test_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let search_path = format!("SET search_path TO {schema}");
        // Migrations run without the statement timeout: they wait on the
        // migrator's database-wide lock while other schemas migrate.
        let migrator_path = search_path.clone();
        let migrator = PgPoolOptions::new()
            .max_connections(1)
            .after_connect(move |conn, _| {
                let sql = migrator_path.clone();
                Box::pin(async move {
                    sqlx::query(sqlx::AssertSqlSafe(sql)).execute(conn).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        if let Some(version) = version {
            oteryn_db::MIGRATOR
                .run_to(version, &migrator)
                .await
                .unwrap();
        } else {
            oteryn_db::migrate(&migrator).await.unwrap();
        }
        migrator.close().await;
        let search_path = if fixed_clock {
            format!("SET search_path TO {schema}, pg_catalog")
        } else {
            search_path
        };
        let pool = PgPoolOptions::new()
            .max_connections(25)
            .after_connect(move |conn, _| {
                let sql = search_path.clone();
                Box::pin(async move {
                    sqlx::query(sqlx::AssertSqlSafe(sql))
                        .execute(&mut *conn)
                        .await?;
                    sqlx::query("SET statement_timeout='10s'")
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE test_audit (id uuid PRIMARY KEY, actor uuid, reason text, before_amount bigint, after_amount bigint)").execute(&pool).await.unwrap();
        Some(Self {
            pool,
            admin,
            schema,
        })
    }
    fn ledger(&self, accounts: &[Uuid]) -> TestLedger {
        Ledger::new(
            self.pool.clone(),
            WalletFlags { enabled: true },
            Accounts(accounts.to_vec()),
            Blocks {
                blocked: None,
                unknown: false,
            },
            Audit(true),
        )
        .with_coin_maturity(false)
        .with_coin_wire_v2_required(false)
    }
    async fn close(self) {
        self.pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await
        .unwrap();
        self.admin.close().await;
    }
}
fn refused<T: std::fmt::Debug>(result: Result<T, Error>, expected: Refusal) {
    assert!(
        matches!(result, Err(Error::Refused(reason)) if reason == expected),
        "expected {expected:?}"
    );
}
fn id() -> Uuid {
    Uuid::now_v7()
}
async fn fund(ledger: &TestLedger, account: Uuid, amount: i64) {
    ledger
        .adjust(id(), account, amount, id(), "Test grant")
        .await
        .unwrap();
}

async fn record_receipt_cutover(pool: &PgPool, entries: &[Uuid]) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "CREATE TEMP TABLE wallet_pre_sequence_entries (id uuid PRIMARY KEY) ON COMMIT DROP",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO wallet_pre_sequence_entries SELECT unnest($1::uuid[])")
        .bind(entries)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO wallet_receipt_cutover (evidence_ref) VALUES ('upgrade fixture')")
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

async fn seed_receipt_entry(
    conn: &mut PgConnection,
    account: Uuid,
    key: Uuid,
    entry: Uuid,
    kind: &str,
    available: i64,
    reserved: i64,
) {
    sqlx::query(
        "WITH operation AS (
             INSERT INTO wallet_operations (id, account_id, kind, amount)
             VALUES ($1,$2,$3,abs($4::bigint)) RETURNING id
         )
         INSERT INTO wallet_entries (id, operation_id, account_id, available_delta, reserved_delta)
         SELECT $5, id, $2, $4, $6 FROM operation",
    )
    .bind(key)
    .bind(account)
    .bind(kind)
    .bind(available)
    .bind(entry)
    .bind(reserved)
    .execute(conn)
    .await
    .unwrap();
}

#[tokio::test]
async fn upgrade_preserves_verified_legacy_wallet_receipts() {
    let sequence_migration = 20261105220208;
    let previous = oteryn_db::MIGRATOR
        .iter()
        .map(|migration| migration.version)
        .filter(|version| *version < sequence_migration)
        .max()
        .unwrap();
    let Some(db) = Database::open_at(Some(previous)).await else {
        return;
    };
    let (account, credit, reserve) = (id(), id(), id());
    let credit_entry = Uuid::from_u128(20);
    let reserve_entry = Uuid::from_u128(30);
    sqlx::query("INSERT INTO wallet_accounts (account_id) VALUES ($1)")
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();
    // Insert the reserve entry first so the sequence backfill reverses UUID order.
    let mut conn = db.pool.acquire().await.unwrap();
    seed_receipt_entry(&mut conn, account, reserve, reserve_entry, "reserve", -5, 5).await;
    seed_receipt_entry(
        &mut conn,
        account,
        credit,
        credit_entry,
        "adjustment",
        20,
        0,
    )
    .await;
    drop(conn);
    sqlx::query("INSERT INTO wallet_reservations (id, account_id, amount) VALUES ($1,$2,5)")
        .bind(reserve)
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();
    let ledger = db.ledger(&[account]);
    let legacy_receipts = || async {
        [
            ledger.operation(reserve).await.unwrap().unwrap(),
            ledger.operation(credit).await.unwrap().unwrap(),
        ]
    };
    let before = legacy_receipts().await;
    assert_eq!(
        (before[0].available_after, before[0].reserved_after),
        (15, 5)
    );
    assert_eq!(
        (before[1].available_after, before[1].reserved_after),
        (20, 0)
    );
    let uuid_page = HistoryPage {
        before: Some(reserve_entry),
        limit: 1,
    };
    let uuid_history = ledger.history(account, uuid_page).await.unwrap();
    let snapshot: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM wallet_entries ORDER BY id")
        .fetch_all(&db.pool)
        .await
        .unwrap();

    // The database-wide migration lock can wait behind other test schemas.
    let mut connection = db.pool.acquire().await.unwrap();
    sqlx::query("SET statement_timeout = 0")
        .execute(&mut *connection)
        .await
        .unwrap();
    oteryn_db::MIGRATOR.run(&mut *connection).await.unwrap();
    connection.close().await.unwrap();

    let sequence_rows: Vec<(Uuid, i64)> =
        sqlx::query_as("SELECT id, entry_sequence FROM wallet_entries ORDER BY entry_sequence")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        sequence_rows.iter().map(|row| row.0).collect::<Vec<_>>(),
        [reserve_entry, credit_entry]
    );
    let numeric_page = NumericHistoryPage {
        before: u64::try_from(sequence_rows[1].1).unwrap(),
        limit: 1,
    };
    let unverified = ledger.operation(reserve).await.unwrap().unwrap();
    assert_eq!(
        (unverified.available_after, unverified.reserved_after),
        (-5, 5)
    );

    let (post, actor) = (id(), id());
    let post_receipt = ledger
        .adjust(post, account, 10, actor, "After T29")
        .await
        .unwrap();
    assert_eq!(
        (post_receipt.available_after, post_receipt.reserved_after),
        (25, 5)
    );
    let (later, later_entry) = (id(), Uuid::from_u128(10));
    let mut conn = db.pool.acquire().await.unwrap();
    seed_receipt_entry(&mut conn, account, later, later_entry, "adjustment", 7, 0).await;
    drop(conn);

    let error = record_receipt_cutover(&db.pool, &[reserve_entry, later_entry])
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    assert_eq!(ledger.operation(reserve).await.unwrap(), Some(unverified));
    record_receipt_cutover(&db.pool, &snapshot).await.unwrap();

    assert_eq!(legacy_receipts().await, before);
    fund(&ledger, account, 3).await;
    assert_eq!(legacy_receipts().await, before);
    let replay = ledger
        .adjust(post, account, 10, actor, "After T29")
        .await
        .unwrap();
    assert_eq!(
        replay,
        Receipt {
            replayed: true,
            ..post_receipt
        }
    );
    let latest = ledger.operation(later).await.unwrap().unwrap();
    assert_eq!((latest.available_after, latest.reserved_after), (32, 5));
    assert_eq!(
        ledger.history(account, uuid_page).await.unwrap(),
        uuid_history
    );
    let mut tx = db.pool.begin().await.unwrap();
    let numeric_history = ledger
        .numeric_history_in(&mut tx, account, numeric_page)
        .await
        .unwrap();
    assert_eq!(numeric_history.len(), 1);
    assert_eq!(numeric_history[0].operation_id, reserve);
    assert_eq!(numeric_history[0].sequence, sequence_rows[0].1);
    tx.commit().await.unwrap();
    db.close().await;
}

#[tokio::test]
async fn twenty_concurrent_debits_cannot_make_balance_negative() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (sender, recipient) = (id(), id());
    let ledger = Arc::new(db.ledger(&[sender, recipient]));
    fund(&ledger, sender, 10).await;
    let barrier = Arc::new(Barrier::new(20));
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let (ledger, barrier) = (ledger.clone(), barrier.clone());
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            ledger.transfer(id(), sender, recipient, 1).await
        }));
    }
    let mut succeeded = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => succeeded += 1,
            Err(Error::Refused(Refusal::InsufficientFunds)) => {}
            other => panic!("unexpected debit result: {other:?}"),
        }
    }
    assert_eq!(succeeded, 10);
    assert_eq!(ledger.balance(sender).await.unwrap().available, 0);
    assert_eq!(ledger.balance(recipient).await.unwrap().available, 10);
    let transfers: i64 = sqlx::query_scalar("SELECT count(*) FROM wallet_transfers")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(transfers, 10);
    drop(ledger);
    db.close().await;
}

#[tokio::test]
async fn transfer_replay_is_atomic_and_payload_bound() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (sender, recipient, key) = (id(), id(), id());
    let ledger = Arc::new(db.ledger(&[sender, recipient]));
    fund(&ledger, sender, 20).await;
    let barrier = Arc::new(Barrier::new(20));
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let (ledger, barrier) = (ledger.clone(), barrier.clone());
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            ledger.transfer(key, sender, recipient, 7).await.unwrap()
        }));
    }
    let mut fresh = 0;
    for task in tasks {
        if !task.await.unwrap().replayed {
            fresh += 1;
        }
    }
    assert_eq!(fresh, 1);
    refused(
        ledger.transfer(key, sender, recipient, 8).await,
        Refusal::IdempotencyConflict,
    );
    refused(
        ledger.reserve(key, sender, 7).await,
        Refusal::IdempotencyConflict,
    );
    assert_eq!(ledger.balance(sender).await.unwrap().available, 13);
    assert_eq!(ledger.balance(recipient).await.unwrap().available, 7);
    drop(ledger);
    db.close().await;
}

#[tokio::test]
async fn opposite_transfers_use_deterministic_locks() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (a, b) = (id(), id());
    assert_eq!(lock_order(a, b), lock_order(b, a));
    let ledger = Arc::new(db.ledger(&[a, b]));
    fund(&ledger, a, 100).await;
    fund(&ledger, b, 100).await;
    let barrier = Arc::new(Barrier::new(20));
    let mut tasks = Vec::new();
    for n in 0..20 {
        let (ledger, barrier) = (ledger.clone(), barrier.clone());
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            let (from, to) = if n % 2 == 0 { (a, b) } else { (b, a) };
            ledger.transfer(id(), from, to, 1).await.unwrap();
        }));
    }
    tokio::time::timeout(Duration::from_secs(15), async {
        for task in tasks {
            task.await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(ledger.balance(a).await.unwrap().available, 100);
    assert_eq!(ledger.balance(b).await.unwrap().available, 100);
    drop(ledger);
    db.close().await;
}

#[tokio::test]
async fn reservation_capture_release_and_replay() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (a, b, reservation) = (id(), id(), id());
    let ledger = db.ledger(&[a, b]);
    fund(&ledger, a, 100).await;
    ledger.reserve(reservation, a, 60).await.unwrap();
    assert!(ledger.reserve(reservation, a, 60).await.unwrap().replayed);
    assert_eq!(
        ledger.balance(a).await.unwrap(),
        Balance {
            available: 40,
            reserved: 60
        }
    );
    refused(
        ledger.transfer(id(), a, b, 41).await,
        Refusal::InsufficientFunds,
    );
    refused(
        ledger.reserve(id(), a, 41).await,
        Refusal::InsufficientFunds,
    );
    refused(
        ledger.release(id(), b, reservation).await,
        Refusal::ReservationMissing,
    );
    let capture = id();
    ledger.capture(capture, a, reservation).await.unwrap();
    assert!(
        ledger
            .capture(capture, a, reservation)
            .await
            .unwrap()
            .replayed
    );
    refused(
        ledger.release(id(), a, reservation).await,
        Refusal::ReservationSettled,
    );
    refused(
        ledger.capture(id(), a, reservation).await,
        Refusal::ReservationSettled,
    );
    let reservation = id();
    let release = id();
    ledger.reserve(reservation, a, 30).await.unwrap();
    ledger.release(release, a, reservation).await.unwrap();
    assert!(
        ledger
            .release(release, a, reservation)
            .await
            .unwrap()
            .replayed
    );
    refused(
        ledger.capture(id(), a, reservation).await,
        Refusal::ReservationSettled,
    );
    assert_eq!(
        ledger.balance(a).await.unwrap(),
        Balance {
            available: 40,
            reserved: 0
        }
    );
    db.close().await;
}

#[tokio::test]
async fn blocks_and_unknown_accounts_fail_closed() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (a, b) = (id(), id());
    let ledger = db.ledger(&[a, b]);
    fund(&ledger, a, 10).await;
    for blocked in [a, b] {
        let denied = Ledger::new(
            db.pool.clone(),
            WalletFlags { enabled: true },
            Accounts(vec![a, b]),
            Blocks {
                blocked: Some(blocked),
                unknown: false,
            },
            Audit(true),
        )
        .with_coin_wire_v2_required(false);
        refused(
            denied.transfer(id(), a, b, 1).await,
            Refusal::TransferBlocked,
        );
    }
    let unknown = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        Accounts(vec![a, b]),
        Blocks {
            blocked: None,
            unknown: true,
        },
        Audit(true),
    )
    .with_coin_wire_v2_required(false);
    refused(
        unknown.transfer(id(), a, b, 1).await,
        Refusal::TransferStateUnknown,
    );
    refused(
        ledger.transfer(id(), a, id(), 1).await,
        Refusal::AccountDenied,
    );
    refused(
        ledger.transfer(id(), id(), b, 1).await,
        Refusal::AccountDenied,
    );
    refused(ledger.balance(id()).await, Refusal::AccountDenied);
    refused(ledger.reserve(id(), id(), 1).await, Refusal::AccountDenied);
    let inactive = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        Inactive,
        Blocks {
            blocked: None,
            unknown: false,
        },
        Audit(true),
    )
    .with_coin_wire_v2_required(false);
    refused(
        inactive.transfer(id(), a, b, 1).await,
        Refusal::AccountDenied,
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM wallet_transfers")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(ledger.balance(a).await.unwrap().available, 10);
    db.close().await;
}

#[tokio::test]
async fn staff_adjustment_audit_is_atomic_and_idempotent() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (a, actor, key) = (id(), id(), id());
    let ledger = db.ledger(&[a]);
    ledger
        .adjust(key, a, 15, actor, "Correction")
        .await
        .unwrap();
    assert!(
        ledger
            .adjust(key, a, 15, actor, "Correction")
            .await
            .unwrap()
            .replayed
    );
    refused(
        ledger.adjust(key, a, 15, actor, "Different").await,
        Refusal::IdempotencyConflict,
    );
    let record: (Uuid, String, i64, i64) = sqlx::query_as(
        "SELECT actor,reason,before_amount,after_amount FROM test_audit WHERE id=$1",
    )
    .bind(key)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(record, (actor, "Correction".into(), 0, 15));
    let denied = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        Accounts(vec![a]),
        Blocks {
            blocked: None,
            unknown: false,
        },
        Audit(false),
    );
    let key = id();
    refused(
        denied.adjust(key, a, 5, actor, "Denied").await,
        Refusal::AuditDenied,
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM test_audit")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    ledger
        .adjust(key, a, -5, actor, "Retry after rollback")
        .await
        .unwrap();
    refused(
        ledger.adjust(id(), a, -11, actor, "Too much").await,
        Refusal::InsufficientFunds,
    );
    assert_eq!(ledger.balance(a).await.unwrap().available, 10);
    db.close().await;
}

#[tokio::test]
async fn history_pagination_and_immutable_entries() {
    let Some(db) = Database::open().await else {
        return;
    };
    let a = id();
    let ledger = db.ledger(&[a]);
    for _ in 0..5 {
        fund(&ledger, a, 1).await;
    }
    let first = ledger
        .history(
            a,
            HistoryPage {
                before: None,
                limit: 2,
            },
        )
        .await
        .unwrap();
    let second = ledger
        .history(
            a,
            HistoryPage {
                before: Some(first[1].id),
                limit: 2,
            },
        )
        .await
        .unwrap();
    let third = ledger
        .history(
            a,
            HistoryPage {
                before: Some(second[1].id),
                limit: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!((first.len(), second.len(), third.len()), (2, 2, 1));
    assert!(first[1].id > second[0].id && second[1].id > third[0].id);
    assert_eq!(first[0].available_delta, 1);
    // Identifiers are a fixed allowlist, never external input.
    for table in [
        "wallet_entries",
        "wallet_operations",
        "wallet_adjustments",
        "wallet_transfers",
        "wallet_receipt_cutover",
    ] {
        assert!(
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
                .execute(&db.pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query(sqlx::AssertSqlSafe(format!("TRUNCATE {table} CASCADE")))
                .execute(&db.pool)
                .await
                .is_err()
        );
    }
    assert!(
        sqlx::query("UPDATE wallet_entries SET available_delta=999")
            .execute(&db.pool)
            .await
            .is_err()
    );
    assert_eq!(ledger.balance(a).await.unwrap().available, 5);
    db.close().await;
}

#[tokio::test]
async fn invalid_input_overflow_and_recipient_failure_roll_back() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (a, b) = (id(), id());
    let ledger = db.ledger(&[a, b]);
    for amount in [0, -1, i64::MIN] {
        refused(
            ledger.transfer(id(), a, b, amount).await,
            Refusal::InvalidAmount,
        );
        refused(
            ledger.reserve(id(), a, amount).await,
            Refusal::InvalidAmount,
        );
    }
    refused(ledger.transfer(id(), a, a, 1).await, Refusal::SameAccount);
    refused(
        ledger.balance(Uuid::nil()).await,
        Refusal::InvalidIdentifier,
    );
    refused(
        ledger.reserve(Uuid::nil(), a, 1).await,
        Refusal::InvalidIdentifier,
    );
    refused(
        ledger.adjust(id(), a, 0, id(), "Invalid").await,
        Refusal::InvalidAmount,
    );
    refused(
        ledger.adjust(id(), a, i64::MIN, id(), "Invalid").await,
        Refusal::InvalidAmount,
    );
    for reason in [" ".to_owned(), "a".repeat(1001)] {
        refused(
            ledger.adjust(id(), a, 1, id(), &reason).await,
            Refusal::InvalidReason,
        );
    }
    refused(
        ledger
            .history(
                a,
                HistoryPage {
                    before: None,
                    limit: 0,
                },
            )
            .await,
        Refusal::InvalidPage,
    );
    let disabled = Ledger::new(
        db.pool.clone(),
        WalletFlags::default(),
        Accounts(vec![a, b]),
        Blocks {
            blocked: None,
            unknown: false,
        },
        Audit(true),
    );
    refused(disabled.balance(a).await, Refusal::Disabled);
    refused(disabled.transfer(id(), a, b, 1).await, Refusal::Disabled);
    refused(disabled.reserve(id(), a, 1).await, Refusal::Disabled);
    refused(disabled.release(id(), a, id()).await, Refusal::Disabled);
    refused(disabled.capture(id(), a, id()).await, Refusal::Disabled);
    refused(
        disabled.adjust(id(), a, 1, id(), "Disabled").await,
        Refusal::Disabled,
    );
    refused(
        disabled.history(a, HistoryPage::default()).await,
        Refusal::Disabled,
    );
    fund(&ledger, a, 10).await;
    fund(&ledger, b, MAX_BALANCE).await;
    refused(ledger.transfer(id(), a, b, 1).await, Refusal::Overflow);
    assert_eq!(ledger.balance(a).await.unwrap().available, 10);
    assert_eq!(ledger.balance(b).await.unwrap().available, MAX_BALANCE);
    db.close().await;
}

#[tokio::test]
async fn round3_paid_topup_capacity_survives_competing_credits_and_reservations() {
    let db = Database::open().await.expect("real PostgreSQL is required");
    let (account, sender) = (id(), id());
    let ledger = db.ledger(&[account, sender]);
    fund(&ledger, account, MAX_BALANCE - 60).await;
    fund(&ledger, sender, 11).await;
    ledger.reserve(id(), account, 100).await.unwrap();

    // Reproduce the committed state after the success webhook and before delivery.
    let packages = [(id(), 30), (id(), 20)];
    for (intent, coins) in packages {
        let mut tx = db.pool.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
             VALUES ($1,$2,'test',$1::uuid::text,300,'EUR','succeeded')",
        )
        .bind(intent)
        .bind(account)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id)
             VALUES ($1,$2,'test-package',$3,300,'EUR',$1)",
        )
        .bind(intent)
        .bind(account)
        .bind(coins)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    let credit = id();
    refused(
        ledger
            .adjust(credit, account, 11, id(), "Competing grant")
            .await,
        Refusal::Overflow,
    );
    assert!(ledger.operation(credit).await.unwrap().is_none());
    let transfer = id();
    refused(
        ledger.transfer(transfer, sender, account, 11).await,
        Refusal::Overflow,
    );
    assert!(ledger.operation(transfer).await.unwrap().is_none());
    assert_eq!(ledger.balance(sender).await.unwrap().available, 11);

    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(account)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    refused(
        reserve_incoming_in(&mut tx, id(), account, 11).await,
        Refusal::Overflow,
    );
    reserve_incoming_in(&mut tx, id(), account, 5)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    ledger.transfer(transfer, sender, account, 5).await.unwrap();

    let topup = ledger.clone().with_adjustment_kind(AdjustmentKind::TopUp);
    for (intent, coins) in packages {
        let reason = format!("wallet-top-up:{intent}");
        for replayed in [false, true] {
            let mut tx = db.pool.begin().await.unwrap();
            let receipt = topup
                .adjust_in(&mut tx, intent, account, coins, account, &reason)
                .await
                .unwrap();
            assert_eq!(receipt.replayed, replayed);
            tx.commit().await.unwrap();
        }
    }
    let balance = ledger.balance(account).await.unwrap();
    assert_eq!(balance.reserved, 100);
    assert_eq!(balance.available + balance.reserved, MAX_BALANCE - 5);
    db.close().await;
}

#[tokio::test]
async fn paid_topup_replays_after_account_becomes_ineligible() {
    let Some(db) = Database::open().await else {
        return;
    };
    let account = id();
    let key = id();
    let reason = format!("wallet-top-up:{key}");
    let active = db
        .ledger(&[account])
        .with_adjustment_kind(AdjustmentKind::TopUp);
    let mut tx = db.pool.begin().await.unwrap();
    let credit = active
        .adjust_in(&mut tx, key, account, 25, account, &reason)
        .await
        .unwrap();
    assert!(!credit.replayed);
    tx.commit().await.unwrap();

    let restricted = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        Inactive,
        Blocks {
            blocked: None,
            unknown: false,
        },
        Audit(true),
    )
    .with_adjustment_kind(AdjustmentKind::TopUp);
    let mut tx = db.pool.begin().await.unwrap();
    let replay = restricted
        .adjust_in(&mut tx, key, account, 25, account, &reason)
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.available_after, credit.available_after);
    tx.commit().await.unwrap();

    let mut tx = db.pool.begin().await.unwrap();
    refused(
        restricted
            .adjust_in(&mut tx, key, account, 26, account, &reason)
            .await,
        Refusal::IdempotencyConflict,
    );
    let new_key = id();
    refused(
        restricted
            .adjust_in(
                &mut tx,
                new_key,
                account,
                25,
                account,
                &format!("wallet-top-up:{new_key}"),
            )
            .await,
        Refusal::AccountDenied,
    );
    tx.rollback().await.unwrap();

    assert_eq!(active.balance(account).await.unwrap().available, 25);
    db.close().await;
}

#[tokio::test]
async fn one_coin_balance_store_debit_and_audited_grants() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (a, b, actor) = (id(), id(), id());
    let ledger = db.ledger(&[a, b]);
    fund(&ledger, a, 40).await;
    let grant = id();
    let first = ledger
        .grant(grant, a, 60, actor, "Reward", GrantKind::Reward)
        .await
        .unwrap();
    assert_eq!(
        (first.kind.as_str(), first.available_after),
        ("reward", 100)
    );
    assert!(
        ledger
            .grant(grant, a, 60, actor, "Reward", GrantKind::Reward)
            .await
            .unwrap()
            .replayed
    );
    refused(
        ledger
            .grant(grant, a, 61, actor, "Reward", GrantKind::Reward)
            .await,
        Refusal::IdempotencyConflict,
    );
    refused(
        ledger.transfer(id(), a, b, 101).await,
        Refusal::InsufficientFunds,
    );
    refused(
        ledger.reserve_offer(id(), a, 101, 100).await,
        Refusal::InsufficientFunds,
    );
    let store = db
        .ledger(&[a, b])
        .with_adjustment_kind(AdjustmentKind::StorePurchase);
    let key = id();
    let mut tx = db.pool.begin().await.unwrap();
    store
        .adjust_in(&mut tx, key, a, -70, a, &format!("store-purchase:{key}"))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        ledger.balance(a).await.unwrap(),
        Balance {
            available: 30,
            reserved: 0
        }
    );
    // A store purchase is one debit of the one balance: one entry.
    let history = ledger.history(a, HistoryPage::default()).await.unwrap();
    assert_eq!(history.iter().filter(|e| e.operation_id == key).count(), 1);
    let key = id();
    let mut tx = db.pool.begin().await.unwrap();
    refused(
        store
            .adjust_in(&mut tx, key, a, -31, a, &format!("store-purchase:{key}"))
            .await,
        Refusal::InsufficientFunds,
    );
    tx.rollback().await.unwrap();
    assert_eq!(
        ledger
            .operation(grant)
            .await
            .unwrap()
            .unwrap()
            .available_after,
        100
    );
    refused(
        ledger
            .grant(id(), a, 0, actor, "Bad", GrantKind::StaffGrant)
            .await,
        Refusal::InvalidAmount,
    );
    refused(
        ledger
            .grant(id(), a, 1, actor, " ", GrantKind::StaffGrant)
            .await,
        Refusal::InvalidReason,
    );
    let denied = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        Accounts(vec![a, b]),
        Blocks {
            blocked: None,
            unknown: false,
        },
        Audit(false),
    );
    refused(
        denied
            .grant(id(), a, 1, actor, "Denied", GrantKind::StaffGrant)
            .await,
        Refusal::AuditDenied,
    );
    fund(&ledger, b, MAX_BALANCE).await;
    refused(
        ledger
            .grant(id(), b, 1, actor, "Overflow", GrantKind::StaffGrant)
            .await,
        Refusal::Overflow,
    );
    db.close().await;
}

/// Owner decision 2026-11-12: one coin class. A reward or staff grant is
/// spendable, reservable and transferable exactly like a paid top-up.
#[tokio::test]
async fn reward_credit_is_spendable_and_transferable_like_a_top_up() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (a, b, c, actor) = (id(), id(), id(), id());
    let ledger = db.ledger(&[a, b, c]);
    ledger
        .grant(id(), a, 50, actor, "Reward", GrantKind::Reward)
        .await
        .unwrap();
    ledger
        .grant(id(), a, 50, actor, "Staff", GrantKind::StaffGrant)
        .await
        .unwrap();
    let sent = ledger.transfer(id(), a, b, 60).await.unwrap();
    assert_eq!((sent.available_after, sent.reserved_after), (40, 0));
    let offer = id();
    let reserved = ledger.reserve_offer(offer, a, 30, 100).await.unwrap();
    assert_eq!(
        (reserved.available_after, reserved.reserved_after),
        (10, 30)
    );
    ledger.settle(id(), offer, c, 30).await.unwrap();
    let store = db
        .ledger(&[a, b, c])
        .with_adjustment_kind(AdjustmentKind::StorePurchase);
    let key = id();
    let mut tx = db.pool.begin().await.unwrap();
    store
        .adjust_in(&mut tx, key, a, -10, a, &format!("store-purchase:{key}"))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(ledger.balance(a).await.unwrap(), Balance::default());
    // Coins received from reward coins are ordinary coins for the recipient.
    ledger.transfer(id(), b, c, 60).await.unwrap();
    assert_eq!(
        ledger.balance(c).await.unwrap(),
        Balance {
            available: 90,
            reserved: 0
        }
    );
    db.close().await;
}

/// Entries written as `non_transferable` before 2026-11-12 stay in history and
/// count toward the one balance, which spends them like any other coin.
#[tokio::test]
async fn historical_non_transferable_entries_count_toward_the_one_balance() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (a, b, actor, old) = (id(), id(), id(), id());
    let ledger = db.ledger(&[a, b]);
    fund(&ledger, a, 10).await;
    sqlx::query("INSERT INTO wallet_operations (id,kind,account_id,amount,reference_id,reason) VALUES ($1,'reward',$2,40,$3,'Reward')")
        .bind(old).bind(a).bind(actor).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO wallet_entries (id,operation_id,account_id,available_delta,reserved_delta,coin_class) VALUES ($1,$2,$3,40,0,'non_transferable')")
        .bind(id()).bind(old).bind(a).execute(&db.pool).await.unwrap();
    assert_eq!(
        ledger.balance(a).await.unwrap(),
        Balance {
            available: 50,
            reserved: 0
        }
    );
    assert_eq!(
        ledger
            .operation(old)
            .await
            .unwrap()
            .unwrap()
            .available_after,
        50
    );
    let sent = ledger.transfer(id(), a, b, 50).await.unwrap();
    assert_eq!(sent.available_after, 0);
    refused(
        ledger.transfer(id(), a, b, 1).await,
        Refusal::InsufficientFunds,
    );
    let history = ledger.history(a, HistoryPage::default()).await.unwrap();
    assert_eq!(history.iter().filter(|e| e.operation_id == old).count(), 1);
    db.close().await;
}

#[tokio::test]
async fn market_partial_fills_replays_release_and_exhaustion() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (a, b, c) = (id(), id(), id());
    let ledger = db.ledger(&[a, b, c]);
    fund(&ledger, a, 100).await;
    let offer = id();
    ledger.reserve_offer(offer, a, 80, 100).await.unwrap();
    refused(
        ledger.reserve_offer(offer, a, 80, 101).await,
        Refusal::IdempotencyConflict,
    );
    let trade = id();
    let first = ledger.settle(trade, offer, b, 30).await.unwrap();
    assert_eq!((first.available_after, first.reserved_after), (20, 50));
    ledger.settle(id(), offer, c, 20).await.unwrap();
    let replay = ledger.settle(trade, offer, b, 30).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.reserved_after, 50);
    refused(
        ledger.settle(trade, offer, c, 30).await,
        Refusal::IdempotencyConflict,
    );
    refused(
        ledger.settle(trade, id(), b, 30).await,
        Refusal::IdempotencyConflict,
    );
    let release = id();
    let released = ledger.release(release, a, offer).await.unwrap();
    assert_eq!(released.amount, 30);
    assert_eq!(released.available_after, 50);
    assert!(ledger.release(release, a, offer).await.unwrap().replayed);
    refused(
        ledger.settle(id(), offer, b, 1).await,
        Refusal::InsufficientFunds,
    );
    let offer = id();
    ledger.reserve_offer(offer, a, 50, 1).await.unwrap();
    ledger.settle(id(), offer, b, 25).await.unwrap();
    ledger.settle(id(), offer, b, 25).await.unwrap();
    refused(
        ledger.settle(id(), offer, b, 1).await,
        Refusal::InsufficientFunds,
    );
    assert_eq!(ledger.balance(a).await.unwrap().reserved, 0);
    assert_eq!(ledger.balance(b).await.unwrap().available, 80);
    assert_eq!(ledger.balance(c).await.unwrap().available, 20);
    assert_eq!(
        ledger.history(b, HistoryPage::default()).await.unwrap()[0].counterparty_account_id,
        Some(a)
    );
    db.close().await;
}

#[tokio::test]
async fn concurrent_market_fills_never_over_capture() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (a, b) = (id(), id());
    let ledger = Arc::new(db.ledger(&[a, b]));
    fund(&ledger, a, 100).await;
    let offer = id();
    ledger.reserve_offer(offer, a, 100, 1).await.unwrap();
    let barrier = Arc::new(Barrier::new(12));
    let mut tasks = Vec::new();
    for _ in 0..12 {
        let ledger = ledger.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            ledger.settle(id(), offer, b, 10).await
        }));
    }
    let mut successes = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => successes += 1,
            Err(Error::Refused(Refusal::InsufficientFunds)) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(successes, 10);
    assert_eq!(ledger.balance(a).await.unwrap().reserved, 0);
    assert_eq!(ledger.balance(b).await.unwrap().available, 100);
    db.close().await;
}

#[tokio::test]
async fn market_refusals_and_key_validation_are_atomic() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (a, b) = (id(), id());
    let ledger = db.ledger(&[a, b]);
    fund(&ledger, a, 10).await;
    refused(
        ledger.reserve_offer(id(), a, 1, 0).await,
        Refusal::InvalidAmount,
    );
    refused(
        ledger.settle(id(), id(), b, 1).await,
        Refusal::ReservationMissing,
    );
    let offer = id();
    ledger.reserve_offer(offer, a, 10, 1).await.unwrap();
    refused(ledger.settle(id(), offer, a, 1).await, Refusal::SameAccount);
    refused(
        ledger.settle(id(), offer, b, 0).await,
        Refusal::InvalidAmount,
    );
    refused(
        ledger.settle(id(), offer, b, 11).await,
        Refusal::InsufficientFunds,
    );
    let blocked = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        Accounts(vec![a, b]),
        Blocks {
            blocked: Some(b),
            unknown: false,
        },
        Audit(true),
    );
    let key = id();
    refused(
        blocked.settle(key, offer, b, 1).await,
        Refusal::TransferBlocked,
    );
    assert!(ledger.operation(key).await.unwrap().is_none());
    assert_eq!(ledger.balance(a).await.unwrap().reserved, 10);
    db.close().await;
}

#[path = "coin_http/mod.rs"]
mod coin_http;

#[tokio::test]
async fn postgres_credit_debt_selection_has_enforced_cardinality_bound() {
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await else {
        return;
    };
    let account = Uuid::now_v7();
    let ids: Vec<_> = (0..129).map(|_| Uuid::now_v7()).collect();
    sqlx::query("INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at) SELECT id,$2,id,1,1,'PLN',2,'testing',now()+interval '1 hour' FROM unnest($1::uuid[]) id")
        .bind(&ids).bind(account).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,environment,payment_intent_id,state,code) SELECT id,$2,id,id,id,1,1,'PLN',2,'testing',id,'processing','test' FROM unnest($1::uuid[]) id")
        .bind(&ids).bind(account).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO coin_purchase_reversals(id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome) SELECT id,id,$2,'refund','test',id::text,1,0,'held' FROM unnest($1::uuid[]) id")
        .bind(&ids).bind(account).execute(&db.pool).await.unwrap();
    let key = Uuid::now_v7();
    let result = db
        .ledger(&[account])
        .adjust(key, account, 200, Uuid::now_v7(), "bounded credit")
        .await;
    assert!(matches!(
        result,
        Err(Error::Refused(Refusal::TransferStateUnknown))
    ));
    let counts: (i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM wallet_operations),(SELECT count(*) FROM coin_debt_settlements)").fetch_one(&db.pool).await.unwrap();
    assert_eq!(counts, (0, 0));
    // Small credits can make progress through a large debt set. After one
    // repayment the remaining 128 debts fit a single larger credit.
    let ledger = db.ledger(&[account]);
    ledger
        .adjust(
            Uuid::now_v7(),
            account,
            1,
            Uuid::now_v7(),
            "small repayment",
        )
        .await
        .unwrap();
    ledger
        .adjust(
            Uuid::now_v7(),
            account,
            200,
            Uuid::now_v7(),
            "remaining repayment",
        )
        .await
        .unwrap();
    assert_eq!(ledger.balance(account).await.unwrap().available, 72);
    let mut connection = db.pool.acquire().await.unwrap();
    assert_eq!(outstanding_debt(&mut connection, account).await.unwrap(), 0);
    drop(connection);
    // A different account can still receive a credit; the bound is per account.
    let other = Uuid::now_v7();
    db.ledger(&[other])
        .adjust(Uuid::now_v7(), other, 1, Uuid::now_v7(), "unrelated credit")
        .await
        .unwrap();
    db.close().await;
    eprintln!(
        "PG postgres_credit_debt_selection_has_enforced_cardinality_bound {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn l6_04_wallet_safe_release_allows_suspended_holder() {
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await else {
        return;
    };
    let account = id();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,$1::text||'@example.invalid','test','active',now(),'en')").bind(account).execute(&db.pool).await.unwrap();
    fund(&db.ledger(&[account]), account, 1000).await;
    let ledger = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        wire::DatabasePolicy,
        wire::DatabasePolicy,
        wire::DatabasePolicy,
    );
    let (one, two) = (id(), id());
    ledger.reserve(one, account, 100).await.unwrap();
    ledger.reserve(two, account, 200).await.unwrap();
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();
    let key = id();
    ledger.release(key, account, one).await.unwrap();
    assert!(ledger.release(key, account, one).await.unwrap().replayed);
    let mut tx = db.pool.begin().await.unwrap();
    let key = id();
    ledger
        .settle_in(&mut tx, key, account, two, false)
        .await
        .unwrap();
    assert!(
        ledger
            .settle_in(&mut tx, key, account, two, false)
            .await
            .unwrap()
            .replayed
    );
    tx.commit().await.unwrap();
    let totals:(i64,i64)=sqlx::query_as("SELECT sum(available_delta)::bigint,sum(reserved_delta)::bigint FROM wallet_entries WHERE account_id=$1").bind(account).fetch_one(&db.pool).await.unwrap();
    assert_eq!(totals, (1000, 0));
    db.close().await;
    eprintln!(
        "PG l6_04_wallet_safe_release_allows_suspended_holder {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn exact_replays_revalidate_current_transfer_permission() {
    let started = std::time::Instant::now();
    let db = Database::open().await.expect("real PostgreSQL is required");
    let (a, b) = (id(), id());
    let ledger = db.ledger(&[a, b]);
    fund(&ledger, a, 100).await;
    let (transfer, offer, trade) = (id(), id(), id());
    ledger.transfer(transfer, a, b, 10).await.unwrap();
    ledger.reserve_offer(offer, a, 50, 100).await.unwrap();
    ledger.settle(trade, offer, b, 10).await.unwrap();
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM wallet_entries")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    for party in [a, b] {
        for unknown in [false, true] {
            let denied = Ledger::new(
                db.pool.clone(),
                WalletFlags { enabled: true },
                Accounts(vec![a, b]),
                Blocks {
                    blocked: Some(party),
                    unknown,
                },
                Audit(true),
            );
            let refusal = if unknown {
                Refusal::TransferStateUnknown
            } else {
                Refusal::TransferBlocked
            };
            refused(denied.transfer(transfer, a, b, 10).await, refusal);
            if party == a {
                refused(denied.reserve_offer(offer, a, 50, 100).await, refusal);
            }
            refused(denied.settle(trade, offer, b, 10).await, refusal);
            refused(
                denied.transfer(transfer, a, b, 11).await,
                Refusal::IdempotencyConflict,
            );
            refused(
                denied.reserve_offer(offer, a, 50, 101).await,
                Refusal::IdempotencyConflict,
            );
            refused(
                denied.settle(trade, offer, b, 11).await,
                Refusal::IdempotencyConflict,
            );
        }
    }
    assert_eq!(
        before,
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_entries")
            .fetch_one(&db.pool)
            .await
            .unwrap()
    );
    db.close().await;
    eprintln!(
        "PG exact_replays_revalidate_current_transfer_permission {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[path = "postgres/maturity.rs"]
mod maturity;
