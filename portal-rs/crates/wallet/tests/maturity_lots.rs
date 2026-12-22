use oteryn_wallet::{
    AccountState, AccountStateReader, AdjustmentAudit, AdjustmentKind, AuditHook, Error, Ledger,
    MAX_BALANCE, PurchaseCapture, PurchaseLot, PurchasePolicy, Receipt, Refusal,
    TransferBlockCheck, TransferPermission, WalletFlags, outstanding_debt,
    purchase_maturity_receipt_in, refund_store_service_in, release_store_service_in,
    reserve_store_service_in,
};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, postgres::PgPoolOptions};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Clone)]
struct TestHost;

impl AccountStateReader for TestHost {
    async fn state(&self, _: &mut PgConnection, _: Uuid) -> AccountState {
        AccountState::Active
    }
}

impl TransferBlockCheck for TestHost {
    async fn permission(&self, _: &mut PgConnection, _: Uuid) -> TransferPermission {
        TransferPermission::Allowed
    }
}

impl AuditHook for TestHost {
    async fn adjustment(&self, db: &mut PgConnection, event: &AdjustmentAudit) -> bool {
        sqlx::query("INSERT INTO test_audit VALUES ($1)")
            .bind(event.operation_id)
            .execute(db)
            .await
            .is_ok()
    }
}

struct Fixture {
    admin: PgPool,
    pool: PgPool,
    schema: String,
    ledger: Ledger<TestHost, TestHost, TestHost>,
    payer: Uuid,
    capture_time: OffsetDateTime,
}

impl Fixture {
    async fn open() -> TestResult<Self> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let admin = PgPool::connect(&url).await?;
        let schema = format!("wallet_lots_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        // The generated schema shadows only the database clock for these connections.
        let search_path = format!("SET search_path TO {schema}, pg_catalog");
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |db, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(search_path)).execute(db).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        let capture_time = time::Date::from_calendar_date(2026, time::Month::November, 29)?
            .midnight()
            .assume_utc();
        sqlx::raw_sql(
            "CREATE TABLE test_audit (operation_id uuid PRIMARY KEY);
             CREATE TABLE test_clock (ts timestamptz NOT NULL);
             CREATE FUNCTION clock_timestamp() RETURNS timestamptz LANGUAGE sql VOLATILE
             AS 'SELECT ts FROM test_clock';",
        )
        .execute(&pool)
        .await?;
        sqlx::query("INSERT INTO test_clock VALUES ($1)")
            .bind(capture_time)
            .execute(&pool)
            .await?;
        let ledger = Ledger::new(
            pool.clone(),
            WalletFlags { enabled: true },
            TestHost,
            TestHost,
            TestHost,
        )
        .with_coin_wire_v2_required(false)
        .with_coin_maturity(true);
        Ok(Self {
            admin,
            pool,
            schema,
            ledger,
            payer: Uuid::now_v7(),
            capture_time,
        })
    }

    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }

    async fn account(&self) -> TestResult {
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale,created_at)
             VALUES($1,$2,'x','active','en',now())",
        )
        .bind(self.payer)
        .bind(format!("{}@example.test", self.payer))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn set_clock(&self, time: OffsetDateTime) -> TestResult {
        sqlx::query("UPDATE test_clock SET ts = $1")
            .bind(time)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn credit(
        &self,
        purchase_id: Uuid,
        purchased_at: OffsetDateTime,
        coins: i64,
        method: (&str, i16),
        trusted_at_quote: bool,
    ) -> TestResult<Uuid> {
        let key = Uuid::now_v7();
        let capture_id = purchase_id.to_string();
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES ($1) ON CONFLICT DO NOTHING")
            .bind(self.payer)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id = $1 FOR UPDATE")
            .bind(self.payer)
            .fetch_one(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
             VALUES ($1,$2,'test',$3,300,'EUR','succeeded')",
        )
        .bind(key)
        .bind(self.payer)
        .bind(&capture_id)
        .execute(&mut *tx)
        .await?;
        let lot = PurchaseLot::decide_in(
            &mut tx,
            self.payer,
            PurchaseCapture {
                purchase_id,
                provider: "test",
                capture_id: &capture_id,
                method_code: method.0,
                purchased_at,
                sandbox: false,
            },
            PurchasePolicy {
                revision: "wallet-acceptance",
                hold_days: method.1,
                trust_age_days: 90,
                trust_purchases: 3,
                trusted_at_quote,
                method_allows_trust: true,
            },
        )
        .await?;
        self.ledger
            .clone()
            .with_adjustment_kind(AdjustmentKind::TopUp)
            .adjust_in(
                &mut tx,
                key,
                self.payer,
                coins,
                self.payer,
                &format!("wallet-top-up:{key}"),
            )
            .await?;
        lot.record_in(&mut tx, key).await?;
        tx.commit().await?;
        Ok(key)
    }

    async fn split(&self, account: Uuid) -> TestResult<(i64, i64, i64)> {
        let balance = self.ledger.maturity_balance(account).await?;
        assert!((0..=balance.available).contains(&balance.pending));
        assert_eq!(balance.pending + balance.transferable, balance.available);
        Ok((balance.pending, balance.transferable, balance.reserved))
    }

    async fn allocations(&self, operation: Uuid) -> TestResult<Vec<(Option<Uuid>, i64, bool)>> {
        Ok(sqlx::query_as(
            "SELECT purchase_id, coins, was_pending
             FROM wallet_lot_allocations WHERE operation_id = $1 ORDER BY position",
        )
        .bind(operation)
        .fetch_all(&self.pool)
        .await?)
    }
}

