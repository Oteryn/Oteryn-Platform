use super::*;

#[tokio::test]
async fn maturity_migration_tracks_purchase_lots_and_allocations() {
    let Some(db) = Database::open().await else {
        return;
    };
    let tables: (bool, bool) = sqlx::query_as(
        "SELECT to_regclass('wallet_purchase_lots') IS NOT NULL,
                to_regclass('wallet_lot_allocations') IS NOT NULL",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    db.close().await;
    assert_eq!(tables, (true, true));
}

async fn maturity_db() -> Option<Database> {
    let db = Database::open_with_clock(None, true).await?;
    // Shadow only this schema's database clock, so a real transfer can run
    // at the exact microsecond of maturity without sleeping or racing a timer.
    sqlx::raw_sql(
        "CREATE TABLE test_maturity_clock (ts timestamptz NOT NULL);
         INSERT INTO test_maturity_clock VALUES ('2026-11-29T00:00:00Z');
         CREATE FUNCTION clock_timestamp() RETURNS timestamptz LANGUAGE sql VOLATILE
         AS 'SELECT ts FROM test_maturity_clock';",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    Some(db)
}

async fn maturity_clock(db: &Database) -> time::OffsetDateTime {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn seed_purchase(
    db: &Database,
    ledger: &TestLedger,
    account: Uuid,
    amount: i64,
    capture: PurchaseCapture<'_>,
    policy: PurchasePolicy<'_>,
) -> Uuid {
    let key = id();
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(account)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(account)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES ($1,$2,$3,$4,300,'EUR','succeeded')")
        .bind(key).bind(account).bind(capture.provider).bind(capture.capture_id)
        .execute(&mut *tx).await.unwrap();
    let lot = PurchaseLot::decide_in(&mut tx, account, capture, policy)
        .await
        .unwrap();
    ledger
        .clone()
        .with_adjustment_kind(AdjustmentKind::TopUp)
        .adjust_in(
            &mut tx,
            key,
            account,
            amount,
            account,
            &format!("wallet-top-up:{key}"),
        )
        .await
        .unwrap();
    lot.record_in(&mut tx, key).await.unwrap();
    tx.commit().await.unwrap();
    key
}

fn purchase(
    purchase_id: Uuid,
    capture_id: &str,
    purchased_at: time::OffsetDateTime,
) -> PurchaseCapture<'_> {
    PurchaseCapture {
        purchase_id,
        provider: "fixture",
        capture_id,
        method_code: "fixture:card",
        purchased_at,
        sandbox: false,
    }
}

fn purchase_policy(hold_days: i16, trusted_at_quote: bool) -> PurchasePolicy<'static> {
    PurchasePolicy {
        revision: "maturity-tests-v1",
        hold_days,
        trust_age_days: 90,
        trust_purchases: 3,
        trusted_at_quote,
        method_allows_trust: true,
    }
}

async fn maturity_split(ledger: &TestLedger, account: Uuid) -> (i64, i64, i64) {
    let balance = ledger.maturity_balance(account).await.unwrap();
    assert!((0..=balance.available).contains(&balance.pending));
    assert_eq!(balance.pending + balance.transferable, balance.available);
    (balance.pending, balance.transferable, balance.reserved)
}

#[tokio::test]
async fn maturity_purchase_holds_require_prior_trust_and_recheck_mfa_status_and_disputes() {
    let Some(db) = maturity_db().await else {
        return;
    };
    let (a, b) = (id(), id());
    let ledger = db.ledger(&[a, b]).with_coin_maturity(true);
    let today = maturity_clock(&db).await;
    let old = today - time::Duration::days(31);
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,created_at) VALUES($1,'maturity@test.invalid','test','active','en',$2)")
        .bind(a).bind(today-time::Duration::days(90)).execute(&db.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES ($1,'test',true)",
    )
    .bind(a)
    .execute(&db.pool)
    .await
    .unwrap();

    let first = seed_purchase(
        &db,
        &ledger,
        a,
        5,
        purchase(id(), "first", old),
        purchase_policy(30, false),
    )
    .await;
    seed_purchase(
        &db,
        &ledger,
        a,
        5,
        purchase(id(), "second", old),
        purchase_policy(30, false),
    )
    .await;
    let third = purchase(id(), "third", old);
    let mut sandbox = third;
    sandbox.purchase_id = id();
    sandbox.capture_id = "sandbox";
    sandbox.sandbox = true;
    seed_purchase(&db, &ledger, a, 5, sandbox, purchase_policy(30, true)).await;
    let mut conn = db.pool.acquire().await.unwrap();
    assert!(!purchase_trust_in(&mut conn, a, today, 90, 3).await.unwrap());

    seed_purchase(&db, &ledger, a, 5, third, purchase_policy(30, false)).await;
    ledger.transfer(id(), a, b, 20).await.unwrap();
    assert_eq!(maturity_split(&ledger, a).await, (0, 0, 0));
    assert!(purchase_trust_in(&mut conn, a, today, 90, 3).await.unwrap());
    assert!(!purchase_trust_in(&mut conn, a, today, 91, 3).await.unwrap());

    let long = PurchaseCapture {
        method_code: "fixture:extended",
        ..purchase(id(), "long", today)
    };
    let long_key = seed_purchase(&db, &ledger, a, 5, long, purchase_policy(180, false)).await;
    let zero_key = seed_purchase(
        &db,
        &ledger,
        a,
        5,
        purchase(id(), "trusted", today),
        purchase_policy(30, true),
    )
    .await;
    let rows: Vec<(i16, time::OffsetDateTime, time::OffsetDateTime, i64)> = sqlx::query_as(
        "SELECT hold_days,purchased_at,matures_at,remaining FROM wallet_purchase_lots
         WHERE credit_operation_id=ANY($1) ORDER BY hold_days",
    )
    .bind(&[first, long_key, zero_key][..])
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            (0, today, today, 5),
            (30, old, old + time::Duration::days(30), 0),
            (180, today, today + time::Duration::days(180), 5),
        ]
    );
    sqlx::query("UPDATE account_mfa_totp SET confirmed=false WHERE account_id=$1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    let lost_key = seed_purchase(
        &db,
        &ledger,
        a,
        5,
        purchase(id(), "lost-mfa", today),
        purchase_policy(30, true),
    )
    .await;
    let lost_hold: i16 = sqlx::query_scalar(
        "SELECT hold_days FROM wallet_purchase_lots WHERE credit_operation_id=$1",
    )
    .bind(lost_key)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(lost_hold, 30);
    sqlx::query("UPDATE account_mfa_totp SET confirmed=true WHERE account_id=$1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(!purchase_trust_in(&mut conn, a, today, 90, 3).await.unwrap());
    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(a)
        .execute(&db.pool)
        .await
        .unwrap();

    // Keep three qualifying purchases even after a fourth is disputed.
    assert!(purchase_trust_in(&mut conn, a, today, 90, 3).await.unwrap());
    sqlx::query("UPDATE payment_intents SET state='chargeback' WHERE id=$1")
        .bind(first)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(!purchase_trust_in(&mut conn, a, today, 90, 3).await.unwrap());
    drop(conn);
    assert_eq!(maturity_split(&ledger, a).await, (10, 5, 0));
    db.close().await;
}

