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

pub(super) async fn maturity_db() -> Option<Database> {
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

pub(super) async fn maturity_clock(db: &Database) -> time::OffsetDateTime {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

pub(super) async fn seed_purchase(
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

struct InheritedProceeds {
    buyer: Uuid,
    seller: Uuid,
    purchase: Uuid,
    allocation: Uuid,
    lot: Uuid,
}

const SALE_PRICE: i64 = 100;
const SALE_PROCEEDS: i64 = 90;

async fn chargeback_order(db: &Database, order: Uuid, payer: Uuid, intent: Uuid, coins: i64) {
    sqlx::query(
        "WITH quote AS (
             INSERT INTO coin_purchase_quotes
               (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
             VALUES($1,$2,$1,$4,300,'EUR',2,'testing',now()+interval '1 hour') RETURNING id
         )
         INSERT INTO coin_purchase_orders
           (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,
            exponent,environment,payment_intent_id,state,code)
         SELECT id,$2,id,id,id,$4,300,'EUR',2,'testing',$3,'processing','fixture' FROM quote",
    )
    .bind(order)
    .bind(payer)
    .bind(intent)
    .bind(coins)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn inherited_proceeds(
    db: &Database,
    direct_purchase: bool,
) -> (TestLedger, InheritedProceeds) {
    let (buyer, seller, order) = (id(), id(), id());
    let ledger = db.ledger(&[buyer, seller]).with_coin_maturity(true);
    let today = maturity_clock(db).await;
    let intent = seed_purchase(
        db,
        &ledger,
        buyer,
        SALE_PRICE,
        purchase(order, "bazaar-buyer", today - time::Duration::days(31)),
        purchase_policy(30, false),
    )
    .await;
    chargeback_order(db, order, buyer, intent, SALE_PRICE).await;
    if direct_purchase {
        seed_purchase(
            db,
            &ledger,
            seller,
            SALE_PRICE,
            purchase(id(), "seller-direct", today - time::Duration::days(32)),
            purchase_policy(30, false),
        )
        .await;
    } else {
        sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
            .bind(seller)
            .execute(&db.pool)
            .await
            .unwrap();
    }

    let (listing, sale, reservation, capture) = (id(), id(), id(), id());
    ledger
        .reserve(reservation, buyer, SALE_PRICE)
        .await
        .unwrap();
    ledger.capture(capture, buyer, reservation).await.unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(seller)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "WITH listing AS (
             INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
             VALUES($1,$2,'character','auction','coins',$6,false,'completed',now()) RETURNING id
         )
         INSERT INTO bazaar_settlements
           (id,listing_id,buyer,seller,currency,amount,commission,seller_net,reservation,
            idempotency_key,completed_at)
         SELECT $3,id,$4,$2,'coins',$6,$6-$7,$7,$5,$3::text,now() FROM listing",
    )
    .bind(listing)
    .bind(seller)
    .bind(sale)
    .bind(buyer)
    .bind(reservation)
    .bind(SALE_PRICE)
    .bind(SALE_PROCEEDS)
    .execute(&mut *tx)
    .await
    .unwrap();
    bazaar_funding::credit_sale_in(&mut tx, capture, sale, seller, SALE_PRICE, SALE_PROCEEDS)
        .await
        .unwrap();
    let (allocation, lot) = sqlx::query_as(
        "SELECT id,seller_lot_id FROM wallet_bazaar_sale_allocations WHERE sale_id=$1",
    )
    .bind(sale)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let transferable = SALE_PROCEEDS + if direct_purchase { SALE_PRICE } else { 0 };
    assert_eq!(maturity_split(&ledger, seller).await, (0, transferable, 0));
    (
        ledger,
        InheritedProceeds {
            buyer,
            seller,
            purchase: order,
            allocation,
            lot,
        },
    )
}

async fn charge_back_sale(db: &Database, proceeds: &InheritedProceeds) -> (i64, Uuid) {
    let (reversal, liability, debit) = (id(), id(), id());
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=ANY($1) ORDER BY account_id FOR UPDATE")
        .bind(&[proceeds.buyer, proceeds.seller][..]).fetch_all(&mut *tx).await.unwrap();
    sqlx::query(
        "UPDATE payment_intents SET state='chargeback'
         WHERE id=(SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1)",
    )
    .bind(proceeds.purchase)
    .execute(&mut *tx)
    .await
    .unwrap();
    let debited = bazaar_funding::claw_back_in(
        &mut tx,
        debit,
        proceeds.seller,
        Some(proceeds.lot),
        SALE_PROCEEDS,
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO coin_purchase_reversals
           (id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,bazaar_allocated,outcome)
         VALUES($1,$2,$3,'chargeback','fixture',$1::text,$4,0,$4,'held')",
    )
    .bind(reversal)
    .bind(proceeds.purchase)
    .bind(proceeds.buyer)
    .bind(SALE_PRICE)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO bazaar_chargeback_allocations
           (id,reversal_id,sale_allocation_id,seller,gross,net,commission,debited,debit_operation_id)
         VALUES($1,$2,$3,$4,$5,$6,$5-$6,$7,$8)",
    )
    .bind(liability)
    .bind(reversal)
    .bind(proceeds.allocation)
    .bind(proceeds.seller)
    .bind(SALE_PRICE)
    .bind(SALE_PROCEEDS)
    .bind(debited)
    .bind((debited > 0).then_some(debit))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    (debited, liability)
}

const MATURITY_GAME_PEER: &str = "coins.test.invalid";

fn maturity_game_router(ledger: &TestLedger) -> axum::Router {
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap};

    let identities = IdentityMap::new(vec![Binding {
        identity: Identity::san(MATURITY_GAME_PEER).unwrap(),
        group: "game-coins".into(),
    }])
    .unwrap();
    ledger.clone().coin_v2_router(true, identities)
}

