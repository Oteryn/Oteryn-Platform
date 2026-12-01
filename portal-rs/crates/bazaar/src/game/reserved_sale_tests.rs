use super::*;
use crate::{Reservations, Settlement, State};
use oteryn_wallet::MAX_BALANCE;

const OTHER_PAYOUT: i64 = 25;

async fn sale_for(db: &BrowserFixture, listing: Uuid) -> Settlement {
    sqlx::query_as("SELECT * FROM bazaar_settlements WHERE listing_id=$1")
        .bind(listing)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn fill_seller_capacity(db: &BrowserFixture, sale: &Settlement) -> Uuid {
    let mut tx = db.pool.begin().await.unwrap();
    let funds = CoinReservations {
        authority: db.runtime.authority().clone(),
    };
    funds.lock_accounts(&mut tx, &[sale.seller]).await.unwrap();
    let balance: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(available_delta+reserved_delta),0)::bigint FROM wallet_entries WHERE account_id=$1",
    )
    .bind(sale.seller)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let amount = MAX_BALANCE - OTHER_PAYOUT - sale.seller_net - balance;
    let op = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'adjustment',$2,$3)",
    )
    .bind(op)
    .bind(sale.seller)
    .bind(amount)
    .execute(&mut *tx)
    .await
    .unwrap();
    oteryn_wallet::credit_in(&mut tx, op, sale.seller, amount)
        .await
        .unwrap();
    let other = Uuid::now_v7();
    oteryn_wallet::reserve_incoming_in(&mut tx, other, sale.seller, OTHER_PAYOUT)
        .await
        .unwrap();

    // A succeeded checkout from before browser promises were capacity-checked.
    let intent = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
         VALUES($1,$2,'test',$1::uuid::text,300,'EUR','succeeded')",
    )
    .bind(intent)
    .bind(sale.seller)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id)
         VALUES($1,$2,'test-package',100,300,'EUR',$1)",
    )
    .bind(intent)
    .bind(sale.seller)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    other
}

async fn set_capacity(db: &BrowserFixture, reservation: Uuid, amount: i64) {
    sqlx::query("UPDATE wallet_incoming_capacity SET amount=$2 WHERE id=$1")
        .bind(reservation)
        .bind(amount)
        .execute(&db.pool)
        .await
        .unwrap();
}

async fn assert_pending(db: &BrowserFixture, sale: &Settlement, capacity: i64) {
    let state: (State, bool, i64, i64) = sqlx::query_as(
        "SELECT l.state,d.completed,c.amount,
             (SELECT count(*) FROM wallet_operations WHERE kind='capture' AND reference_id=s.id)
         FROM bazaar_settlements s JOIN bazaar_listings l ON l.id=s.listing_id
         JOIN bazaar_coin_dispositions d ON d.settlement_id=s.id
         JOIN wallet_incoming_capacity c ON c.id=s.id WHERE s.id=$1",
    )
    .bind(sale.id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(state, (State::AwaitingDelivery, false, capacity, 0));
}

async fn assert_completed(db: &BrowserFixture, sale: &Settlement, other: Uuid, repaid: i64) {
    let state: (State, bool, bool, bool) = sqlx::query_as(
        "SELECT l.state,s.completed_at IS NOT NULL,d.completed,h.completed
         FROM bazaar_settlements s JOIN bazaar_listings l ON l.id=s.listing_id
         JOIN bazaar_coin_dispositions d ON d.settlement_id=s.id
         JOIN bazaar_coin_holds h ON h.id=s.reservation AND h.account_id=s.buyer
         WHERE s.id=$1",
    )
    .bind(sale.id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(state, (State::Completed, true, true, true));
    let capacities: Vec<(Uuid, i64)> =
        sqlx::query_as("SELECT id,amount FROM wallet_incoming_capacity WHERE account_id=$1")
            .bind(sale.seller)
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(capacities, [(other, OTHER_PAYOUT)]);
    let posted: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM wallet_operations WHERE kind='capture' AND reference_id=$1),
             (SELECT sum(available_delta+reserved_delta)::bigint FROM wallet_entries WHERE account_id=$2),
             (SELECT sum(available_delta+reserved_delta)::bigint FROM wallet_entries WHERE account_id=$3)",
    )
    .bind(sale.id)
    .bind(sale.seller)
    .bind(sale.buyer)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(posted, (1, MAX_BALANCE - OTHER_PAYOUT - repaid, 0));
}

async fn reopened_worker(db: &BrowserFixture) -> runtime::Runtime {
    let options = db.pool.connect_options();
    let pool = PgPoolOptions::new()
        .connect_with(
            options
                .as_ref()
                .clone()
                .options([("search_path", &db.schema)]),
        )
        .await
        .unwrap();
    runtime::Runtime {
        pool,
        config: db.runtime.config.clone(),
    }
}