const CARD: (&str, i16) = ("test:card", 30);
const BOLETO: (&str, i16) = ("test:boleto", 180);

#[tokio::test]
async fn equal_maturity_and_purchase_time_break_ties_by_purchase_id_after_release() -> TestResult {
    let db = Fixture::open().await?;
    let mut purchase_ids = [Uuid::now_v7(), Uuid::now_v7()];
    purchase_ids.sort_unstable();
    let [lower, higher] = purchase_ids;
    assert!(lower < higher);
    // Commit higher first so purchase ID and credit operation order disagree.
    db.credit(higher, db.capture_time, 100, CARD, false).await?;
    assert_eq!(db.split(db.payer).await?, (100, 0, 0));
    db.credit(lower, db.capture_time, 100, CARD, false).await?;
    assert_eq!(db.split(db.payer).await?, (200, 0, 0));

    db.set_clock(db.capture_time + Duration::days(30) + Duration::microseconds(1))
        .await?;
    assert_eq!(db.split(db.payer).await?, (0, 200, 0));
    let first = Uuid::now_v7();
    let reserve = db.ledger.reserve(first, db.payer, 150).await?;
    let expected = [(Some(lower), 100, false), (Some(higher), 50, false)];
    assert_eq!(db.allocations(first).await?, expected);
    assert_eq!(db.split(db.payer).await?, (0, 50, 150));

    let release_key = Uuid::now_v7();
    let release = db.ledger.release(release_key, db.payer, first).await?;
    assert_eq!(db.allocations(release_key).await?, expected);
    assert_eq!(db.split(db.payer).await?, (0, 200, 0));
    assert_eq!(
        db.ledger.release(release_key, db.payer, first).await?,
        Receipt {
            replayed: true,
            ..release
        }
    );
    assert_eq!(db.split(db.payer).await?, (0, 200, 0));

    let second = Uuid::now_v7();
    db.ledger.reserve(second, db.payer, 150).await?;
    assert_eq!(db.allocations(second).await?, expected);
    assert_eq!(db.split(db.payer).await?, (0, 50, 150));
    assert_eq!(
        db.ledger.reserve(first, db.payer, 150).await?,
        Receipt {
            replayed: true,
            ..reserve
        }
    );
    assert_eq!(db.allocations(first).await?, expected);
    assert_eq!(db.split(db.payer).await?, (0, 50, 150));
    db.close().await
}