async fn sell_offer(db: &Database, app: &axum::Router, seller: Uuid) -> Uuid {
    let (reservation, intent, session) = (id(), id(), id());
    let request = format!(
        r#"{{"operation_id":"{reservation}","seller_account_id":"{seller}","amount":"{SALE_PROCEEDS}","gold_price":"1","intent_id":"{intent}","session_id":"{session}"}}"#
    );
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
         VALUES($1,$2,now(),'unused','active','en')",
    )
    .bind(seller)
    .bind(format!("{seller}@example.invalid"))
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO oauth_token_families(id,account_id,client_id,credential_hash,
             native_generation,game_generation,expires_at)
         SELECT $1,id,'game','fixture',native_security_generation,game_auth_generation,
                clock_timestamp()+interval '1 hour'
         FROM accounts WHERE id=$2",
    )
    .bind(session)
    .bind(seller)
    .execute(&db.pool)
    .await
    .unwrap();
    let publisher = [
        &[1, u8::try_from(MATURITY_GAME_PEER.len()).unwrap()],
        MATURITY_GAME_PEER.as_bytes(),
    ]
    .concat();
    sqlx::query(
        "INSERT INTO wallet_market_scopes(publisher,authority,world,generation)
         VALUES ($1,'game','world','00000000000000000001') ON CONFLICT DO NOTHING",
    )
    .bind(&publisher)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO wallet_coin_wire_intents(operation_id,intent_id,route,publisher,
             account_id,security_generation,session_id,request_digest,expires_at)
         SELECT $1,$2,'market/offers',$3,id,native_security_generation,$4,sha256($5),
                clock_timestamp()+interval '10 minutes'
         FROM accounts WHERE id=$6",
    )
    .bind(reservation)
    .bind(intent)
    .bind(publisher)
    .bind(session)
    .bind(request.as_bytes())
    .bind(seller)
    .execute(&db.pool)
    .await
    .unwrap();
    let (status, body) = super::coin_http::call(
        app.clone(),
        "/internal/v2/coins/market/offers",
        Some(request.into_bytes()),
        true,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body:?}");
    reservation
}

#[tokio::test]
async fn game_offer_reserves_inherited_proceeds_before_older_direct_lots() {
    let db = maturity_db().await.expect("real PostgreSQL required");
    let (ledger, proceeds) = inherited_proceeds(&db, true).await;
    let app = maturity_game_router(&ledger);
    sell_offer(&db, &app, proceeds.seller).await;

    let (debited, _) = charge_back_sale(&db, &proceeds).await;
    assert_eq!(
        debited, 0,
        "the market offer already reserved these proceeds"
    );
    assert_eq!(
        maturity_split(&ledger, proceeds.seller).await,
        (0, SALE_PRICE, SALE_PROCEEDS)
    );
    let mut conn = db.pool.acquire().await.unwrap();
    assert_eq!(
        outstanding_debt(&mut conn, proceeds.seller).await.unwrap(),
        SALE_PROCEEDS
    );
    drop(conn);
    db.close().await;
}

