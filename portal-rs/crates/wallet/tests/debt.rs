#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Coin debt settlement on real PostgreSQL (owner decision 2026-11-14): every
//! credit pays held-reversal debt first, oldest first, audited, in the credit's
//! transaction; outgoing transfers and market listings wait for it.

use oteryn_wallet::*;
use sqlx::{PgConnection, PgPool, postgres::PgPoolOptions};
use std::sync::Arc;
use tokio::sync::Barrier;
use uuid::Uuid;

#[derive(Debug, Clone, Copy)]
struct Open;
impl AccountStateReader for Open {
    async fn state(&self, _: &mut PgConnection, _: Uuid) -> AccountState {
        AccountState::Active
    }
}
impl TransferBlockCheck for Open {
    async fn permission(&self, _: &mut PgConnection, _: Uuid) -> TransferPermission {
        TransferPermission::Allowed
    }
}
impl AuditHook for Open {
    async fn adjustment(&self, _: &mut PgConnection, _: &AdjustmentAudit) -> bool {
        true
    }
}
type TestLedger = Ledger<Open, Open, Open>;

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
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED PostgreSQL wallet debt test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let admin = PgPool::connect(&url).await.unwrap();
        // SQL identifiers below contain only this fixed prefix and generated UUID hex.
        let schema = format!("wallet_debt_test_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        // Migrations run without the statement timeout: they wait on the
        // migrator's database-wide lock while other schemas migrate.
        let migrator = Self::pool(&url, &schema, 1, false).await;
        if let Some(version) = version {
            oteryn_db::MIGRATOR
                .run_to(version, &migrator)
                .await
                .unwrap();
        } else {
            oteryn_db::migrate(&migrator).await.unwrap();
        }
        migrator.close().await;
        let pool = Self::pool(&url, &schema, 25, true).await;
        Some(Self {
            pool,
            admin,
            schema,
        })
    }
    async fn pool(url: &str, schema: &str, size: u32, timeout: bool) -> PgPool {
        let search_path = format!("SET search_path TO {schema}, pg_catalog");
        let configured = oteryn_db::lazy_pool(url).expect("test pool options");
        PgPoolOptions::new()
            .max_connections(size)
            .after_connect(move |conn, _| {
                let sql = search_path.clone();
                Box::pin(async move {
                    sqlx::query(sqlx::AssertSqlSafe(sql))
                        .execute(&mut *conn)
                        .await?;
                    if timeout {
                        sqlx::query("SET statement_timeout='10s'")
                            .execute(conn)
                            .await?;
                    }
                    Ok(())
                })
            })
            .connect_with((*configured.connect_options()).clone())
            .await
            .unwrap()
    }
    fn ledger(&self) -> TestLedger {
        Ledger::new(
            self.pool.clone(),
            WalletFlags { enabled: true },
            Open,
            Open,
            Open,
        )
        .with_coin_wire_v2_required(false)
    }
    /// A held reversal of `coins`, `age` seconds old: the debt payments records
    /// when the balance no longer covers a refund or chargeback.
    async fn debt(&self, account: Uuid, coins: i64, age: i64) -> Uuid {
        let (quote, order, reversal) = (id(), id(), id());
        sqlx::query("INSERT INTO coin_purchase_quotes (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at,consumed_at) VALUES ($1,$2,$3,$4,100,'EUR',2,'testing',now(),now())")
            .bind(quote).bind(account).bind(id()).bind(coins).execute(&self.pool).await.unwrap();
        sqlx::query("INSERT INTO coin_purchase_orders (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,environment,payment_intent_id,state,code,review_required) VALUES ($1,$2,$3,$4,$5,$6,100,'EUR',2,'testing',$7,'processing','review',true)")
            .bind(order).bind(account).bind(id()).bind(quote).bind(id()).bind(coins).bind(id())
            .execute(&self.pool).await.unwrap();
        sqlx::query("INSERT INTO coin_purchase_reversals (id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome,created_at) VALUES ($1,$2,$3,'chargeback','test',$4,$5,0,'held',now()-make_interval(secs=>$6::double precision))")
            .bind(reversal).bind(order).bind(account).bind(reversal.to_string()).bind(coins).bind(age as f64)
            .execute(&self.pool).await.unwrap();
        reversal
    }
    async fn owed(&self, account: Uuid) -> i64 {
        let mut connection = self.pool.acquire().await.unwrap();
        outstanding_debt(&mut connection, account).await.unwrap()
    }
    async fn owed_on(&self, reversal: Uuid) -> i64 {
        sqlx::query_scalar("SELECT owed FROM coin_outstanding_debts WHERE reversal_id=$1")
            .bind(reversal)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    async fn available(&self, account: Uuid) -> i64 {
        self.ledger().balance(account).await.unwrap().available
    }
    async fn close(self) {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema)
            .await
            .unwrap();
        self.admin.close().await;
    }
}
fn id() -> Uuid {
    Uuid::now_v7()
}

async fn settled_checkout(pool: &PgPool, account: Uuid, coins: i64) -> Uuid {
    let intent = id();
    // Exercise the interrupted checkout shape as well as the settled intent:
    // the final checkout link can be missing until the browser retries.
    sqlx::query(
        "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
         VALUES($1,$2,'test',$1::uuid::text,250,'PLN','succeeded')",
    )
    .bind(intent)
    .bind(account)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,
                                     intended_payment_intent_id)
         VALUES($1,$2,'fixture',$3,250,'PLN',$1)",
    )
    .bind(intent)
    .bind(account)
    .bind(coins)
    .execute(pool)
    .await
    .unwrap();
    intent
}

#[tokio::test]
async fn credit_cannot_spend_debt_already_counted_toward_paid_checkout() {
    let db = Database::open().await.expect("PostgreSQL required");
    let ledger = db.ledger();
    let (account, actor, key) = (id(), id(), id());
    let balance = MAX_BALANCE - 80;
    ledger
        .adjust(id(), account, balance, actor, "Opening balance")
        .await
        .unwrap();
    let debt = db.debt(account, 20, 1).await;
    let intent = settled_checkout(&db.pool, account, 100).await;

    refused(
        ledger.adjust(key, account, 1, actor, "Correction").await,
        Refusal::Overflow,
    );
    assert_eq!(db.owed_on(debt).await, 20);
    assert_eq!(db.available(account).await, balance);

    let mut tx = db.pool.begin().await.unwrap();
    let delivery = db.ledger().with_adjustment_kind(AdjustmentKind::TopUp);
    let reason = format!("wallet-top-up:{intent}");
    delivery
        .adjust_in(&mut tx, intent, account, 100, account, &reason)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(db.owed_on(debt).await, 20);
    refused(
        ledger.adjust(key, account, 1, actor, "Correction").await,
        Refusal::Overflow,
    );
    let mut tx = db.pool.begin().await.unwrap();
    delivery
        .adjust_in(&mut tx, intent, account, 100, account, &reason)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(db.owed_on(debt).await, 0);
    assert_eq!(db.available(account).await, MAX_BALANCE);

    let mut tx = db.pool.begin().await.unwrap();
    assert!(
        delivery
            .adjust_in(&mut tx, intent, account, 100, account, &reason)
            .await
            .unwrap()
            .replayed
    );
    tx.commit().await.unwrap();
    db.close().await;
}