#[tokio::test]
async fn one_purchase_becomes_transferable_at_equality_while_boleto_waits_180_days() -> TestResult {
    let db = Fixture::open().await?;
    let card = Uuid::now_v7();
    let boleto = Uuid::now_v7();
    let recipient = Uuid::now_v7();
    let at = db.capture_time + Duration::days(30);
    let boleto_at = db.capture_time + Duration::days(180);
    db.credit(card, db.capture_time, 100, CARD, false).await?;
    assert_eq!(db.split(db.payer).await?, (100, 0, 0));
    db.credit(boleto, db.capture_time, 70, BOLETO, false)
        .await?;
    let mut conn = db.pool.acquire().await?;
    let terms: (String, i16, OffsetDateTime, OffsetDateTime) = sqlx::query_as(
        "SELECT method_code, hold_days, purchased_at, matures_at
         FROM wallet_purchase_lots WHERE purchase_id = $1",
    )
    .bind(boleto)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(
        terms,
        ("test:boleto".into(), 180, db.capture_time, boleto_at)
    );
    assert_eq!(db.split(db.payer).await?, (170, 0, 0));

    let key = Uuid::now_v7();
    db.set_clock(at - Duration::microseconds(1)).await?;
    let refusal = db.ledger.transfer(key, db.payer, recipient, 100).await;
    assert!(
        matches!(refusal, Err(Error::Refused(Refusal::CoinsPendingMaturity {
            transferable: 0, eligible_at,
        })) if eligible_at == at),
        "{refusal:?}"
    );
    assert!(db.ledger.operation(key).await?.is_none());
    assert!(db.allocations(key).await?.is_empty());
    assert_eq!(db.split(db.payer).await?, (170, 0, 0));
    assert_eq!(db.split(recipient).await?, (0, 0, 0));

    db.set_clock(at).await?;
    assert_eq!(db.split(db.payer).await?, (70, 100, 0));
    let sent = db.ledger.transfer(key, db.payer, recipient, 100).await?;
    assert_eq!(db.allocations(key).await?, [(Some(card), 100, false)]);
    assert_eq!(db.split(db.payer).await?, (70, 0, 0));
    assert_eq!(db.split(recipient).await?, (0, 100, 0));

    db.set_clock(boleto_at - Duration::microseconds(1)).await?;
    assert_eq!(db.split(db.payer).await?, (70, 0, 0));
    db.set_clock(boleto_at).await?;
    assert_eq!(db.split(db.payer).await?, (0, 70, 0));
    assert_eq!(
        db.ledger.transfer(key, db.payer, recipient, 100).await?,
        Receipt {
            replayed: true,
            ..sent
        }
    );
    let snapshot = purchase_maturity_receipt_in(&mut conn, key, db.payer).await?;
    assert_eq!(
        snapshot.map(|s| (s.as_of, s.pending, s.transferable, s.reserved)),
        Some((Some(at), 70, 0, 0))
    );
    assert_eq!(db.split(db.payer).await?, (0, 70, 0));
    assert_eq!(db.split(recipient).await?, (0, 100, 0));
    drop(conn);
    db.close().await
}