#[tokio::test]
async fn maturity_transfer_refuses_until_exact_maturity_and_replays_the_committed_split() {
    let Some(db) = maturity_db().await else {
        return;
    };
    let (a, b) = (id(), id());
    let ledger = db.ledger(&[a, b]).with_coin_maturity(true);
    let today = maturity_clock(&db).await;
    let maturity_date = today + time::Duration::days(30);
    let later_date = today + time::Duration::days(180);
    seed_purchase(
        &db,
        &ledger,
        a,
        100,
        purchase(id(), "first", today),
        purchase_policy(30, false),
    )
    .await;
    seed_purchase(
        &db,
        &ledger,
        a,
        55,
        purchase(id(), "second", today),
        purchase_policy(180, false),
    )
    .await;
    fund(&ledger, a, 10).await;
    let key = id();
    let short_market_key = id();
    assert_eq!(maturity_split(&ledger, a).await, (155, 10, 0));
    refused(
        ledger.transfer(key, a, b, 75).await,
        Refusal::CoinsPendingMaturity {
            transferable: 10,
            eligible_at: maturity_date,
        },
    );
    refused(
        ledger.reserve(id(), a, 75).await,
        Refusal::CoinsPendingMaturity {
            transferable: 10,
            eligible_at: maturity_date,
        },
    );
    refused(
        ledger.reserve_offer(short_market_key, a, 125, 10).await,
        Refusal::CoinsPendingMaturity {
            transferable: 10,
            eligible_at: later_date,
        },
    );
    refused(
        ledger.transfer(id(), a, b, 166).await,
        Refusal::InsufficientFunds,
    );
    assert!(ledger.operation(key).await.unwrap().is_none());

    sqlx::query("UPDATE test_maturity_clock SET ts=$1")
        .bind(maturity_date)
        .execute(&db.pool)
        .await
        .unwrap();
    let committed = ledger.transfer(key, a, b, 75).await.unwrap();
    let mut conn = db.pool.acquire().await.unwrap();
    let snapshot = purchase_maturity_receipt_in(&mut conn, key, a)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.as_of, Some(maturity_date));
    assert_eq!(snapshot.pending, 55);
    assert_eq!(snapshot.transferable, 35);
    assert_eq!(maturity_split(&ledger, b).await, (0, 75, 0));

    sqlx::query("UPDATE test_maturity_clock SET ts=$1")
        .bind(later_date)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(maturity_split(&ledger, a).await, (0, 90, 0));
    assert_eq!(
        ledger.transfer(key, a, b, 75).await.unwrap(),
        Receipt {
            replayed: true,
            ..committed
        }
    );
    assert_eq!(
        purchase_maturity_receipt_in(&mut conn, key, a)
            .await
            .unwrap(),
        Some(snapshot)
    );

    let offer = id();
    ledger.reserve_offer(offer, a, 70, 10).await.unwrap();
    let fill = id();
    ledger.settle(fill, offer, b, 20).await.unwrap();
    ledger.release(id(), a, offer).await.unwrap();
    let remaining: Vec<i64> = sqlx::query_scalar(
        "SELECT remaining FROM wallet_purchase_lots WHERE account_id=$1 ORDER BY matures_at",
    )
    .bind(a)
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    assert_eq!(remaining, vec![5, 55]);
    assert_eq!(maturity_split(&ledger, a).await, (0, 70, 0));
    assert_eq!(maturity_split(&ledger, b).await, (0, 95, 0));
    drop(conn);
    db.close().await;
}