#[tokio::test]
async fn neutral_release_and_debit_can_recover_legacy_overbooking() {
    let db = Database::open().await.expect("PostgreSQL required");
    let ledger = db.ledger().with_coin_maturity(true);
    let (account, actor, reservation, release) = (id(), id(), id(), id());
    ledger
        .adjust(id(), account, MAX_BALANCE - 100, actor, "Opening balance")
        .await
        .unwrap();
    ledger
        .reserve_offer(reservation, account, MAX_BALANCE - 100, None)
        .await
        .unwrap();
    let intent = settled_checkout(&db.pool, account, 101).await;

    let released = ledger.release(release, account, reservation).await.unwrap();
    assert_eq!(
        (released.available_after, released.reserved_after),
        (MAX_BALANCE - 100, 0)
    );
    assert!(
        ledger
            .release(release, account, reservation)
            .await
            .unwrap()
            .replayed
    );
    ledger
        .adjust(id(), account, -1, actor, "Free headroom")
        .await
        .unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    ledger
        .with_adjustment_kind(AdjustmentKind::TopUp)
        .adjust_in(
            &mut tx,
            intent,
            account,
            101,
            account,
            &format!("wallet-top-up:{intent}"),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(db.available(account).await, MAX_BALANCE);
    db.close().await;
}

#[tokio::test]
async fn concurrent_transfers_only_use_capacity_left_after_paid_checkout() {
    let db = Database::open().await.expect("PostgreSQL required");
    let ledger = db.ledger();
    let (sender, recipient, actor) = (id(), id(), id());
    ledger
        .adjust(id(), sender, 2, actor, "Opening balance")
        .await
        .unwrap();
    ledger
        .adjust(id(), recipient, MAX_BALANCE - 101, actor, "Opening balance")
        .await
        .unwrap();
    settled_checkout(&db.pool, recipient, 100).await;

    let (first, second) = (id(), id());
    let (a, b) = tokio::join!(
        ledger.transfer(first, sender, recipient, 1),
        ledger.transfer(second, sender, recipient, 1)
    );
    let (accepted, rejected, refusal) = if a.is_ok() {
        (first, second, b)
    } else {
        (second, first, a)
    };
    refused(refusal, Refusal::Overflow);
    assert_eq!(db.available(sender).await, 1);
    assert_eq!(db.available(recipient).await, MAX_BALANCE - 100);
    assert!(
        ledger
            .transfer(accepted, sender, recipient, 1)
            .await
            .unwrap()
            .replayed
    );
    assert!(ledger.operation(rejected).await.unwrap().is_none());
    db.close().await;
}

#[tokio::test]
async fn reward_grant_preserves_paid_checkout_capacity() {
    let db = Database::open().await.expect("PostgreSQL required");
    let ledger = db.ledger();
    let (account, actor, key) = (id(), id(), id());
    ledger
        .adjust(id(), account, MAX_BALANCE - 101, actor, "Opening balance")
        .await
        .unwrap();
    settled_checkout(&db.pool, account, 100).await;
    refused(
        ledger
            .grant(key, account, 2, actor, "Reward", GrantKind::Reward)
            .await,
        Refusal::Overflow,
    );
    assert!(ledger.operation(key).await.unwrap().is_none());
    let grant = || ledger.grant(key, account, 1, actor, "Reward", GrantKind::Reward);
    assert_eq!(grant().await.unwrap().available_after, MAX_BALANCE - 100);
    assert!(grant().await.unwrap().replayed);
    db.close().await;
}

#[tokio::test]
async fn market_fill_rolls_back_when_buyer_capacity_is_promised() {
    let db = Database::open().await.expect("PostgreSQL required");
    let ledger = db.ledger();
    let (seller, buyer, actor, offer, fill) = (id(), id(), id(), id(), id());
    ledger
        .adjust(id(), seller, 1, actor, "Opening balance")
        .await
        .unwrap();
    ledger
        .adjust(id(), buyer, MAX_BALANCE - 100, actor, "Opening balance")
        .await
        .unwrap();
    ledger.reserve_offer(offer, seller, 1, None).await.unwrap();
    settled_checkout(&db.pool, buyer, 100).await;
    refused(
        ledger.settle(fill, offer, buyer, 1).await,
        Refusal::Overflow,
    );
    assert_eq!(ledger.balance(seller).await.unwrap().reserved, 1);
    assert!(ledger.operation(fill).await.unwrap().is_none());
    ledger
        .adjust(id(), buyer, -1, actor, "Free headroom")
        .await
        .unwrap();
    ledger.settle(fill, offer, buyer, 1).await.unwrap();
    assert!(ledger.settle(fill, offer, buyer, 1).await.unwrap().replayed);
    assert_eq!(db.available(buyer).await, MAX_BALANCE - 100);
    assert_eq!(ledger.balance(seller).await.unwrap().reserved, 0);
    db.close().await;
}

#[tokio::test]
async fn transfer_reversal_rolls_back_when_sender_capacity_is_promised() {
    let db = Database::open().await.expect("PostgreSQL required");
    let ledger = db.ledger();
    let (sender, recipient, transfer, actor, reversal) =
        (id(), id(), id(), create_account(&db).await.unwrap(), id());
    ledger
        .adjust(id(), sender, MAX_BALANCE - 99, actor, "Opening balance")
        .await
        .unwrap();
    ledger
        .transfer(transfer, sender, recipient, 1)
        .await
        .unwrap();
    settled_checkout(&db.pool, sender, 100).await;
    let mut tx = db.pool.begin().await.unwrap();
    refused(
        reverse_transfer_in(&mut tx, reversal, transfer, actor, "Reviewed reversal").await,
        Refusal::Overflow,
    );
    tx.rollback().await.unwrap();
    assert!(ledger.operation(reversal).await.unwrap().is_none());
    assert_eq!(db.available(recipient).await, 1);
    ledger
        .adjust(id(), sender, -1, actor, "Free headroom")
        .await
        .unwrap();
    for replayed in [false, true] {
        let mut tx = db.pool.begin().await.unwrap();
        let receipt = reverse_transfer_in(&mut tx, reversal, transfer, actor, "Reviewed reversal")
            .await
            .unwrap();
        assert_eq!(receipt.replayed, replayed);
        tx.commit().await.unwrap();
    }
    assert_eq!(db.available(sender).await, MAX_BALANCE - 100);
    assert_eq!(db.available(recipient).await, 0);
    db.close().await;
}

#[tokio::test]
async fn payout_reservation_and_paid_checkout_share_headroom() {
    let db = Database::open().await.expect("PostgreSQL required");
    let ledger = db.ledger();
    let (account, actor, payout) = (id(), id(), id());
    ledger
        .adjust(id(), account, MAX_BALANCE - 100, actor, "Opening balance")
        .await
        .unwrap();
    let intent = settled_checkout(&db.pool, account, 100).await;
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(account)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    refused(
        reserve_incoming_in(&mut tx, payout, account, 1).await,
        Refusal::Overflow,
    );
    tx.rollback().await.unwrap();

    sqlx::query("UPDATE payment_intents SET state='refunded' WHERE id=$1")
        .bind(intent)
        .execute(&db.pool)
        .await
        .unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(account)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    reserve_incoming_in(&mut tx, payout, account, 1)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    refused(
        ledger.adjust(id(), account, 100, actor, "Correction").await,
        Refusal::Overflow,
    );
    ledger
        .adjust(id(), account, 99, actor, "Correction")
        .await
        .unwrap();
    assert_eq!(db.available(account).await, MAX_BALANCE - 1);
    db.close().await;
}
fn refused<T: std::fmt::Debug>(result: Result<T, Error>, expected: Refusal) {
    assert!(
        matches!(result, Err(Error::Refused(reason)) if reason == expected),
        "expected {expected:?}, got {result:?}"
    );
}
async fn grant(ledger: &TestLedger, account: Uuid, amount: i64) -> Receipt {
    ledger
        .grant(
            id(),
            account,
            amount,
            id(),
            "Test reward",
            GrantKind::Reward,
        )
        .await
        .unwrap()
}
/// A purchase credit as payments composes it: the top-up adjustment in the
/// caller's transaction.
async fn top_up(db: &Database, account: Uuid, coins: i64) -> Receipt {
    let key = id();
    let mut tx = db.pool.begin().await.unwrap();
    let receipt = db
        .ledger()
        .with_adjustment_kind(AdjustmentKind::TopUp)
        .adjust_in(
            &mut tx,
            key,
            account,
            coins,
            account,
            &format!("wallet-top-up:{key}"),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    receipt
}

async fn paid_browser_topup(db: &Database, account: Uuid, coins: i64) -> Uuid {
    let intent = id();
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES($1,$2,'test',$1::uuid::text,149,'EUR','created')")
        .bind(intent).bind(account).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,intended_payment_intent_id) VALUES($1,$2,'fixture', $3,149,'EUR',$4)")
        .bind(id()).bind(account).bind(coins).bind(intent).execute(&mut *tx).await.unwrap();
    let before = db.ledger().balance_in(&mut tx, account).await.unwrap();
    let capacity = incoming_capacity_with_topup_in(&mut tx, account, coins)
        .await
        .unwrap();
    assert!(before.available + before.reserved + capacity <= MAX_BALANCE);
    sqlx::query("UPDATE payment_intents SET state='succeeded' WHERE id=$1")
        .bind(intent)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    intent
}

async fn deliver_browser_topup(
    db: &Database,
    intent: Uuid,
    account: Uuid,
    coins: i64,
) -> Result<Receipt, Error> {
    let mut tx = db.pool.begin().await?;
    let receipt = db
        .ledger()
        .with_adjustment_kind(AdjustmentKind::TopUp)
        .adjust_in(
            &mut tx,
            intent,
            account,
            coins,
            account,
            &format!("wallet-top-up:{intent}"),
        )
        .await?;
    tx.commit().await?;
    Ok(receipt)
}

#[tokio::test]
async fn round3_paid_topup_capacity_survives_competing_credits_and_reservations()
-> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let account = create_account(&db).await?;
    let ledger = db.ledger();
    grant(&ledger, account, MAX_BALANCE - 10).await;
    let intent = paid_browser_topup(&db, account, 9).await;
    let mut tx = db.pool.begin().await?;
    ledger.balance_in(&mut tx, account).await?;
    refused(
        reserve_incoming_in(&mut tx, id(), account, 2).await,
        Refusal::Overflow,
    );
    tx.rollback().await?;
    refused(
        ledger.adjust(id(), account, 2, id(), "capacity test").await,
        Refusal::Overflow,
    );
    assert_eq!(db.available(account).await, MAX_BALANCE - 10);
    ledger
        .adjust(id(), account, 1, id(), "capacity test")
        .await?;
    let delivered = deliver_browser_topup(&db, intent, account, 9).await?;
    assert_eq!(delivered.available_after, MAX_BALANCE);
    assert!(
        deliver_browser_topup(&db, intent, account, 9)
            .await?
            .replayed
    );
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn round3_paid_topup_rechecks_debt_after_intervening_repayment()
-> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let account = create_account(&db).await?;
    let first = db.debt(account, 100, 500).await;
    for age in (0..128).rev() {
        db.debt(account, 1, age).await;
    }
    let intent = paid_browser_topup(&db, account, 227).await;
    grant(&db.ledger(), account, 99).await;
    assert_eq!(db.owed_on(first).await, 1);
    refused(
        db.ledger()
            .adjust(id(), account, 227, id(), "ordinary credit")
            .await,
        Refusal::TransferStateUnknown,
    );
    let delivered = deliver_browser_topup(&db, intent, account, 227).await?;
    assert_eq!(delivered.available_after, 98);
    assert_eq!(db.owed(account).await, 0);
    assert!(
        deliver_browser_topup(&db, intent, account, 227)
            .await?
            .replayed
    );
    let repairs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='wallet.coin_debt_settled' AND request_id=$1",
    )
    .bind(intent)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(repairs, 129);
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn credit_smaller_equal_and_larger_than_the_debt() {
    let Some(db) = Database::open().await else {
        return;
    };
    let ledger = db.ledger();
    let (a, b) = (id(), id());
    ledger.adjust(id(), a, 15, id(), "Before").await.unwrap();
    let debt = db.debt(a, 100, 10).await;
    assert_eq!(db.owed(a).await, 100);

    // Smaller: the whole purchase credit pays debt, the balance is unchanged.
    let smaller = top_up(&db, a, 40).await;
    assert_eq!((smaller.amount, smaller.available_after), (40, 15));
    assert_eq!((db.owed(a).await, db.available(a).await), (60, 15));
    // Equal: the rest of the debt is paid by a staff credit.
    let equal = ledger.adjust(id(), a, 60, id(), "Staff").await.unwrap();
    assert_eq!(equal.available_after, 15);
    assert_eq!((db.owed(a).await, db.owed_on(debt).await), (0, 0));
    // No debt left: a credit reaches the balance whole.
    assert_eq!(grant(&ledger, a, 5).await.available_after, 20);

    // Larger: only the remainder reaches the balance.
    db.debt(b, 50, 10).await;
    let larger = grant(&ledger, b, 80).await;
    assert_eq!(larger.available_after, 30);
    assert_eq!((db.owed(b).await, db.available(b).await), (0, 30));
    // A replay neither credits nor settles again.
    let key = id();
    ledger
        .grant(key, b, 7, b, "Replay", GrantKind::StaffGrant)
        .await
        .unwrap();
    let replay = ledger
        .grant(key, b, 7, b, "Replay", GrantKind::StaffGrant)
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.available_after, 37);
    assert_eq!(db.available(b).await, 37);

    // The history shows each credit whole and the repayment beside it.
    let history = ledger
        .history(
            a,
            HistoryPage {
                before: None,
                limit: 100,
            },
        )
        .await
        .unwrap();
    let kinds: Vec<(&str, i64)> = history
        .iter()
        .rev()
        .map(|e| (e.kind.as_str(), e.available_delta))
        .collect();
    assert_eq!(
        kinds,
        [
            ("adjustment", 15),
            ("top_up", 40),
            ("debt_settlement", -40),
            ("adjustment", 60),
            ("debt_settlement", -60),
            ("reward", 5),
        ]
    );
    let settlements: Vec<(i64, i64, Uuid)> = sqlx::query_as("SELECT s.coins,s.owed_before,s.credit_operation_id FROM coin_debt_settlements s WHERE s.account_id=$1 ORDER BY s.created_at,s.id")
        .bind(a).fetch_all(&db.pool).await.unwrap();
    assert_eq!(
        settlements,
        [
            (40, 100, smaller.operation_id),
            (60, 60, equal.operation_id)
        ]
    );
    db.close().await;
}