#[tokio::test]
async fn trusted_purchase_is_immediately_eligible_and_keeps_its_purchase_id() -> TestResult {
    let db = Fixture::open().await?;
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,created_at)
         VALUES ($1,'wallet-lots@test.invalid','test','active','en',$2)",
    )
    .bind(db.payer)
    .bind(db.capture_time - Duration::days(90))
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES ($1,'test',true)",
    )
    .bind(db.payer)
    .execute(&db.pool)
    .await?;
    for count in 1..=3 {
        db.credit(
            Uuid::now_v7(),
            db.capture_time - Duration::days(31),
            10,
            CARD,
            false,
        )
        .await?;
        assert_eq!(db.split(db.payer).await?, (0, 10 * count, 0));
    }
    let recipient = Uuid::now_v7();
    db.ledger
        .transfer(Uuid::now_v7(), db.payer, recipient, 30)
        .await?;
    assert_eq!(db.split(db.payer).await?, (0, 0, 0));
    assert_eq!(db.split(recipient).await?, (0, 30, 0));

    let trusted = Uuid::now_v7();
    db.credit(trusted, db.capture_time, 100, CARD, true).await?;
    let terms: (i16, OffsetDateTime, i64) = sqlx::query_as(
        "SELECT hold_days, matures_at, remaining FROM wallet_purchase_lots WHERE purchase_id = $1",
    )
    .bind(trusted)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(terms, (0, db.capture_time, 100));
    assert_eq!(db.split(db.payer).await?, (0, 100, 0));

    let hold = Uuid::now_v7();
    db.ledger.reserve(hold, db.payer, 100).await?;
    assert_eq!(db.allocations(hold).await?, [(Some(trusted), 100, false)]);
    assert_eq!(db.split(db.payer).await?, (0, 0, 100));
    assert_eq!(db.split(recipient).await?, (0, 30, 0));
    db.close().await
}

#[tokio::test]
async fn concurrent_own_use_transfer_and_reserve_at_maturity_conserve_lots() -> TestResult {
    let db = Fixture::open().await?;
    let short = Uuid::now_v7();
    let long = Uuid::now_v7();
    db.credit(short, db.capture_time, 100, CARD, false).await?;
    assert_eq!(db.split(db.payer).await?, (100, 0, 0));
    db.credit(long, db.capture_time, 60, BOLETO, false).await?;
    assert_eq!(db.split(db.payer).await?, (160, 0, 0));
    db.set_clock(db.capture_time + Duration::days(30)).await?;
    assert_eq!(db.split(db.payer).await?, (60, 100, 0));

    let (spend, transfer, hold) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let recipient = Uuid::now_v7();
    let store = db
        .ledger
        .clone()
        .with_adjustment_kind(AdjustmentKind::StoreOwnUse);
    let reason = format!("store-purchase:{spend}");
    let spend_own_use = async {
        let mut tx = db.pool.begin().await?;
        store
            .adjust_in(&mut tx, spend, db.payer, -40, db.payer, &reason)
            .await?;
        tx.commit().await?;
        TestResult::Ok(())
    };
    let (spent, sent, reserved) = tokio::join!(
        spend_own_use,
        db.ledger.transfer(transfer, db.payer, recipient, 40),
        db.ledger.reserve(hold, db.payer, 40),
    );
    spent?;
    sent?;
    reserved?;
    assert_eq!(db.allocations(spend).await?, [(Some(long), 40, true)]);
    assert_eq!(db.allocations(transfer).await?, [(Some(short), 40, false)]);
    assert_eq!(db.allocations(hold).await?, [(Some(short), 40, false)]);
    assert_eq!(db.split(db.payer).await?, (20, 20, 40));
    assert_eq!(db.split(recipient).await?, (0, 40, 0));

    let refund = Uuid::now_v7();
    let mut tx = db.pool.begin().await?;
    let refunded = db
        .ledger
        .refund_in(&mut tx, refund, db.payer, spend, 40)
        .await?;
    tx.commit().await?;
    assert_eq!(db.allocations(refund).await?, [(Some(long), 40, true)]);
    assert_eq!(db.split(db.payer).await?, (60, 20, 40));
    assert_eq!(db.split(recipient).await?, (0, 40, 0));

    let capture = Uuid::now_v7();
    let captured = db.ledger.capture(capture, db.payer, hold).await?;
    assert_eq!(db.allocations(capture).await?, [(Some(short), 40, false)]);
    assert_eq!(db.split(db.payer).await?, (60, 20, 0));
    assert_eq!(db.split(recipient).await?, (0, 40, 0));
    assert_eq!(
        db.ledger.capture(capture, db.payer, hold).await?,
        Receipt {
            replayed: true,
            ..captured
        }
    );
    assert_eq!(db.split(db.payer).await?, (60, 20, 0));
    assert_eq!(db.split(recipient).await?, (0, 40, 0));

    // Replay returns the original refund snapshot after maturity and capture.
    db.set_clock(db.capture_time + Duration::days(180)).await?;
    let mut tx = db.pool.begin().await?;
    let replayed = db
        .ledger
        .refund_in(&mut tx, refund, db.payer, spend, 40)
        .await?;
    tx.commit().await?;
    assert_eq!(replayed, refunded);
    assert_eq!(db.allocations(refund).await?, [(Some(long), 40, true)]);
    assert_eq!(db.split(db.payer).await?, (0, 80, 0));
    assert_eq!(db.split(recipient).await?, (0, 40, 0));
    db.close().await
}