#[tokio::test]
async fn maturity_own_use_spends_pending_first_and_partial_refunds_restore_original_dates() {
    let Some(db) = maturity_db().await else {
        return;
    };
    let (a, b) = (id(), id());
    let ledger = db.ledger(&[a, b]).with_coin_maturity(true);
    let today = maturity_clock(&db).await;
    let older = purchase(id(), "older-long", today - time::Duration::days(1));
    let newer = purchase(id(), "newer-short", today);
    seed_purchase(&db, &ledger, a, 60, older, purchase_policy(180, false)).await;
    let newer_credit = seed_purchase(&db, &ledger, a, 40, newer, purchase_policy(30, false)).await;
    fund(&ledger, a, 50).await;

    let unknown_policy = id();
    let mut tx = db.pool.begin().await.unwrap();
    refused(
        ledger
            .clone()
            .with_adjustment_kind(AdjustmentKind::StorePurchase)
            .adjust_in(
                &mut tx,
                unknown_policy,
                a,
                -110,
                a,
                &format!("store-purchase:{unknown_policy}"),
            )
            .await,
        Refusal::InsufficientFunds,
    );
    tx.rollback().await.unwrap();
    assert_eq!(maturity_split(&ledger, a).await, (100, 50, 0));

    let key = id();
    let mut tx = db.pool.begin().await.unwrap();
    ledger
        .clone()
        .with_adjustment_kind(AdjustmentKind::StoreOwnUse)
        .adjust_in(&mut tx, key, a, -110, a, &format!("store-purchase:{key}"))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(maturity_split(&ledger, a).await, (0, 40, 0));

    let refund_key = id();
    let mut tx = db.pool.begin().await.unwrap();
    let first = ledger
        .refund_in(&mut tx, refund_key, a, key, 75)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        (first.pending, first.transferable, first.reserved),
        (75, 40, 0)
    );
    let recovered: Vec<(Uuid, i64, time::OffsetDateTime)> = sqlx::query_as(
        "SELECT purchase_id,remaining,matures_at FROM wallet_purchase_lots WHERE account_id=$1 ORDER BY purchased_at")
        .bind(a).fetch_all(&db.pool).await.unwrap();
    assert_eq!(
        recovered,
        vec![
            (
                older.purchase_id,
                60,
                older.purchased_at + time::Duration::days(180)
            ),
            (newer.purchase_id, 15, today + time::Duration::days(30)),
        ]
    );

    // The second slice includes 25 now-reversed coins and 10 eligible coins.
    // The reversal must never allow the refunded quantity back into the lot.
    sqlx::query("UPDATE payment_intents SET state='refunded' WHERE id=$1")
        .bind(newer_credit)
        .execute(&db.pool)
        .await
        .unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    assert_eq!(
        ledger
            .refund_in(&mut tx, refund_key, a, key, 75)
            .await
            .unwrap(),
        first
    );
    let second = ledger.refund_in(&mut tx, id(), a, key, 35).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!((second.pending, second.transferable), (75, 50));

    let reserve = id();
    let mut tx = db.pool.begin().await.unwrap();
    ledger.reserve_in(&mut tx, reserve, a, 35).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(maturity_split(&ledger, a).await, (40, 50, 35));
    refused(
        ledger.settle(id(), reserve, b, 35).await,
        Refusal::ReservationMissing,
    );
    assert_eq!(maturity_split(&ledger, b).await, (0, 0, 0));
    ledger.release(id(), a, reserve).await.unwrap();
    assert_eq!(maturity_split(&ledger, a).await, (75, 50, 0));
    let reserve = id();
    let mut tx = db.pool.begin().await.unwrap();
    ledger.reserve_in(&mut tx, reserve, a, 12).await.unwrap();
    tx.commit().await.unwrap();
    let capture = id();
    ledger.capture(capture, a, reserve).await.unwrap();
    assert_eq!(maturity_split(&ledger, a).await, (63, 50, 0));
    let mut tx = db.pool.begin().await.unwrap();
    ledger
        .refund_in(&mut tx, id(), a, capture, 12)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(maturity_split(&ledger, a).await, (75, 50, 0));
    db.close().await;
}