#[tokio::test]
async fn several_debts_are_settled_oldest_first_and_audited() {
    let Some(db) = Database::open().await else {
        return;
    };
    let ledger = db.ledger();
    let a = id();
    // Created out of age order: the oldest is paid first whatever the id.
    let middle = db.debt(a, 20, 200).await;
    let newest = db.debt(a, 50, 100).await;
    let oldest = db.debt(a, 30, 300).await;
    let credit = grant(&ledger, a, 40).await;
    assert_eq!(credit.available_after, 0);
    assert_eq!(
        (
            db.owed_on(oldest).await,
            db.owed_on(middle).await,
            db.owed_on(newest).await
        ),
        (0, 10, 50)
    );
    type Row = (
        Option<Uuid>,
        String,
        i64,
        i64,
        i64,
        String,
        String,
        String,
        Uuid,
    );
    let audit: Vec<Row> = sqlx::query_as(
        "SELECT actor,target,(before->>'owed')::bigint,(after->>'owed')::bigint,(after->>'applied')::bigint, \
         after->>'account_id',after->>'credit_operation_id',after->>'settlement_operation_id',request_id \
         FROM audit_log WHERE action='wallet.coin_debt_settled' ORDER BY created_at,id",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let settlement: Uuid = sqlx::query_scalar(
        "SELECT id FROM wallet_operations WHERE kind='debt_settlement' AND reference_id=$1",
    )
    .bind(credit.operation_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let expected: Vec<Row> = [(oldest, 30, 30), (middle, 20, 10)]
        .into_iter()
        .map(|(debt, owed, applied)| {
            (
                None,
                debt.to_string(),
                owed,
                owed - applied,
                applied,
                a.to_string(),
                credit.operation_id.to_string(),
                settlement.to_string(),
                credit.operation_id,
            )
        })
        .collect();
    assert_eq!(audit, expected);
    // The next credit continues with the next-oldest debt.
    assert_eq!(grant(&ledger, a, 15).await.available_after, 0);
    assert_eq!(
        (db.owed_on(middle).await, db.owed_on(newest).await),
        (0, 45)
    );
    db.close().await;
}

#[tokio::test]
async fn both_reservation_apis_refuse_new_debits_and_replay_existing_ones() {
    let db = Database::open().await.expect("PostgreSQL is required");
    let ledger = db.ledger();
    for held in [false, true] {
        let account = id();
        ledger
            .adjust(id(), account, 100, id(), "Funds")
            .await
            .unwrap();
        let standalone = id();
        let composed = id();
        assert!(
            !ledger
                .reserve(standalone, account, 10)
                .await
                .unwrap()
                .replayed
        );
        let mut tx = db.pool.begin().await.unwrap();
        assert!(
            !ledger
                .reserve_in(&mut tx, composed, account, 10)
                .await
                .unwrap()
                .replayed
        );
        tx.commit().await.unwrap();

        let reversal = db.debt(account, 10, 0).await;
        if held {
            sqlx::query(
                "INSERT INTO coin_purchase_holds(account_id,order_id,reason)
                         SELECT payer_account_id,order_id,'reversal_insufficient_balance'
                         FROM coin_purchase_reversals WHERE id=$1",
            )
            .bind(reversal)
            .execute(&db.pool)
            .await
            .unwrap();
            // A hold alone also fences new reservations after the debt is repaid.
            grant(&ledger, account, 10).await;
            assert_eq!(db.owed(account).await, 0);
        }

        refused(
            ledger.reserve(id(), account, 1).await,
            Refusal::DebtOutstanding,
        );
        let mut tx = db.pool.begin().await.unwrap();
        refused(
            ledger.reserve_in(&mut tx, id(), account, 1).await,
            Refusal::DebtOutstanding,
        );
        tx.rollback().await.unwrap();
        assert_eq!(db.available(account).await, 80);
        assert!(
            ledger
                .reserve(standalone, account, 10)
                .await
                .unwrap()
                .replayed
        );
        let mut tx = db.pool.begin().await.unwrap();
        assert!(
            ledger
                .reserve_in(&mut tx, composed, account, 10)
                .await
                .unwrap()
                .replayed
        );
        tx.commit().await.unwrap();
        ledger.capture(id(), account, standalone).await.unwrap();
        ledger.release(id(), account, composed).await.unwrap();
        let repaid_on_release = !held && oteryn_wallet::coin_maturity_enabled();
        assert_eq!(
            db.available(account).await,
            if repaid_on_release { 80 } else { 90 }
        );
        assert_eq!(
            db.owed(account).await,
            if held || repaid_on_release { 0 } else { 10 }
        );
    }
    db.close().await;
}

#[tokio::test]
async fn transfer_and_market_listing_wait_for_the_debt() {
    let Some(db) = Database::open().await else {
        return;
    };
    let ledger = db.ledger();
    let (a, b, buyer) = (id(), id(), id());
    ledger.adjust(id(), a, 100, id(), "Funds").await.unwrap();
    // A key used before the debt still replays its committed result.
    let earlier = id();
    ledger.transfer(earlier, a, b, 10).await.unwrap();
    db.debt(a, 25, 10).await;
    refused(
        ledger.transfer(id(), a, b, 10).await,
        Refusal::DebtOutstanding,
    );
    refused(
        ledger.reserve_offer(id(), a, 10, 100).await,
        Refusal::DebtOutstanding,
    );
    assert!(ledger.transfer(earlier, a, b, 10).await.unwrap().replayed);
    refused(ledger.reserve(id(), a, 5).await, Refusal::DebtOutstanding);
    assert_eq!(db.available(a).await, 90);
    // The refused listing left no operation behind.
    let listings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wallet_operations WHERE account_id=$1 AND kind='reserve' AND reason LIKE 'gold-price:%'",
    )
    .bind(a)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(listings, 0);
    // A transfer in pays the debt of its recipient first.
    ledger.adjust(id(), b, 50, id(), "Funds").await.unwrap();
    ledger.transfer(id(), b, a, 20).await.unwrap();
    assert_eq!((db.owed(a).await, db.available(a).await), (5, 90));
    refused(
        ledger.transfer(id(), a, b, 1).await,
        Refusal::DebtOutstanding,
    );
    // A market fill credits its buyer through the same rule.
    let offer = id();
    ledger.reserve_offer(offer, b, 30, 100).await.unwrap();
    db.debt(buyer, 4, 10).await;
    let fill = ledger.settle(id(), offer, buyer, 10).await.unwrap();
    assert_eq!(fill.account_id, b);
    assert_eq!((db.owed(buyer).await, db.available(buyer).await), (0, 6));
    // Settled: all three outgoing paths are open again.
    grant(&ledger, a, 5).await;
    assert_eq!((db.owed(a).await, db.available(a).await), (0, 90));
    ledger.reserve(id(), a, 5).await.unwrap();
    ledger.transfer(id(), a, b, 10).await.unwrap();
    ledger.reserve_offer(id(), a, 10, 100).await.unwrap();
    assert_eq!(db.available(a).await, 65);
    db.close().await;
}

#[tokio::test]
async fn concurrent_credits_and_debits_serialize_on_the_account() {
    let Some(db) = Database::open().await else {
        return;
    };
    let ledger = Arc::new(db.ledger());
    let a = id();
    ledger.adjust(id(), a, 30, id(), "Funds").await.unwrap();
    db.debt(a, 45, 10).await;
    let barrier = Arc::new(Barrier::new(24));
    let mut tasks = Vec::new();
    for n in 0..24 {
        let (ledger, barrier) = (ledger.clone(), barrier.clone());
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            if n % 2 == 0 {
                ledger
                    .grant(id(), a, 5, id(), "Credit", GrantKind::Reward)
                    .await
                    .map(|_| 0)
            } else {
                ledger.adjust(id(), a, -5, id(), "Debit").await.map(|_| 5)
            }
        }));
    }
    let mut debited = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(coins) => debited += coins,
            Err(Error::Refused(Refusal::InsufficientFunds)) => {}
            other => panic!("unexpected result: {other:?}"),
        }
    }
    // Twelve credits of 5 (60): 45 pay the debt, 15 reach the balance.
    assert_eq!(db.owed(a).await, 0);
    let paid: i64 =
        sqlx::query_scalar("SELECT COALESCE(SUM(coins),0)::bigint FROM coin_debt_settlements")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(paid, 45);
    assert_eq!(db.available(a).await, 30 + 60 - 45 - debited);
    assert!(db.available(a).await >= 0);
    drop(ledger);
    db.close().await;
}