#[tokio::test]
async fn reserved_sale_item_handoff_and_completion() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = expired_item_with_bid(1).await;
    db.runtime.tick().await.unwrap();
    let sale = sale_for(&db, uid("20")).await;
    let other = fill_seller_capacity(&db, &sale).await;
    let worker = reopened_worker(&db).await;

    set_capacity(&db, sale.id, sale.seller_net - 1).await;
    assert!(matches!(
        worker.advance(sale.listing_id).await,
        Err(Error::Denied)
    ));
    set_capacity(&db, sale.id, sale.seller_net).await;
    set_capacity(&db, other, OTHER_PAYOUT + 1).await;
    assert!(matches!(
        worker.advance(sale.listing_id).await,
        Err(Error::Invalid)
    ));
    assert_eq!(item_command_count(&db, Command::Deliver).await, 0);
    assert_pending(&db, &sale, sale.seller_net).await;
    set_capacity(&db, other, OTHER_PAYOUT).await;

    worker.tick().await.unwrap();
    assert_eq!(item_command_count(&db, Command::Deliver).await, 1);
    assert_pending(&db, &sale, sale.seller_net).await;
    let delivery = newest_intent(&db, sale.listing_id, Command::Deliver).await;
    record_item_delivery(&db, &delivery).await;
    let (first, retry) = tokio::join!(worker.tick(), db.runtime.tick());
    first.unwrap();
    retry.unwrap();
    assert_completed(&db, &sale, other, 0).await;
    assert_localized_item_reads(&db, &sale).await;
    worker.pool.close().await;
    db.end().await;
}

async fn assert_localized_item_reads(db: &BrowserFixture, sale: &Settlement) {
    use axum::{
        body::Body,
        extract::ConnectInfo,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let mut browser = db.runtime.clone();
    std::sync::Arc::make_mut(&mut browser.config).coin_maturity = true;
    let routes = browser.browser_router().merge(crate::history::router(
        db.pool.clone(),
        "https://portal.test",
    ));
    let get = |path: String, token: Option<&str>, expected: StatusCode| {
        let mut request = Request::builder().uri(path);
        if let Some(token) = token {
            request = request.header(
                "cookie",
                format!("{}={token}", oteryn_web::session::COOKIE_NAME),
            );
        }
        let routes = routes.clone();
        async move {
            let mut request = request.body(Body::empty()).unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(std::net::SocketAddr::from((
                    [127, 0, 0, 1],
                    12345,
                ))));
            let response = routes.oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected);
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            String::from_utf8(body.to_vec()).unwrap()
        }
    };
    let seller_token = "a".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES($1,$2,$3,'test',now()+interval '1 hour',now()+interval '1 day')")
        .bind(Sha256::digest(seller_token.as_bytes()).to_vec()).bind(sale.seller).bind("c".repeat(64)).execute(&db.pool).await.unwrap();
    let buyer_token = "b".repeat(64);

    for lang in ["en", "pl"] {
        let card = format!(
            "data-listing=\"{}\" data-state=\"completed\"",
            sale.listing_id
        );
        let private_history = format!("/{lang}/account/bazaar/history");
        let detail = format!("/{lang}/bazaar/{}", sale.listing_id);
        let history_selection = format!("{private_history}?sale={}", sale.listing_id);
        let sale_marker = format!("data-sale=\"{}\"", sale.listing_id);
        let own = get(
            format!("/{lang}/account/bazaar"),
            Some(&seller_token),
            StatusCode::OK,
        )
        .await;
        assert!(own.contains(&card) && own.contains(&detail));
        get(detail.clone(), None, StatusCode::NOT_FOUND).await;
        assert!(
            !get(format!("/{lang}/bazaar"), None, StatusCode::OK)
                .await
                .contains(&card)
        );
        for token in [&seller_token, &buyer_token] {
            let page = get(detail.clone(), Some(token), StatusCode::OK).await;
            assert!(page.contains(&card) && !page.contains("/bids\""));
            assert_eq!(
                page.contains(&format!("<dd>{} ", sale.seller_net)),
                token == &seller_token
            );
            let history = get(private_history.clone(), Some(token), StatusCode::OK).await;
            assert!(history.contains(&sale_marker) && history.contains(&history_selection));
            assert!(
                get(history_selection.clone(), Some(token), StatusCode::OK)
                    .await
                    .contains(&sale_marker)
            );
        }
        assert!(
            !get(format!("/{lang}/bazaar/history"), None, StatusCode::OK)
                .await
                .contains(&sale_marker)
        );
    }
}