#[tokio::test]
async fn maturity_flag_off_preserves_legacy_credit_transfer_and_replay() {
    let Some(db) = Database::open().await else {
        return;
    };
    let (a, b) = (id(), id());
    let ledger = db.ledger(&[a, b]);
    let legacy = ledger.clone().with_coin_maturity(false);
    let mut tx = db.pool.begin().await.unwrap();
    let top_up = id();
    legacy
        .clone()
        .with_adjustment_kind(AdjustmentKind::TopUp)
        .adjust_in(
            &mut tx,
            top_up,
            a,
            100,
            a,
            &format!("wallet-top-up:{top_up}"),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(maturity_split(&legacy, a).await, (0, 100, 0));
    let key = id();
    let original = legacy.transfer(key, a, b, 100).await.unwrap();
    assert_eq!(original.available_after, 0);
    assert_eq!(
        legacy.transfer(key, a, b, 100).await.unwrap(),
        Receipt {
            replayed: true,
            ..original
        }
    );
    assert_eq!(
        legacy.balance(b).await.unwrap(),
        Balance {
            available: 100,
            reserved: 0
        }
    );
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM wallet_purchase_lots),
                (SELECT count(*) FROM wallet_lot_allocations),
                (SELECT count(*) FROM wallet_maturity_receipts)",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0));
    db.close().await;
}

#[tokio::test]
async fn maturity_refund_of_held_reversal_recovers_debt_without_restoring_the_lot() {
    let Some(db) = maturity_db().await else {
        return;
    };
    let a = id();
    let ledger = db.ledger(&[a]).with_coin_maturity(true);
    let purchase = purchase(id(), "chargeback", maturity_clock(&db).await);
    let credit = seed_purchase(&db, &ledger, a, 100, purchase, purchase_policy(30, false)).await;
    fund(&ledger, a, 10).await;

    let spend = id();
    let mut tx = db.pool.begin().await.unwrap();
    ledger
        .clone()
        .with_adjustment_kind(AdjustmentKind::StoreOwnUse)
        .adjust_in(
            &mut tx,
            spend,
            a,
            -100,
            a,
            &format!("store-purchase:{spend}"),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    sqlx::query(
        "WITH quote AS (
            INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,
                                             currency,exponent,environment,expires_at)
            VALUES(uuidv7(),$1,uuidv7(),100,300,'EUR',2,'testing',now())
            RETURNING id,package_id
         )
         INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,
             minor_units,currency,exponent,environment,payment_intent_id,state,code,review_required)
         SELECT $2,$1,uuidv7(),id,package_id,100,300,'EUR',2,'testing',$3,'processing','review',true
         FROM quote",
    )
    .bind(a)
    .bind(purchase.purchase_id)
    .bind(credit)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO coin_purchase_reversals(id,order_id,payer_account_id,kind,provider,
             provider_event_id,coins,debited,outcome)
         VALUES(uuidv7(),$1,$2,'chargeback','fixture','reversed',100,0,'held')",
    )
    .bind(purchase.purchase_id)
    .bind(a)
    .execute(&db.pool)
    .await
    .unwrap();

    for (refund, owed) in [(60, 40), (40, 0)] {
        let mut tx = db.pool.begin().await.unwrap();
        let balance = ledger
            .refund_in(&mut tx, id(), a, spend, refund)
            .await
            .unwrap();
        assert_eq!(
            (balance.pending, balance.transferable, balance.reserved),
            (0, 10, 0)
        );
        assert_eq!(outstanding_debt(&mut tx, a).await.unwrap(), owed);
        tx.commit().await.unwrap();
    }
    let remaining: i64 = sqlx::query_scalar(
        "SELECT remaining FROM wallet_purchase_lots WHERE credit_operation_id=$1",
    )
    .bind(credit)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(remaining, 0);
    db.close().await;
}