#[tokio::test]
async fn store_debit_spends_inherited_proceeds_before_older_direct_lots() {
    let db = maturity_db().await.expect("real PostgreSQL required");
    let (ledger, proceeds) = inherited_proceeds(&db, true).await;
    let debit = id();
    let mut tx = db.pool.begin().await.unwrap();
    ledger
        .clone()
        .with_adjustment_kind(AdjustmentKind::StorePurchase)
        .adjust_in(
            &mut tx,
            debit,
            proceeds.seller,
            -SALE_PROCEEDS,
            proceeds.seller,
            &format!("store-purchase:{debit}"),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let (debited, _) = charge_back_sale(&db, &proceeds).await;
    assert_eq!(debited, 0, "the Store debit already spent these proceeds");
    assert_eq!(
        maturity_split(&ledger, proceeds.seller).await,
        (0, SALE_PRICE, 0)
    );
    let mut conn = db.pool.acquire().await.unwrap();
    assert_eq!(
        outstanding_debt(&mut conn, proceeds.seller).await.unwrap(),
        SALE_PROCEEDS
    );
    drop(conn);
    db.close().await;
}

#[tokio::test]
async fn linked_debt_refund_preserves_capacity_for_paid_checkout() {
    let db = maturity_db().await.expect("PostgreSQL required");
    let (ledger, proceeds) = inherited_proceeds(&db, false).await;
    let (seller, purchase, refund) = (proceeds.seller, id(), id());
    let mut tx = db.pool.begin().await.unwrap();
    ledger
        .clone()
        .with_adjustment_kind(AdjustmentKind::StorePurchase)
        .adjust_in(
            &mut tx,
            purchase,
            seller,
            -SALE_PROCEEDS,
            seller,
            &format!("store-purchase:{purchase}"),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    ledger
        .adjust(id(), seller, MAX_BALANCE, proceeds.buyer, "Opening balance")
        .await
        .unwrap();
    let (debited, _) = charge_back_sale(&db, &proceeds).await;
    assert_eq!(debited, 0);
    let intent = id();
    sqlx::query(
        "WITH paid AS (
             INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
             VALUES($1,$2,'test',$1::uuid::text,250,'PLN','succeeded') RETURNING id
         )
         INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id)
         SELECT id,$2,'fixture',$3,250,'PLN',id FROM paid",
    )
    .bind(intent)
    .bind(seller)
    .bind(SALE_PROCEEDS)
    .execute(&db.pool)
    .await
    .unwrap();

    let mut tx = db.pool.begin().await.unwrap();
    refused(
        ledger
            .refund_in(&mut tx, refund, seller, purchase, SALE_PROCEEDS)
            .await,
        Refusal::Overflow,
    );
    tx.rollback().await.unwrap();
    assert!(ledger.operation(refund).await.unwrap().is_none());
    let mut conn = db.pool.acquire().await.unwrap();
    assert_eq!(
        outstanding_debt(&mut conn, seller).await.unwrap(),
        SALE_PROCEEDS
    );
    drop(conn);

    ledger
        .adjust(
            id(),
            seller,
            -SALE_PROCEEDS,
            proceeds.buyer,
            "Free headroom",
        )
        .await
        .unwrap();
    for _ in 0..2 {
        let mut tx = db.pool.begin().await.unwrap();
        ledger
            .refund_in(&mut tx, refund, seller, purchase, SALE_PROCEEDS)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let mut conn = db.pool.acquire().await.unwrap();
    assert_eq!(outstanding_debt(&mut conn, seller).await.unwrap(), 0);
    drop(conn);
    assert_eq!(
        ledger.balance(seller).await.unwrap().available,
        MAX_BALANCE - SALE_PROCEEDS
    );
    db.close().await;
}

#[tokio::test]
async fn game_cancellation_repays_linked_seller_liability_before_older_debt() {
    let db = maturity_db().await.expect("real PostgreSQL required");
    let (ledger, proceeds) = inherited_proceeds(&db, false).await;
    let app = maturity_game_router(&ledger);
    let reservation = sell_offer(&db, &app, proceeds.seller).await;

    let (order, older_debt) = (id(), id());
    chargeback_order(&db, order, proceeds.seller, id(), SALE_PROCEEDS).await;
    sqlx::query(
        "INSERT INTO coin_purchase_reversals
           (id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome,created_at)
         VALUES($1,$2,$3,'chargeback','fixture',$1::text,$4,0,'held',clock_timestamp()-interval '1 day')",
    )
    .bind(older_debt)
    .bind(order)
    .bind(proceeds.seller)
    .bind(SALE_PROCEEDS)
    .execute(&db.pool)
    .await
    .unwrap();
    let (debited, liability) = charge_back_sale(&db, &proceeds).await;
    assert_eq!(debited, 0, "the inherited tranche is still reserved");

    let cancel = id();
    let seller = proceeds.seller;
    let body = format!(
        r#"{{"operation_id":"{cancel}","seller_account_id":"{seller}","reservation_id":"{reservation}"}}"#
    ).into_bytes();
    let path = "/internal/v2/coins/market/cancellations";
    let receipt = super::coin_http::call(app.clone(), path, Some(body.clone()), true).await;
    assert_eq!(receipt.0, axum::http::StatusCode::OK, "{receipt:?}");
    let settlements: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT reversal_id,coins FROM coin_debt_settlements WHERE credit_operation_id=$1",
    )
    .bind(cancel)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(settlements, [(liability, SALE_PROCEEDS)]);
    let debts: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT reversal_id,owed FROM coin_outstanding_debts WHERE account_id=$1 AND owed>0",
    )
    .bind(seller)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(debts, [(older_debt, SALE_PROCEEDS)]);
    assert_eq!(maturity_split(&ledger, seller).await, (0, 0, 0));
    let receipt_bytes = receipt.1.strip_prefix(br#"{"result":"ok","#).unwrap();
    let expected_replay = [br#"{"result":"replay","#.as_slice(), receipt_bytes].concat();
    assert_eq!(
        super::coin_http::call(app, path, Some(body), true).await,
        (receipt.0, expected_replay)
    );
    db.close().await;
}