#[tokio::test]
async fn balance_and_debt_never_go_negative() {
    let Some(db) = Database::open().await else {
        return;
    };
    let ledger = db.ledger();
    let (a, b) = (id(), id());
    ledger
        .adjust(id(), b, 1_000_000, id(), "Funds")
        .await
        .unwrap();
    let (mut balance, mut owed) = (0_i64, 0_i64);
    // A fixed linear congruential sequence: reproducible, no extra crate.
    let mut seed: u64 = 0x5eed;
    for _ in 0..80 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let amount = i64::try_from((seed >> 33) % 40).unwrap() + 1;
        match (seed >> 20) % 5 {
            0 => {
                db.debt(a, amount, 0).await;
                owed += amount;
            }
            1 => {
                grant(&ledger, a, amount).await;
                let paid = amount.min(owed);
                owed -= paid;
                balance += amount - paid;
            }
            2 => {
                ledger.transfer(id(), b, a, amount).await.unwrap();
                let paid = amount.min(owed);
                owed -= paid;
                balance += amount - paid;
            }
            3 => match ledger.adjust(id(), a, -amount, id(), "Debit").await {
                Ok(_) => balance -= amount,
                Err(Error::Refused(Refusal::InsufficientFunds)) => assert!(amount > balance),
                other => panic!("unexpected debit result: {other:?}"),
            },
            _ => match ledger.transfer(id(), a, b, amount).await {
                Ok(_) => {
                    assert_eq!(owed, 0);
                    balance -= amount;
                }
                Err(Error::Refused(Refusal::DebtOutstanding)) => assert!(owed > 0),
                Err(Error::Refused(Refusal::InsufficientFunds)) => assert!(amount > balance),
                other => panic!("unexpected transfer result: {other:?}"),
            },
        }
        assert!(balance >= 0 && owed >= 0);
        assert_eq!(db.available(a).await, balance);
        assert_eq!(db.owed(a).await, owed);
    }
    db.close().await;
}