#[tokio::test]
async fn store_service_refund_restores_its_lots_once_and_shares_the_refund_limit() -> TestResult {
    let db = Fixture::open().await?;
    db.account().await?;
    let (short, long) = (Uuid::now_v7(), Uuid::now_v7());
    db.credit(short, db.capture_time - Duration::days(1), 100, CARD, false)
        .await?;
    db.credit(long, db.capture_time, 60, BOLETO, false).await?;
    let lots = "SELECT purchase_id,remaining,matures_at FROM wallet_purchase_lots
                ORDER BY purchase_id";
    let before: Vec<(Uuid, i64, OffsetDateTime)> = sqlx::query_as(lots).fetch_all(&db.pool).await?;
    let store = db
        .ledger
        .clone()
        .with_adjustment_kind(AdjustmentKind::StoreOwnUse);
    let (purchase, other) = (Uuid::now_v7(), Uuid::now_v7());
    for (key, amount) in [(purchase, 110), (other, 20)] {
        let mut tx = db.pool.begin().await?;
        store
            .adjust_in(
                &mut tx,
                key,
                db.payer,
                -amount,
                db.payer,
                &format!("store-purchase:{key}"),
            )
            .await?;
        tx.commit().await?;
        if key == purchase {
            assert_eq!(db.split(db.payer).await?.0, 50);
        }
    }

    // An unknown account, more than the debit and a source that is no Store
    // purchase move nothing.
    for (account, source, amount, expected) in [
        (Uuid::now_v7(), purchase, 110, Refusal::AccountDenied),
        (db.payer, purchase, 111, Refusal::InsufficientFunds),
        (db.payer, short, 10, Refusal::InsufficientFunds),
    ] {
        let mut tx = db.pool.begin().await?;
        let refused = refund_store_service_in(&mut tx, Uuid::now_v7(), account, source, amount)
            .await
            .err();
        assert!(matches!(refused, Some(Error::Refused(reason)) if reason == expected));
        tx.rollback().await?;
    }

    let entitlement = Uuid::now_v7();
    for _ in 0..2 {
        let mut tx = db.pool.begin().await?;
        refund_store_service_in(&mut tx, entitlement, db.payer, purchase, 110).await?;
        tx.commit().await?;
        assert_eq!(db.split(db.payer).await?, (140, 0, 0));
    }
    let operation: (String, i64, Uuid, String) =
        sqlx::query_as("SELECT kind,amount,reference_id,reason FROM wallet_operations WHERE id=$1")
            .bind(entitlement)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(
        operation,
        (
            "store_reversal".into(),
            110,
            purchase,
            format!("store-service-refund:{entitlement}")
        )
    );
    // The same key with another amount is a conflict, and the ordinary refund
    // of the same debit finds nothing left.
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        refund_store_service_in(&mut tx, entitlement, db.payer, purchase, 109).await,
        Err(Error::Refused(Refusal::IdempotencyConflict))
    ));
    tx.rollback().await?;
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        db.ledger
            .refund_in(&mut tx, Uuid::now_v7(), db.payer, purchase, 1)
            .await,
        Err(Error::Refused(Refusal::InsufficientFunds))
    ));
    tx.rollback().await?;

    // Both debits returned: every lot has its coins and its own maturity back.
    let mut tx = db.pool.begin().await?;
    refund_store_service_in(&mut tx, Uuid::now_v7(), db.payer, other, 20).await?;
    tx.commit().await?;
    let after: Vec<(Uuid, i64, OffsetDateTime)> = sqlx::query_as(lots).fetch_all(&db.pool).await?;
    assert_eq!(after, before);
    db.close().await
}