#[tokio::test]
async fn reserved_sale_item_moderated_completion() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = expired_item_with_bid(1).await;
    db.runtime.tick().await.unwrap();
    db.runtime.tick().await.unwrap();
    let sale = sale_for(&db, uid("20")).await;
    let delivery = newest_intent(&db, sale.listing_id, Command::Deliver).await;
    let other = fill_seller_capacity(&db, &sale).await;
    sqlx::query("INSERT INTO bazaar_moderation_holds(listing_id,revision,actor,reason) VALUES($1,1,$2,'staff suspended sale')")
        .bind(sale.listing_id).bind(sale.seller).execute(&db.pool).await.unwrap();
    assert!(matches!(
        db.runtime.advance(sale.listing_id).await,
        Err(Error::Denied)
    ));
    record_item_delivery(&db, &delivery).await;

    set_capacity(&db, other, OTHER_PAYOUT + 1).await;
    assert!(matches!(
        db.runtime.advance(sale.listing_id).await,
        Err(Error::Invalid)
    ));
    assert_pending(&db, &sale, sale.seller_net).await;
    set_capacity(&db, other, OTHER_PAYOUT).await;

    db.runtime.advance(sale.listing_id).await.unwrap();
    db.runtime.tick().await.unwrap();
    assert_completed(&db, &sale, other, 0).await;
    let snapshot: Option<i64> = sqlx::query_scalar(
        "SELECT r.available FROM wallet_maturity_receipts r JOIN wallet_operations o ON o.id=r.operation_id
         WHERE o.reference_id=$1 AND o.kind='capture' AND r.account_id=$2",
    )
    .bind(sale.id)
    .bind(sale.seller)
    .fetch_optional(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        snapshot,
        oteryn_wallet::coin_maturity_enabled().then_some(MAX_BALANCE - OTHER_PAYOUT)
    );
    db.end().await;
}

#[tokio::test]
async fn reserved_sale_character_handoff() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = settling_character_fixture("coins").await;
    let sale = sale_for(&db, uid("30")).await;
    let other = fill_seller_capacity(&db, &sale).await;
    let dispatched = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM bazaar_authority_dispatch JOIN bazaar_game_outbox USING(operation_id)
             WHERE listing_id=$1 AND command='BindBazaarCharacterTransfer'
               AND intent::jsonb->>'purpose'='BAZAAR_SETTLEMENT'",
        )
        .bind(sale.listing_id)
        .fetch_one(&db.pool)
        .await
        .unwrap()
    };
    set_capacity(&db, other, OTHER_PAYOUT + 1).await;
    assert!(matches!(
        db.runtime.advance(sale.listing_id).await,
        Err(Error::Invalid)
    ));
    assert_eq!(dispatched().await, 0);
    set_capacity(&db, other, OTHER_PAYOUT).await;
    db.runtime.tick().await.unwrap();
    assert_eq!(dispatched().await, 1);
    assert_pending(&db, &sale, sale.seller_net).await;
    finish_character_handoff(&db, sale.buyer, "DELIVERED").await;
    assert_completed(&db, &sale, other, 0).await;
    db.end().await;
}

#[tokio::test]
async fn reserved_sale_tracked_character_completion() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = settling_character_with_funding("coins", true).await;
    let sale = sale_for(&db, uid("30")).await;
    let snapshot = decode(vector("locked_character_snapshot").as_bytes(), 262144).unwrap();
    record_character_handoff(
        &db,
        sale.listing_id,
        text(&snapshot, "snapshot_hash").unwrap(),
        (uid("40"), sale.buyer),
        "DELIVERED",
        "3",
    )
    .await;

    let other = fill_seller_capacity(&db, &sale).await;
    let mut tx = db.pool.begin().await.unwrap();
    owe(&mut tx, sale.seller, 5).await;
    tx.commit().await.unwrap();
    // An observed Game handoff can reach completion through the moderation
    // path as well. This reaches the credit independently of the handoff check.
    sqlx::query("INSERT INTO bazaar_moderation_holds(listing_id,revision,actor,reason) VALUES($1,1,$2,'staff suspended sale')")
        .bind(sale.listing_id).bind(sale.seller).execute(&db.pool).await.unwrap();
    set_capacity(&db, sale.id, sale.seller_net - 1).await;
    let denied = db.runtime.advance(sale.listing_id).await;
    assert_pending(&db, &sale, sale.seller_net - 1).await;
    set_capacity(&db, sale.id, sale.seller_net).await;
    db.runtime.advance(sale.listing_id).await.unwrap();
    assert!(matches!(denied, Err(Error::Denied)));
    assert_completed(&db, &sale, other, 5).await;
    let mut tx = db.pool.begin().await.unwrap();
    assert_eq!(owed(&mut tx, sale.seller).await, 0);
    let allocated: (i64, i64) = sqlx::query_as(
        "SELECT a.net,l.remaining FROM wallet_bazaar_sale_allocations a
         JOIN wallet_purchase_lots l ON l.purchase_id=a.seller_lot_id WHERE a.sale_id=$1",
    )
    .bind(sale.id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(allocated, (sale.seller_net, sale.seller_net - 5));
    tx.rollback().await.unwrap();
    db.end().await;
}