#[tokio::test]
async fn incoming_credit_at_ceiling_repays_debt_and_legacy_excess_remains_reducible() {
    let started = std::time::Instant::now();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let ledger = db.ledger();
    let (sender, recipient, legacy) = (id(), id(), id());
    grant(&ledger, sender, 20).await;
    grant(&ledger, recipient, MAX_BALANCE - 1).await;
    db.debt(recipient, 20, 1).await;
    ledger.transfer(id(), sender, recipient, 2).await.unwrap();
    assert_eq!(db.available(recipient).await, MAX_BALANCE - 1);
    assert_eq!(db.owed(recipient).await, 18);
    assert_eq!(
        top_up(&db, recipient, 2).await.available_after,
        MAX_BALANCE - 1
    );
    grant(&ledger, recipient, 2).await;
    ledger
        .adjust(id(), recipient, 2, id(), "Debt repayment")
        .await
        .unwrap();
    assert_eq!(db.available(recipient).await, MAX_BALANCE - 1);
    assert_eq!(db.owed(recipient).await, 12);
    let sender_before = db.available(sender).await;
    refused(
        ledger.transfer(id(), sender, recipient, 14).await,
        Refusal::Overflow,
    );
    assert_eq!(db.available(sender).await, sender_before);
    assert_eq!(db.available(recipient).await, MAX_BALANCE - 1);
    assert_eq!(db.owed(recipient).await, 12);
    // Seed history allowed before the ceiling was introduced, without rewriting value.
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
        .bind(legacy)
        .execute(&db.pool)
        .await
        .unwrap();
    let key = id();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'adjustment',$2,$3)",
    )
    .bind(key)
    .bind(legacy)
    .bind(MAX_BALANCE + 1)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta) VALUES($1,$2,$3,$4,0)").bind(id()).bind(key).bind(legacy).bind(MAX_BALANCE + 1).execute(&db.pool).await.unwrap();
    assert_eq!(db.available(legacy).await, MAX_BALANCE + 1);
    ledger.transfer(id(), legacy, sender, 1).await.unwrap();
    assert_eq!(db.available(legacy).await, MAX_BALANCE);
    ledger
        .adjust(id(), legacy, -1, id(), "Reduce legacy balance")
        .await
        .unwrap();
    assert_eq!(db.available(legacy).await, MAX_BALANCE - 1);
    db.close().await;
    eprintln!(
        "PG incoming_credit_at_ceiling_repays_debt_and_legacy_excess_remains_reducible duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn non_rfc_v7_keys_never_write_wallet_state() {
    let started = std::time::Instant::now();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let ledger = db.ledger();
    let (sender, recipient) = (id(), id());
    grant(&ledger, sender, 20).await;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM wallet_operations")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    for variant in ["0000", "c000", "e000"] {
        let key: Uuid = format!("019a65f0-0000-7000-{variant}-000000000003")
            .parse()
            .unwrap();
        refused(
            ledger.transfer(key, sender, recipient, 2).await,
            Refusal::InvalidIdentifier,
        );
        refused(
            ledger.reserve(key, sender, 2).await,
            Refusal::InvalidIdentifier,
        );
        refused(ledger.operation(key).await, Refusal::InvalidIdentifier);
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_operations")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        before
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_reservations")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_entries")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        1
    );
    db.close().await;
    eprintln!(
        "PG non_rfc_v7_keys_never_write_wallet_state duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn reserved_offer_fill_waits_for_seller_debt() {
    let db = Database::open().await.expect("PostgreSQL required");
    let ledger = db.ledger();
    let (seller, buyer, offer, trade) = (id(), id(), id(), id());
    grant(&ledger, seller, 20).await;
    ledger.reserve_offer(offer, seller, 20, 100).await.unwrap();
    db.debt(seller, 5, 1).await;
    refused(
        ledger.settle(trade, offer, buyer, 20).await,
        Refusal::DebtOutstanding,
    );
    assert_eq!(db.available(buyer).await, 0);
    grant(&ledger, seller, 5).await;
    ledger.settle(trade, offer, buyer, 20).await.unwrap();
    assert_eq!(db.available(buyer).await, 20);
    db.close().await;
}

async fn create_account(db: &Database) -> Result<Uuid, sqlx::Error> {
    let account = id();
    sqlx::query(
        "INSERT INTO accounts (id,email,password_hash,locale) VALUES ($1,$2,'unused','en')",
    )
    .bind(account)
    .bind(format!("{account}@example.test"))
    .execute(&db.pool)
    .await?;
    Ok(account)
}

async fn install_outgoing_clock(pool: &PgPool) -> Result<time::OffsetDateTime, sqlx::Error> {
    use time::OffsetDateTime;

    let now: OffsetDateTime = sqlx::query_scalar("SELECT pg_catalog.clock_timestamp()")
        .fetch_one(pool)
        .await?;
    sqlx::raw_sql(
        "CREATE TABLE wallet_fixture_clock (instant timestamptz NOT NULL);
         CREATE FUNCTION clock_timestamp() RETURNS timestamptz LANGUAGE SQL VOLATILE
         AS 'SELECT instant FROM wallet_fixture_clock';",
    )
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO wallet_fixture_clock VALUES ($1)")
        .bind(now)
        .execute(pool)
        .await?;
    Ok(now)
}