#[tokio::test]
async fn store_service_refund_uses_its_reserved_room_or_reports_a_full_balance() -> TestResult {
    let db = Fixture::open().await?;
    db.account().await?;
    db.credit(Uuid::now_v7(), db.capture_time, 100, CARD, false)
        .await?;
    let (purchase, reserved, unreserved) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let mut tx = db.pool.begin().await?;
    db.ledger
        .clone()
        .with_adjustment_kind(AdjustmentKind::StoreOwnUse)
        .adjust_in(
            &mut tx,
            purchase,
            db.payer,
            -100,
            db.payer,
            &format!("store-purchase:{purchase}"),
        )
        .await?;
    assert!(reserve_store_service_in(&mut tx, reserved, db.payer, 60).await?);
    tx.commit().await?;
    // Another credit cannot use the promised room.
    let fill = MAX_BALANCE - 60;
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        db.ledger
            .adjust_in(
                &mut tx,
                Uuid::now_v7(),
                db.payer,
                fill + 1,
                db.payer,
                "fill"
            )
            .await,
        Err(Error::Refused(Refusal::Overflow))
    ));
    tx.rollback().await?;
    let mut tx = db.pool.begin().await?;
    db.ledger
        .adjust_in(&mut tx, Uuid::now_v7(), db.payer, fill, db.payer, "fill")
        .await?;
    assert!(!reserve_store_service_in(&mut tx, unreserved, db.payer, 40).await?);
    tx.commit().await?;

    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        refund_store_service_in(&mut tx, unreserved, db.payer, purchase, 40).await,
        Err(Error::Refused(Refusal::Overflow))
    ));
    tx.rollback().await?;
    let mut tx = db.pool.begin().await?;
    refund_store_service_in(&mut tx, reserved, db.payer, purchase, 60).await?;
    tx.commit().await?;
    let state: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT sum(available_delta)::bigint FROM wallet_entries WHERE account_id=$1),
                (SELECT count(*) FROM wallet_incoming_capacity)",
    )
    .bind(db.payer)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(state, (MAX_BALANCE, 0));

    // An applied service gives its room back once, and only its own.
    let mut tx = db.pool.begin().await?;
    db.ledger
        .adjust_in(&mut tx, Uuid::now_v7(), db.payer, -40, db.payer, "spend")
        .await?;
    assert!(reserve_store_service_in(&mut tx, unreserved, db.payer, 40).await?);
    let mut room = Vec::new();
    for entitlement in [reserved, unreserved, unreserved] {
        release_store_service_in(&mut tx, entitlement, db.payer).await?;
        room.push(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_incoming_capacity")
                .fetch_one(&mut *tx)
                .await?,
        );
    }
    assert_eq!(room, [1, 0, 0]);
    tx.commit().await?;

    // A closed account takes no coins, whatever room it has.
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(db.payer)
        .execute(&db.pool)
        .await?;
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        refund_store_service_in(&mut tx, unreserved, db.payer, purchase, 40).await,
        Err(Error::Refused(Refusal::AccountDenied))
    ));
    tx.rollback().await?;
    db.close().await
}