#[tokio::test]
async fn outgoing_guard_holds_after_credential_changes() -> Result<(), Box<dyn std::error::Error>> {
    use time::Duration;

    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let ledger = db.ledger();
    let now = install_outgoing_clock(&db.pool).await?;
    let events = [
        "INSERT INTO audit_log (actor,action,target,before,after,request_id,created_at)
            VALUES ($1,'identity.password_reset_completed','password-reset','{}','{}',uuidv7(),$2)",
        "INSERT INTO audit_log (action,target,before,after,request_id,created_at)
            VALUES ('players.account.edited',$1::uuid::text,'null',jsonb_build_object('field','email'),uuidv7(),$2)",
        "INSERT INTO account_email_changes (account_id,kind,old_email,new_email,confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until,applied_at)
            VALUES ($1,'primary','old@example.test','new@example.test',sha256(uuid_send($1)),sha256(uuid_send(uuidv7())),true,$2,$2,$2,$2)",
        "INSERT INTO audit_log (actor,action,target,before,after,request_id,created_at)
            VALUES ($1,'mfa.disabled_by_recovery','mfa','{}','{}',uuidv7(),$2)",
        "INSERT INTO account_recovery_key_events (account_id,kind,created_at) VALUES ($1,'used',$2)",
    ];
    let recipient = create_account(&db).await?;
    let actor = create_account(&db).await?;
    let mut accounts = Vec::new();
    for event in events {
        let account = create_account(&db).await?;
        accounts.push(account);
        ledger.adjust(id(), account, 50, actor, "Funds").await?;
        sqlx::query(sqlx::AssertSqlSafe(event))
            .bind(account)
            .bind(now)
            .execute(&db.pool)
            .await?;
        let expected = Refusal::SensitiveHold {
            until: now + Duration::hours(24),
        };
        refused(
            ledger.transfer(id(), account, recipient, 10).await,
            expected,
        );
        refused(ledger.reserve_offer(id(), account, 10, 100).await, expected);
        assert_eq!(db.available(account).await, 50);
    }
    let normal = create_account(&db).await?;
    ledger.adjust(id(), normal, 50, actor, "Funds").await?;
    for event in [
        "INSERT INTO credential_security_events(account_id,kind) VALUES ($1,'password_changed')",
        "INSERT INTO audit_log (actor,action,target,before,after,request_id)
            VALUES ($1,'mfa.enrolled','mfa','{}','{}',uuidv7())",
        "INSERT INTO account_recovery_key_events (account_id,kind) VALUES ($1,'generated')",
        "INSERT INTO account_email_changes (account_id,kind,old_email,new_email,confirmation_hash,revert_hash,
            immediate,apply_after,expires_at,revert_until,applied_at,reverted_at)
         SELECT $1,'backup','old@example.test','backup@example.test',sha256(uuid_send($1)),
            sha256(uuid_send(uuidv7())),true,instant,instant,instant,instant,instant FROM wallet_fixture_clock",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(event))
            .bind(normal)
            .execute(&db.pool)
            .await?;
        ledger.transfer(id(), normal, recipient, 10).await?;
    }
    let account = accounts[0];
    let mut tx = db.pool.begin().await?;
    let reviewed = recovery_events_in(&mut tx, account).await?;
    lift_recovery_hold_in(
        &mut tx,
        id(),
        account,
        actor,
        "Reviewed account change",
        &reviewed,
    )
    .await?;
    tx.commit().await?;
    ledger.transfer(id(), account, recipient, 10).await?;
    // A later commit starts a fresh hold even if its transaction began before
    // staff lifted the preceding hold.
    sqlx::query(sqlx::AssertSqlSafe(events[0]))
        .bind(account)
        .bind(now - Duration::seconds(1))
        .execute(&db.pool)
        .await?;
    refused(
        ledger.transfer(id(), account, recipient, 10).await,
        Refusal::SensitiveHold {
            until: now + Duration::hours(24) - Duration::seconds(1),
        },
    );
    sqlx::query("UPDATE wallet_fixture_clock SET instant=$1")
        .bind(now + Duration::hours(24) + Duration::seconds(1))
        .execute(&db.pool)
        .await?;
    for account in accounts {
        ledger.transfer(id(), account, recipient, 10).await?;
        ledger.reserve_offer(id(), account, 10, 100).await?;
    }
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn browser_transfer_combines_maturity_and_recovery_under_the_wallet_lock()
-> Result<(), Box<dyn std::error::Error>> {
    use time::Duration;

    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let ledger = db.ledger().with_coin_maturity(true);
    let sender = create_account(&db).await?;
    let recipient = create_account(&db).await?;
    let now = install_outgoing_clock(&db.pool).await?;
    let recovery_until = now + Duration::hours(24);
    let near = now + Duration::hours(3);
    let far = now + Duration::hours(25);
    ledger.adjust(id(), sender, 10, recipient, "Funds").await?;
    for (amount, matures_at) in [(20, near), (30, far)] {
        let credit = id();
        ledger
            .adjust(credit, sender, amount, recipient, "Test lot")
            .await?;
        sqlx::query(
            "INSERT INTO wallet_purchase_lots(purchase_id,account_id,credit_operation_id,provider,
                    capture_id,method_code,sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
             VALUES($1,$2,$1,'test',$1::uuid::text,'test:sandbox',true,
                    $3::timestamptz-interval '30 days',$3,30,'test',$4,$4)",
        )
        .bind(credit)
        .bind(sender)
        .bind(matures_at)
        .bind(amount)
        .execute(&db.pool)
        .await?;
    }
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id,created_at)
         VALUES ($1,'identity.password_reset_completed','password-reset','null','null',uuidv7(),$2)",
    )
    .bind(sender)
    .bind(now)
    .execute(&db.pool)
    .await?;

    for (amount, refusal) in [
        (0, Refusal::InvalidAmount),
        (
            10,
            Refusal::SensitiveHold {
                until: recovery_until,
            },
        ),
        (
            30,
            Refusal::CoinsPendingMaturity {
                transferable: 10,
                eligible_at: recovery_until,
            },
        ),
        (
            31,
            Refusal::CoinsPendingMaturity {
                transferable: 10,
                eligible_at: far,
            },
        ),
        (61, Refusal::InsufficientFunds),
    ] {
        refused(
            ledger
                .browser_transfer(id(), sender, recipient, amount)
                .await,
            refusal,
        );
    }
    let operation = id();
    sqlx::query("UPDATE wallet_fixture_clock SET instant=$1")
        .bind(recovery_until)
        .execute(&db.pool)
        .await?;
    refused(
        ledger
            .browser_transfer(operation, sender, recipient, 31)
            .await,
        Refusal::CoinsPendingMaturity {
            transferable: 30,
            eligible_at: far,
        },
    );
    assert_eq!(db.available(sender).await, 60);
    assert_eq!(db.available(recipient).await, 0);

    sqlx::query("UPDATE wallet_fixture_clock SET instant=$1")
        .bind(far)
        .execute(&db.pool)
        .await?;
    let first = ledger
        .browser_transfer(operation, sender, recipient, 31)
        .await?;
    db.debt(sender, 5, 0).await;
    refused(
        ledger.browser_transfer(id(), sender, recipient, 1).await,
        Refusal::DebtOutstanding,
    );
    let replay = ledger
        .browser_transfer(operation, sender, recipient, 31)
        .await?;
    assert!(replay.replayed);
    assert_eq!(replay.available_after, first.available_after);
    assert_eq!(replay.occurred_at, first.occurred_at);
    assert_eq!(db.available(recipient).await, 31);
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_credential_holds_keep_their_write_time_deadlines()
-> Result<(), Box<dyn std::error::Error>> {
    const CHILD: &str = "PORTAL_TEST_CREDENTIAL_HOLD_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "postgres_credential_holds_keep_their_write_time_deadlines",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_WALLET_SENSITIVE_HOLD_HOURS", "1")
            .output()?;
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return Ok(());
    }

    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let ledger = db.ledger();
    let sender = create_account(&db).await?;
    let recipient = create_account(&db).await?;
    ledger.adjust(id(), sender, 50, recipient, "Funds").await?;

    let mut write = db.pool.begin().await?;
    sqlx::query("SELECT set_config('oteryn.wallet_sensitive_hold_hours','24',true)")
        .execute(&mut *write)
        .await?;
    sqlx::query("UPDATE accounts SET native_security_generation=2 WHERE id=$1")
        .bind(sender)
        .execute(&mut *write)
        .await?;
    let changed_at: time::OffsetDateTime = sqlx::query_scalar(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id,created_at)
         VALUES ($1,'identity.password_reset_completed','password-reset','{}','{}',
                 uuidv7(),now()-interval '2 hours') RETURNING created_at",
    )
    .bind(sender)
    .fetch_one(&mut *write)
    .await?;
    write.commit().await?;

    let until = changed_at + time::Duration::hours(24);
    refused(
        ledger.browser_transfer(id(), sender, recipient, 10).await,
        Refusal::SensitiveHold { until },
    );
    let mut view = db.pool.begin().await?;
    let snapshot = admin_view::read_in(&mut view, sender, None)
        .await?
        .ok_or("Wallet snapshot")?;
    assert!(snapshot.recovery_hold_active);
    assert_eq!(snapshot.recovery_hold_until, Some(until));
    let reviewed = recovery_events_in(&mut view, sender).await?;
    assert_eq!(reviewed.len(), 1);
    view.commit().await?;

    let mut write = db.pool.begin().await?;
    sqlx::query("SELECT set_config('oteryn.wallet_sensitive_hold_hours','0',true)")
        .execute(&mut *write)
        .await?;
    sqlx::query("UPDATE accounts SET native_security_generation=3 WHERE id=$1")
        .bind(sender)
        .execute(&mut *write)
        .await?;
    sqlx::query("INSERT INTO account_recovery_key_events(account_id,kind) VALUES ($1,'used')")
        .bind(sender)
        .execute(&mut *write)
        .await?;
    write.commit().await?;
    let generations: Vec<(i64, Option<time::OffsetDateTime>)> = sqlx::query_as(
        "SELECT security_generation,hold_until FROM wallet_credential_changes
         WHERE account_id=$1 ORDER BY security_generation",
    )
    .bind(sender)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(generations, [(2, Some(until)), (3, None)]);
    refused(
        ledger.browser_transfer(id(), sender, recipient, 10).await,
        Refusal::SensitiveHold { until },
    );
    let lift_request = id();
    for _ in 0..2 {
        let mut lift = db.pool.begin().await?;
        lift_recovery_hold_in(
            &mut lift,
            lift_request,
            sender,
            recipient,
            "Reviewed reset",
            &reviewed,
        )
        .await?;
        lift.commit().await?;
    }
    ledger.browser_transfer(id(), sender, recipient, 10).await?;
    assert_eq!(db.available(sender).await, 40);
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='wallet.recovery_hold_lifted'",
    )
    .bind(lift_request)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(audits, 1);
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_mfa_removal_keeps_its_deadline_across_concurrent_review_replays()
-> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let ledger = db.ledger();
    let account = create_account(&db).await?;
    let actor = create_account(&db).await?;
    ledger.adjust(id(), account, 50, actor, "Funds").await?;
    sqlx::query(
        "INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES ($1,'test',true)",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    let first: String = sqlx::query_scalar(
        "INSERT INTO account_recovery_key_events(account_id,kind) VALUES ($1,'used')
         RETURNING 'recovery-key:' || id",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;

    // Identity writes the audit before removing the factor. Staff see only
    // committed keys, even when the removal commits before the lift.
    let mut removal = db.pool.begin().await?;
    sqlx::query("SELECT set_config('oteryn.wallet_sensitive_hold_hours','6',true)")
        .execute(&mut *removal)
        .await?;
    let (later, changed): (String, time::OffsetDateTime) = sqlx::query_as(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
         VALUES ($1,'mfa.removed','mfa','{}','{}',uuidv7()) RETURNING 'audit:' || id,created_at",
    )
    .bind(account)
    .fetch_one(&mut *removal)
    .await?;
    sqlx::query("DELETE FROM account_mfa_totp WHERE account_id=$1")
        .bind(account)
        .execute(&mut *removal)
        .await?;
    let mut view = db.pool.begin().await?;
    let reviewed = recovery_events_in(&mut view, account).await?;
    assert_eq!(reviewed, [first]);
    view.commit().await?;
    removal.commit().await?;

    // Replaying restored evidence under the default policy keeps the six-hour deadline.
    sqlx::query("SELECT wallet_record_credential_hold($1,$2,$3)")
        .bind(account)
        .bind(&later)
        .bind(changed)
        .execute(&db.pool)
        .await?;
    let current: bool = sqlx::query_scalar(
        "SELECT security_generation=native_security_generation FROM wallet_credential_changes c
         JOIN accounts a ON a.id=c.account_id WHERE c.account_id=$1 AND event_key=$2",
    )
    .bind(account)
    .bind(&later)
    .fetch_one(&db.pool)
    .await?;
    assert!(current);

    let request = id();
    let lift = async |reason: &str| -> Result<(), Error> {
        let mut tx = db.pool.begin().await?;
        lift_recovery_hold_in(&mut tx, request, account, actor, reason, &reviewed).await?;
        tx.commit().await?;
        Ok(())
    };
    refused(lift("  ").await, Refusal::InvalidReason);
    tokio::try_join!(lift("Reviewed"), lift("Reviewed"))?;
    let audit: Vec<(Vec<String>, Vec<String>)> = sqlx::query_as(
        "SELECT ARRAY(SELECT jsonb_array_elements_text(after->'reviewed_event_keys')),
                ARRAY(SELECT jsonb_array_elements_text(after->'lifted_event_keys'))
         FROM audit_log WHERE request_id=$1 AND action='wallet.recovery_hold_lifted'",
    )
    .bind(request)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(audit, [(reviewed.clone(), reviewed.clone())]);
    refused(
        ledger.browser_transfer(id(), account, actor, 10).await,
        Refusal::SensitiveHold {
            until: changed + time::Duration::hours(6),
        },
    );
    let mut tx = db.pool.begin().await?;
    let remaining = recovery_events_in(&mut tx, account).await?;
    assert_eq!(remaining, [later]);
    lift_recovery_hold_in(
        &mut tx,
        id(),
        account,
        actor,
        "Reviewed removal",
        &remaining,
    )
    .await?;
    tx.commit().await?;
    ledger.browser_transfer(id(), account, actor, 10).await?;
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_credential_hold_migration_preserves_existing_events_and_lifts()
-> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open_at(Some(20261201060000))
        .await
        .ok_or("PostgreSQL required")?;
    let account = create_account(&db).await?;
    let removal: time::OffsetDateTime = sqlx::query_scalar(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id,created_at)
         VALUES ($1,'mfa.removed','mfa','{}','{}',uuidv7(),now()-interval '2 days')
         RETURNING created_at",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    let prior_lift: String = sqlx::query_scalar(
        "INSERT INTO account_recovery_key_events(account_id,kind) VALUES ($1,'used')
         RETURNING 'recovery-key:' || id",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    sqlx::query("INSERT INTO wallet_lifted_credential_events VALUES ($1,$2)")
        .bind(account)
        .bind(&prior_lift)
        .execute(&db.pool)
        .await?;
    let changed: time::OffsetDateTime = sqlx::query_scalar(
        "INSERT INTO account_recovery_key_events(account_id,kind,created_at)
         VALUES ($1,'used',now()-interval '1 hour') RETURNING created_at",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;

    // The legacy view treats both backup timestamps as credential events.
    // Seed them before the durable hold backfill, as on an upgraded database.
    let backup: Uuid = sqlx::query_scalar(
        "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,
            revert_hash,immediate,apply_after,expires_at,revert_until,applied_at,reverted_at)
         VALUES ($1,'backup','old@example.test','backup@example.test',$2,$3,true,
            now(),now()+interval '1 day',now()+interval '2 days',now(),now())
         RETURNING id",
    )
    .bind(account)
    .bind(vec![4u8; 32])
    .bind(vec![5u8; 32])
    .fetch_one(&db.pool)
    .await?;
    let backup_events = [
        format!("email-applied:{backup}"),
        format!("email-reverted:{backup}"),
    ];
    let legacy: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wallet_credential_changes WHERE account_id=$1 AND event_key=ANY($2)",
    )
    .bind(account)
    .bind(&backup_events[..])
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(legacy, 2);

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let upgrade = Database::pool(&url, &db.schema, 1, false).await;
    let mut migrator = upgrade.acquire().await?;
    sqlx::query("SELECT set_config('oteryn.wallet_sensitive_hold_hours','12',false)")
        .execute(&mut *migrator)
        .await?;
    let result = oteryn_db::MIGRATOR.run_on(migrator).await;
    upgrade.close().await;
    result?;

    let historical: (Option<i64>, time::OffsetDateTime) = sqlx::query_as(
        "SELECT security_generation,hold_until FROM wallet_credential_changes
         WHERE account_id=$1 AND event_key LIKE 'audit:%' AND changed_at=$2",
    )
    .bind(account)
    .bind(removal)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(historical, (None, removal + time::Duration::hours(12)));

    let stale: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wallet_credential_holds WHERE account_id=$1 AND event_key=ANY($2)",
    )
    .bind(account)
    .bind(&backup_events[..])
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(stale, 0);

    let mut view = db.pool.begin().await?;
    let snapshot = admin_view::read_in(&mut view, account, None)
        .await?
        .ok_or("Wallet snapshot")?;
    assert_eq!(
        snapshot.recovery_hold_until,
        Some(changed + time::Duration::hours(12))
    );
    let review = recovery_events_in(&mut view, account).await?;
    assert_eq!(review.len(), 1);
    assert_ne!(review[0], prior_lift);
    let generation: Option<i64> =
        sqlx::query_scalar("SELECT security_generation FROM wallet_credential_changes WHERE event_key=$1 AND account_id=$2")
            .bind(&review[0])
            .bind(account)
            .fetch_one(&mut *view)
            .await?;
    assert_eq!(generation, None);
    view.commit().await?;
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn outgoing_guard_with_zero_hours_keeps_freeze() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("OTERYN_WALLET_SENSITIVE_HOLD_HOURS").as_deref() != Ok("0") {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "outgoing_guard_with_zero_hours_keeps_freeze"])
            .env("OTERYN_WALLET_SENSITIVE_HOLD_HOURS", "0")
            .output()?;
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return Ok(());
    }
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let ledger = db.ledger();
    let (payer, recipient, actor) = (
        create_account(&db).await?,
        create_account(&db).await?,
        create_account(&db).await?,
    );
    ledger.adjust(id(), payer, 50, actor, "Funds").await?;
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
        VALUES ($1,'identity.password_reset_completed','password-reset','{}','{}',uuidv7())",
    )
    .bind(payer)
    .execute(&db.pool)
    .await?;
    ledger.transfer(id(), payer, recipient, 10).await?;
    let mut tx = db.pool.begin().await?;
    freeze_outgoing_in(
        &mut tx,
        id(),
        payer,
        actor,
        "review",
        "Reviewed account change",
    )
    .await?;
    tx.commit().await?;
    refused(
        ledger.transfer(id(), payer, recipient, 10).await,
        Refusal::OutgoingFrozen,
    );
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn outgoing_freeze_blocks_transfers_and_market_until_unfrozen()
-> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let ledger = db.ledger();
    let (payer, other, actor) = (
        create_account(&db).await?,
        create_account(&db).await?,
        create_account(&db).await?,
    );
    ledger.adjust(id(), payer, 50, actor, "Funds").await?;
    ledger.adjust(id(), other, 50, actor, "Funds").await?;
    let offer = id();
    ledger.reserve_offer(offer, payer, 5, 100).await?;
    let mut tx = db.pool.begin().await?;
    freeze_outgoing_in(
        &mut tx,
        id(),
        payer,
        actor,
        "review",
        "Reviewed account change",
    )
    .await?;
    tx.commit().await?;
    refused(
        ledger.transfer(id(), payer, other, 10).await,
        Refusal::OutgoingFrozen,
    );
    refused(
        ledger.reserve_offer(id(), payer, 5, 100).await,
        Refusal::OutgoingFrozen,
    );
    refused(
        ledger.settle(id(), offer, other, 5).await,
        Refusal::OutgoingFrozen,
    );
    ledger.transfer(id(), other, payer, 10).await?;
    assert_eq!(db.available(payer).await, 55);
    let mut tx = db.pool.begin().await?;
    unfreeze_outgoing_in(&mut tx, id(), payer, actor, "Account review completed").await?;
    tx.commit().await?;
    ledger.transfer(id(), payer, other, 10).await?;
    ledger.reserve_offer(id(), payer, 5, 100).await?;
    ledger.settle(id(), offer, other, 5).await?;
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn transfer_reversal_replays_and_settles_shortfall() -> Result<(), Box<dyn std::error::Error>>
{
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let ledger = db.ledger();
    let actor = create_account(&db).await?;
    for spent in [0, 30, 50] {
        let (sender, recipient, other) = (id(), id(), id());
        ledger.adjust(id(), sender, 50, actor, "Funds").await?;
        let transfer = id();
        ledger.transfer(transfer, sender, recipient, 50).await?;
        if spent > 0 {
            ledger.transfer(id(), recipient, other, spent).await?;
        }
        let reversal = id();
        for expected_replay in [false, true] {
            let mut tx = db.pool.begin().await?;
            let receipt =
                reverse_transfer_in(&mut tx, reversal, transfer, actor, "Transfer review").await?;
            assert_eq!(receipt.replayed, expected_replay);
            assert_eq!(receipt.available_after, 50);
            tx.commit().await?;
        }
        let mut tx = db.pool.begin().await?;
        refused(
            reverse_transfer_in(&mut tx, id(), transfer, actor, "Transfer review").await,
            Refusal::IdempotencyConflict,
        );
        tx.rollback().await?;
        assert_eq!(db.available(sender).await, 50);
        assert_eq!(db.available(recipient).await, 0);
        assert_eq!(db.owed(recipient).await, spent);
        if spent > 0 {
            refused(
                ledger.transfer(id(), recipient, other, 1).await,
                Refusal::DebtOutstanding,
            );
            ledger.transfer(id(), sender, recipient, spent).await?;
            assert_eq!(db.owed(recipient).await, 0);
            assert_eq!(db.available(recipient).await, 0);
        }
        let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE actor=$1 AND request_id=$2 AND action='wallet.transfer_reversed' AND after->>'reason'='Transfer review'")
            .bind(actor).bind(reversal).fetch_one(&db.pool).await?;
        assert_eq!(audits, 1);
    }
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn outgoing_actions_preserve_the_other_guard() -> Result<(), Box<dyn std::error::Error>> {
    use time::Duration;

    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let now = install_outgoing_clock(&db.pool).await?;
    let until = now + Duration::hours(24);
    let ledger = db.ledger();
    let recipient = create_account(&db).await?;
    let actor = create_account(&db).await?;
    let lift_first = create_account(&db).await?;
    let unfreeze_first = create_account(&db).await?;
    for account in [lift_first, unfreeze_first] {
        ledger.adjust(id(), account, 50, actor, "Funds").await?;
        sqlx::query(
            "INSERT INTO account_recovery_key_events(account_id,kind,created_at)
             VALUES ($1,'used',$2)",
        )
        .bind(account)
        .bind(now)
        .execute(&db.pool)
        .await?;
        let mut tx = db.pool.begin().await?;
        freeze_outgoing_in(&mut tx, id(), account, actor, "review", "Account review").await?;
        tx.commit().await?;
    }

    let mut tx = db.pool.begin().await?;
    let reviewed = recovery_events_in(&mut tx, lift_first).await?;
    lift_recovery_hold_in(
        &mut tx,
        id(),
        lift_first,
        actor,
        "Recovery review complete",
        &reviewed,
    )
    .await?;
    tx.commit().await?;
    let after_lift = ledger.transfer(id(), lift_first, recipient, 10).await;

    let mut tx = db.pool.begin().await?;
    unfreeze_outgoing_in(
        &mut tx,
        id(),
        unfreeze_first,
        actor,
        "Wallet review complete",
    )
    .await?;
    tx.commit().await?;
    let after_unfreeze = ledger.transfer(id(), unfreeze_first, recipient, 10).await;

    assert!(
        matches!(after_lift, Err(Error::Refused(Refusal::OutgoingFrozen)))
            && matches!(after_unfreeze, Err(Error::Refused(Refusal::SensitiveHold { until: end })) if end == until),
        "after lift: {after_lift:?}, after unfreeze: {after_unfreeze:?}",
    );

    let mut tx = db.pool.begin().await?;
    unfreeze_outgoing_in(&mut tx, id(), lift_first, actor, "Wallet review complete").await?;
    tx.commit().await?;
    ledger.transfer(id(), lift_first, recipient, 10).await?;

    sqlx::query("UPDATE wallet_fixture_clock SET instant=$1")
        .bind(until)
        .execute(&db.pool)
        .await?;
    ledger.transfer(id(), unfreeze_first, recipient, 10).await?;
    db.close().await;
    Ok(())
}

async fn own_use_debit(db: &Database, account: Uuid) -> Result<(), Error> {
    let operation = id();
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
         VALUES($1,'adjustment',$2,-5,$1,'own-use')",
    )
    .bind(operation)
    .bind(account)
    .execute(&mut *tx)
    .await
    .unwrap();
    debit_own_use_in(&mut tx, operation, account, 5).await?;
    tx.commit().await.unwrap();
    Ok(())
}

#[tokio::test]
async fn own_use_debit_refuses_debt_purchase_hold_and_freeze()
-> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let ledger = db.ledger();
    let actor = create_account(&db).await?;
    let [payer, indebted, held] = [
        create_account(&db).await?,
        create_account(&db).await?,
        create_account(&db).await?,
    ];
    for account in [payer, indebted, held] {
        ledger.adjust(id(), account, 50, actor, "Funds").await?;
    }
    own_use_debit(&db, payer).await?;
    assert_eq!(db.available(payer).await, 45);

    let reversal = db.debt(indebted, 10, 0).await;
    refused(own_use_debit(&db, indebted).await, Refusal::DebtOutstanding);
    sqlx::query(
        "INSERT INTO coin_purchase_holds(account_id,order_id,reason)
         SELECT $1,order_id,'reversal_insufficient_balance'
         FROM coin_purchase_reversals WHERE id=$2",
    )
    .bind(held)
    .bind(reversal)
    .execute(&db.pool)
    .await?;
    refused(own_use_debit(&db, held).await, Refusal::DebtOutstanding);

    let mut tx = db.pool.begin().await?;
    freeze_outgoing_in(
        &mut tx,
        id(),
        payer,
        actor,
        "review",
        "Reviewed account change",
    )
    .await?;
    tx.commit().await?;
    refused(own_use_debit(&db, payer).await, Refusal::OutgoingFrozen);
    assert_eq!(db.available(payer).await, 45);
    assert_eq!(db.available(held).await, 50);
    db.close().await;
    Ok(())
}