#[tokio::test]
async fn store_service_refund_repays_debt_and_never_revives_a_reversed_purchase() -> TestResult {
    // The provider took the purchase back while the service was undecided. The
    // reversal is recorded with the missing coins as debt, or not recorded yet.
    for recorded in [true, false] {
        let db = Fixture::open().await?;
        db.account().await?;
        let reversed = Uuid::now_v7();
        let intent = db
            .credit(reversed, db.capture_time, 100, CARD, false)
            .await?;
        let store = db
            .ledger
            .clone()
            .with_adjustment_kind(AdjustmentKind::StoreOwnUse);
        let purchase = Uuid::now_v7();
        let mut tx = db.pool.begin().await?;
        let reason = format!("store-purchase:{purchase}");
        store
            .adjust_in(&mut tx, purchase, db.payer, -60, db.payer, &reason)
            .await?;
        tx.commit().await?;
        sqlx::query("UPDATE payment_intents SET state='chargeback' WHERE id=$1")
            .bind(intent)
            .execute(&db.pool)
            .await?;
        if recorded {
            let mut tx = db.pool.begin().await?;
            sqlx::query("SET LOCAL session_replication_role=replica")
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO coin_purchase_reversals
                     (id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome)
                 VALUES (uuidv7(),$1,$2,'chargeback','test','lost',100,0,'held')",
            )
            .bind(reversed)
            .bind(db.payer)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }
        let mut tx = db.pool.begin().await?;
        refund_store_service_in(&mut tx, Uuid::now_v7(), db.payer, purchase, 60).await?;
        let owed = outstanding_debt(&mut tx, db.payer).await?;
        tx.commit().await?;
        // Nothing becomes spendable. A recorded debt shrinks by the refund.
        assert_eq!(db.split(db.payer).await?, (40, 0, 0), "{recorded}");
        assert_eq!(owed, if recorded { 40 } else { 0 });
        let lots = "SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1";
        let remaining: i64 = sqlx::query_scalar(lots)
            .bind(reversed)
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(remaining, 40);
        db.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn reversing_a_partly_reserved_purchase_cancels_the_hold_and_claws_back_that_lot()
-> TestResult {
    let db = Fixture::open().await?;
    let target = Uuid::now_v7();
    let other = Uuid::now_v7();
    let intent = db
        .credit(
            target,
            db.capture_time - Duration::days(1),
            100,
            CARD,
            false,
        )
        .await?;
    assert_eq!(db.split(db.payer).await?, (100, 0, 0));

    let hold = Uuid::now_v7();
    let mut tx = db.pool.begin().await?;
    db.ledger.reserve_in(&mut tx, hold, db.payer, 40).await?;
    tx.commit().await?;
    assert_eq!(db.allocations(hold).await?, [(Some(target), 40, true)]);
    assert_eq!(db.split(db.payer).await?, (60, 0, 40));

    // Older pending funds cover the debit even if the implementation leaves
    // the affected hold untouched. They must survive a successful clawback.
    db.credit(other, db.capture_time - Duration::days(2), 50, CARD, false)
        .await?;
    assert_eq!(db.split(db.payer).await?, (110, 0, 40));
    let reversal = Uuid::now_v7();
    let reason = format!("coin-purchase-reversal:{reversal}");
    let mut tx = db.pool.begin().await?;
    sqlx::query("UPDATE payment_intents SET state = 'chargeback' WHERE id = $1")
        .bind(intent)
        .execute(&mut *tx)
        .await?;
    // The payment adapter calls this Wallet adjustment for a verified reversal.
    let debit = db
        .ledger
        .adjust_in(&mut tx, reversal, db.payer, -100, db.payer, &reason)
        .await?;
    tx.commit().await?;
    let after = (db.split(db.payer).await?, db.allocations(reversal).await?);

    let mut tx = db.pool.begin().await?;
    let replay = db
        .ledger
        .adjust_in(&mut tx, reversal, db.payer, -100, db.payer, &reason)
        .await?;
    let debt = outstanding_debt(&mut tx, db.payer).await?;
    tx.commit().await?;
    assert_eq!(
        replay,
        Receipt {
            replayed: true,
            ..debit
        }
    );
    assert_eq!(
        (db.split(db.payer).await?, db.allocations(reversal).await?),
        after
    );
    assert_eq!(debt, 0);
    db.close().await?;
    assert_eq!(
        after,
        ((50, 0, 0), vec![(Some(target), 100, true)]),
        "the cancellable hold must be unwound before recovering the reversed purchase",
    );
    Ok(())
}

#[tokio::test]
async fn existing_lots_still_govern_outgoing_effects_with_issuance_disabled() -> TestResult {
    let db = Fixture::open().await?;
    let purchase = Uuid::now_v7();
    let recipient = Uuid::now_v7();
    let rollback = db.ledger.clone().with_coin_maturity(false);
    db.ledger
        .adjust(Uuid::now_v7(), recipient, 5, recipient, "earned test coins")
        .await?;
    let earned_hold = Uuid::now_v7();
    db.ledger.reserve(earned_hold, recipient, 5).await?;
    let earned_release = Uuid::now_v7();
    rollback
        .release(earned_release, recipient, earned_hold)
        .await?;
    assert_eq!(db.allocations(earned_release).await?, [(None, 5, false)]);
    db.credit(purchase, db.capture_time, 100, CARD, false)
        .await?;
    let browser = rollback
        .browser_transfer(Uuid::now_v7(), db.payer, recipient, 1)
        .await;
    let gift = rollback
        .transfer(Uuid::now_v7(), db.payer, recipient, 1)
        .await;
    let market = rollback.reserve(Uuid::now_v7(), db.payer, 1).await;
    let offered = rollback
        .reserve_offer(Uuid::now_v7(), db.payer, 1, 50)
        .await;
    assert!(matches!(
        browser,
        Err(Error::Refused(Refusal::CoinsPendingMaturity { .. }))
    ));
    assert!(matches!(
        gift,
        Err(Error::Refused(Refusal::CoinsPendingMaturity { .. }))
    ));
    assert!(matches!(
        market,
        Err(Error::Refused(Refusal::CoinsPendingMaturity { .. }))
    ));
    assert!(matches!(
        offered,
        Err(Error::Refused(Refusal::CoinsPendingMaturity { .. }))
    ));
    db.set_clock(db.capture_time + Duration::days(30)).await?;
    let hold = Uuid::now_v7();
    rollback.reserve(hold, db.payer, 70).await?;
    assert_eq!(db.allocations(hold).await?, [(Some(purchase), 70, false)]);
    rollback.release(Uuid::now_v7(), db.payer, hold).await?;
    assert_eq!(db.split(db.payer).await?, (0, 100, 0));
    db.close().await
}

#[tokio::test]
async fn purchase_reversal_collects_other_immature_funds_before_a_mature_target() -> TestResult {
    let db = Fixture::open().await?;
    let target = Uuid::now_v7();
    let other = Uuid::now_v7();
    let intent = db
        .credit(
            target,
            db.capture_time - Duration::days(30),
            100,
            CARD,
            false,
        )
        .await?;
    db.credit(other, db.capture_time, 75, CARD, false).await?;
    let key = Uuid::now_v7();
    let mut tx = db.pool.begin().await?;
    sqlx::query("UPDATE payment_intents SET state='chargeback' WHERE id=$1")
        .bind(intent)
        .execute(&mut *tx)
        .await?;
    db.ledger
        .adjust_in(
            &mut tx,
            key,
            db.payer,
            -100,
            db.payer,
            &format!("coin-purchase-reversal:{key}"),
        )
        .await?;
    tx.commit().await?;
    assert_eq!(
        db.allocations(key).await?,
        [(Some(other), 75, true), (Some(target), 25, false)]
    );
    assert_eq!(db.split(db.payer).await?, (0, 75, 0));
    db.close().await
}
