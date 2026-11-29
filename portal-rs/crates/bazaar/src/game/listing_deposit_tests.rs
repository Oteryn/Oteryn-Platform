use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};

async fn fixture(balance: i64) -> BrowserFixture {
    let mut db = BrowserFixture::new().await;
    let config = std::sync::Arc::make_mut(&mut db.runtime.config);
    config.escrow_account = Some(uid("40"));
    config.authority.config.escrow_account_id = config.escrow_account;
    config.fence.character_history_complete_since = Some(1);
    config.authority.config.character_history_complete_since = Some(1);
    config.authority.config.snapshot_keys =
        vec![("fixture-example-1".into(), signing_key().verifying_key())];
    std::fs::write(
        &config.fence_file,
        serde_json::json!({
            "projection_epoch": 3,
            "recovery_generation": 3,
            "incarnation": config.fence.incarnation,
            "character_history_complete_since": 1
        })
        .to_string(),
    )
    .unwrap();
    lifecycle_table_tests::authorize_seller(&db).await;
    sqlx::query("INSERT INTO world_status(id,name) VALUES($1,'Fixture')")
        .bind(uid("12"))
        .execute(&db.pool)
        .await
        .unwrap();
    fund(&db, uid("11"), balance).await;
    db
}

async fn fund(db: &BrowserFixture, account: Uuid, amount: i64) {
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
    let operation = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'adjustment',$2,$3)",
    )
    .bind(operation)
    .bind(account)
    .bind(amount)
    .execute(&mut *tx)
    .await
    .unwrap();
    oteryn_wallet::credit_in(&mut tx, operation, account, amount)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

fn auction(character: Uuid) -> runtime::NewAuction {
    runtime::NewAuction {
        request_id: Uuid::now_v7(),
        currency: "COINS".into(),
        kind: "character".into(),
        world_id: uid("12"),
        seller_character_id: character,
        asset_id: character,
        expected_revision: "7".into(),
        quantity: 1,
        definition_key: "item".into(),
        definition_revision: "v1".into(),
        starting_bid: 100,
        duration_days: 1,
        publish_snapshot: true,
        _csrf: None,
    }
}

async fn create(db: &BrowserFixture, input: runtime::NewAuction) -> Result<Uuid, Error> {
    db.runtime.create(uid("11"), [1; 32], input).await
}

async fn available(db: &BrowserFixture) -> i64 {
    sqlx::query_scalar(
        "SELECT COALESCE(sum(available_delta),0)::bigint FROM wallet_entries WHERE account_id=$1",
    )
    .bind(uid("11"))
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn character_count(db: &BrowserFixture) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM bazaar_listings WHERE owner=$1 AND kind='character'")
        .bind(uid("11"))
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn listing_state(db: &BrowserFixture, listing: Uuid) -> crate::State {
    sqlx::query_scalar("SELECT state FROM bazaar_listings WHERE id=$1")
        .bind(listing)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn deposit(db: &BrowserFixture, listing: Uuid) -> (i64, bool) {
    sqlx::query_as(
        "SELECT listing_deposit_tc,listing_deposit_waived FROM bazaar_listings WHERE id=$1",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn listing_deposit_first_is_free() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let mut db = fixture(1).await;
    let input = auction(uid("31"));
    std::sync::Arc::make_mut(&mut db.runtime.config).escrow_account = None;
    assert!(matches!(
        create(&db, input.clone()).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(character_count(&db).await, 0);
    std::sync::Arc::make_mut(&mut db.runtime.config).escrow_account = Some(uid("40"));
    let listing = create(&db, input.clone()).await.unwrap();
    assert_eq!(available(&db).await, 1);
    assert_eq!(create(&db, input).await.unwrap(), listing);
    assert_eq!(deposit(&db, listing).await, (0, true));
    assert_eq!(character_count(&db).await, 1);
    db.end().await;
}

#[tokio::test]
async fn listing_deposit_second_debits_once() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = fixture(100).await;
    create(&db, auction(uid("61"))).await.unwrap();
    let input = auction(uid("31"));
    let (first, replay) = tokio::join!(create(&db, input.clone()), create(&db, input.clone()));
    let listing = first.unwrap();
    assert_eq!(replay.unwrap(), listing);
    assert_eq!(create(&db, input).await.unwrap(), listing);
    assert_eq!(available(&db).await, 50);
    assert_eq!(character_count(&db).await, 2);
    assert_eq!(deposit(&db, listing).await, (50, false));
    let debit: (Uuid, i64) = sqlx::query_as(
        "SELECT id,amount FROM wallet_operations WHERE reference_id=$1 AND reason='bazaar-listing-deposit'",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(debit, (listing, -50));
    db.end().await;
}

#[tokio::test]
async fn listing_deposit_insufficient_balance_leaves_no_listing() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = fixture(49).await;
    create(&db, auction(uid("61"))).await.unwrap();
    let input = auction(uid("31"));
    let result = create(&db, input.clone()).await;
    assert_eq!(character_count(&db).await, 1);
    assert!(matches!(result, Err(Error::Denied)), "{result:?}");
    assert_eq!(available(&db).await, 49);
    fund(&db, uid("11"), 1).await;
    create(&db, input).await.unwrap();
    assert_eq!(available(&db).await, 0);
    db.end().await;
}

fn signing_key() -> SigningKey {
    SigningKey::from_bytes(&[9; 32])
}

async fn activate(db: &BrowserFixture, listing: Uuid) -> String {
    let original = decode(vector("locked_character_snapshot").as_bytes(), 262144).unwrap();
    let payload = String::from_utf8(canonical::encode(original.get("snapshot").unwrap()).unwrap())
        .unwrap()
        .replace(&uid("30").to_string(), &listing.to_string());
    let message = format!(
        "oteryn-v2-bazaar-character-snapshot-v1.{}",
        URL_SAFE_NO_PAD.encode(payload.as_bytes())
    );
    let signature = URL_SAFE_NO_PAD.encode(signing_key().sign(message.as_bytes()).to_bytes());
    let hash = digest(payload.as_bytes());
    let snapshot = format!(
        r#"{{"snapshot":{payload},"snapshot_hash":"{hash}","alg":"Ed25519","kid":"fixture-example-1","signature":"{signature}"}}"#,
    );
    let lock = newest_intent(db, listing, Command::Lock).await;
    let lock_operation = id(text(&lock.value, "operation_id").unwrap()).unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    let now = runtime::now(&mut tx).await.unwrap();
    let data = format!(
        r#"{{"character_id":"{}","lock_id":"{}","lock_revision":"1","eligibility_revision":"4","signed_snapshot":{snapshot}}}"#,
        uid("31"),
        uid("32"),
    );
    committed_fact(db.runtime.authority(), &mut tx, &lock, &data, now).await;
    publish_character_status(
        db,
        &mut tx,
        (listing, uid("31"), &hash),
        "locked",
        lock_operation,
        ("1", "1"),
        now,
    )
    .await;
    tx.commit().await.unwrap();
    character_handoff(db, listing, &hash, (uid("11"), uid("40")), "locked", "2").await;
    assert_eq!(listing_state(db, listing).await, crate::State::Active);
    hash
}

async fn sale(charged: bool) {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = fixture(100).await;
    if charged {
        create(&db, auction(uid("61"))).await.unwrap();
    }
    let listing = create(&db, auction(uid("31"))).await.unwrap();
    let hash = activate(&db, listing).await;
    fund(&db, uid("13"), 100).await;
    db.runtime
        .bid(uid("13"), listing, 100, uid("14"), Uuid::now_v7())
        .await
        .unwrap();
    sqlx::query("UPDATE bazaar_listings SET ends_at=now()-interval '1 second' WHERE id=$1")
        .bind(listing)
        .execute(&db.pool)
        .await
        .unwrap();
    db.runtime.advance(listing).await.unwrap();
    assert_eq!(
        listing_state(&db, listing).await,
        crate::State::AwaitingDelivery
    );
    let pending_balance = available(&db).await;
    character_handoff(
        &db,
        listing,
        &hash,
        (uid("40"), uid("13")),
        "DELIVERED",
        "3",
    )
    .await;
    assert_eq!(listing_state(&db, listing).await, crate::State::Completed);
    let completed: bool = sqlx::query_scalar(
        "SELECT completed_at IS NOT NULL FROM bazaar_settlements WHERE listing_id=$1",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(completed);
    let expected_credit = if charged { 140 } else { 90 };
    assert_eq!(available(&db).await, pending_balance + expected_credit);
    db.runtime.advance(listing).await.unwrap();
    assert_eq!(available(&db).await, 190);
    let refunds: Vec<i64> = sqlx::query_scalar(
        "SELECT amount FROM wallet_operations WHERE reference_id=$1 AND reason='bazaar-listing-deposit-refund'",
    )
    .bind(listing)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(refunds, if charged { vec![50] } else { vec![] });
    if !charged {
        let later = create(&db, auction(uid("61"))).await.unwrap();
        assert_eq!(deposit(&db, later).await, (50, false));
        assert_eq!(available(&db).await, 140);
    }
    db.end().await;
}

#[tokio::test]
async fn listing_deposit_sold_refunds_once() {
    sale(true).await;
}

#[tokio::test]
async fn listing_deposit_free_sale_refunds_nothing() {
    sale(false).await;
}

async fn unsold(seller_cancels: bool) {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = fixture(100).await;
    create(&db, auction(uid("61"))).await.unwrap();
    let listing = create(&db, auction(uid("31"))).await.unwrap();
    let hash = activate(&db, listing).await;
    if seller_cancels {
        db.runtime
            .control(uid("11"), [1; 32], listing, Uuid::now_v7(), "cancel")
            .await
            .unwrap();
    } else {
        sqlx::query("UPDATE bazaar_listings SET ends_at=now()-interval '1 second' WHERE id=$1")
            .bind(listing)
            .execute(&db.pool)
            .await
            .unwrap();
    }
    character_handoff(&db, listing, &hash, (uid("40"), uid("11")), "RETURNED", "3").await;
    // Both runtime paths close after confirmed return of the unsold character.
    assert_eq!(listing_state(&db, listing).await, crate::State::Cancelled);
    assert_eq!(available(&db).await, 50);
    let capacity: Option<i64> =
        sqlx::query_scalar("SELECT amount FROM wallet_incoming_capacity WHERE id=$1")
            .bind(listing)
            .fetch_optional(&db.pool)
            .await
            .unwrap();
    assert_eq!(capacity, None);
    db.end().await;
}

#[tokio::test]
async fn listing_deposit_cancel_keeps_deposit() {
    unsold(true).await;
}

#[tokio::test]
async fn listing_deposit_unsold_expiry_keeps_deposit() {
    unsold(false).await;
}

#[tokio::test]
async fn outgoing_freeze_blocks_a_paid_listing_deposit() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = fixture(100).await;
    let seller = uid("11");
    let staff = uid("13");
    create(&db, auction(uid("61"))).await?;

    let mut tx = db.pool.begin().await?;
    oteryn_wallet::freeze_outgoing_in(
        &mut tx,
        Uuid::now_v7(),
        seller,
        staff,
        "review",
        "Account review requested",
    )
    .await?;
    tx.commit().await?;
    let input = auction(uid("31"));
    let result = create(&db, input.clone()).await;
    assert!(
        matches!(
            result,
            Err(Error::OutgoingGuard(oteryn_wallet::Refusal::OutgoingFrozen))
        ),
        "{result:?}"
    );
    assert_eq!(available(&db).await, 100);
    assert_eq!(character_count(&db).await, 1);

    let mut tx = db.pool.begin().await?;
    oteryn_wallet::unfreeze_outgoing_in(
        &mut tx,
        Uuid::now_v7(),
        seller,
        staff,
        "Account review completed",
    )
    .await?;
    tx.commit().await?;
    create(&db, input).await?;
    assert_eq!(available(&db).await, 50);
    assert_eq!(character_count(&db).await, 2);
    db.end().await;
    Ok(())
}

async fn tibia_fixture(enabled: bool, charged: bool) -> (BrowserFixture, Uuid, String) {
    let mut db = fixture(100).await;
    std::sync::Arc::make_mut(&mut db.runtime.config).tibia_funding = enabled;
    if charged {
        create(&db, auction(uid("61"))).await.unwrap();
    }
    let listing = create(&db, auction(uid("31"))).await.unwrap();
    let hash = activate(&db, listing).await;
    (db, listing, hash)
}

async fn portfolio(db: &BrowserFixture, account: Uuid) -> (i64, i64) {
    sqlx::query_as(
        "SELECT COALESCE(sum(available_delta),0)::bigint,COALESCE(sum(reserved_delta),0)::bigint
         FROM wallet_entries WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn coin_bid(
    db: &BrowserFixture,
    listing: Uuid,
    buyer: Uuid,
    maximum: i64,
) -> Result<(), Error> {
    db.runtime
        .bid(buyer, listing, maximum, uid("14"), Uuid::now_v7())
        .await
}

async fn close(db: &BrowserFixture, listing: Uuid, seconds_ago: i64) -> time::OffsetDateTime {
    let end = sqlx::query_scalar(
        "UPDATE bazaar_listings SET ends_at=clock_timestamp()-$2*interval '1 second'
         WHERE id=$1 RETURNING ends_at",
    )
    .bind(listing)
    .bind(seconds_ago as f64)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    db.runtime.advance(listing).await.unwrap();
    end
}

async fn awaiting_payment(db: &BrowserFixture, listing: Uuid) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM bazaar_auction_payment_windows p
         JOIN bazaar_listings l ON l.id=p.listing_id
         WHERE p.listing_id=$1 AND l.state='active'
           AND NOT EXISTS (SELECT 1 FROM bazaar_auction_annulments a WHERE a.listing_id=$1))",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

const BUYER_SESSION_TOKEN: &str =
    "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

fn buyer_session_hash() -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(BUYER_SESSION_TOKEN).into()
}

async fn authorize_buyer(db: &BrowserFixture) {
    sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true)")
        .bind(uid("13"))
        .bind([0u8; 32].as_slice())
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                                idle_expires_at,absolute_expires_at,sudo_until)
         VALUES($1,$2,$3,'fixture',now()+interval '1 hour',now()+interval '1 day',now()+interval '15 minutes')",
    )
    .bind(buyer_session_hash().as_slice()).bind(uid("13")).bind("c".repeat(64)).execute(&db.pool).await.unwrap();
}

async fn pay(db: &BrowserFixture, listing: Uuid) -> Result<(), Error> {
    db.runtime
        .control(
            uid("13"),
            buyer_session_hash(),
            listing,
            Uuid::now_v7(),
            "pay",
        )
        .await
}

#[tokio::test]
async fn tibia_bid_reserves_ten_percent_rounded_up() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    fund(&db, uid("13"), 13).await;
    let result = coin_bid(&db, listing, uid("13"), 121).await;
    let balance = portfolio(&db, uid("13")).await;
    db.end().await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(balance, (0, 13));
}

#[tokio::test]
async fn tibia_proxy_increase_only_draws_the_difference_and_releases_the_loser() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    fund(&db, uid("13"), 14).await;
    coin_bid(&db, listing, uid("13"), 120).await.unwrap();
    assert_eq!(portfolio(&db, uid("13")).await, (2, 12));
    coin_bid(&db, listing, uid("13"), 131).await.unwrap();
    assert_eq!(portfolio(&db, uid("13")).await, (0, 14));
    let debits: Vec<i64> = sqlx::query_scalar(
        "SELECT amount FROM wallet_operations WHERE reference_id=$1 AND kind='reserve' ORDER BY id",
    )
    .bind(listing)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(debits, [12, 2]);
    assert!(matches!(
        db.runtime
            .control(uid("11"), [1; 32], listing, Uuid::now_v7(), "cancel")
            .await,
        Err(Error::Denied)
    ));
    assert_eq!(listing_state(&db, listing).await, crate::State::Active);

    let challenger = uid("15");
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
                  VALUES($1,'challenger@invalid.test',now(),'synthetic','active','en')",
    )
    .bind(challenger)
    .execute(&db.pool)
    .await
    .unwrap();
    fund(&db, challenger, 20).await;
    coin_bid(&db, listing, challenger, 121).await.unwrap();
    assert_eq!(portfolio(&db, challenger).await, (20, 0));
    assert_eq!(portfolio(&db, uid("13")).await, (0, 14));
    coin_bid(&db, listing, challenger, 141).await.unwrap();
    assert_eq!(portfolio(&db, uid("13")).await, (14, 0));
    assert_eq!(portfolio(&db, challenger).await, (5, 15));
    let (leader, price): (Uuid, i64) =
        sqlx::query_as("SELECT leader,price FROM bazaar_listings WHERE id=$1")
            .bind(listing)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!((leader, price), (challenger, 133));
    db.end().await;
}

#[tokio::test]
async fn tibia_automatic_close_funds_full_price_and_returns_excess_reserve() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, hash) = tibia_fixture(true, false).await;
    fund(&db, uid("13"), 150).await;
    coin_bid(&db, listing, uid("13"), 121).await.unwrap();
    let end = close(&db, listing, 1).await;
    assert_eq!(
        listing_state(&db, listing).await,
        crate::State::AwaitingDelivery
    );
    assert_eq!(portfolio(&db, uid("13")).await, (50, 100));
    let sale: (i64, i64) =
        sqlx::query_as("SELECT amount,commission FROM bazaar_settlements WHERE listing_id=$1")
            .bind(listing)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(sale, (100, 10));
    let (deadline, reserved): (time::OffsetDateTime, i64) = sqlx::query_as(
        "SELECT deadline,original_reserve FROM bazaar_auction_payment_windows WHERE listing_id=$1",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(deadline, end + time::Duration::hours(72));
    assert_eq!(reserved, 13);
    character_handoff(
        &db,
        listing,
        &hash,
        (uid("40"), uid("13")),
        "DELIVERED",
        "3",
    )
    .await;
    assert_eq!(available(&db).await, 190);
    assert_eq!(portfolio(&db, uid("13")).await, (50, 0));
    db.end().await;

    let (db, listing, _) = tibia_fixture(true, false).await;
    fund(&db, uid("13"), 150).await;
    coin_bid(&db, listing, uid("13"), 1200).await.unwrap();
    assert_eq!(portfolio(&db, uid("13")).await, (30, 120));
    close(&db, listing, 1).await;
    assert_eq!(
        listing_state(&db, listing).await,
        crate::State::AwaitingDelivery
    );
    assert_eq!(portfolio(&db, uid("13")).await, (50, 100));
    db.end().await;
}

#[tokio::test]
async fn tibia_manual_payment_requires_step_up_and_uses_persisted_deadline() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (mut db, listing, _) = tibia_fixture(true, false).await;
    fund(&db, uid("13"), 13).await;
    coin_bid(&db, listing, uid("13"), 121).await.unwrap();
    let end = close(&db, listing, 3601).await;
    assert!(awaiting_payment(&db, listing).await);
    assert_eq!(portfolio(&db, uid("13")).await, (0, 13));
    let config = std::sync::Arc::make_mut(&mut db.runtime.config);
    config.payment_window_hours = 1;
    config.tibia_funding = false;
    let stored: time::OffsetDateTime = sqlx::query_scalar(
        "SELECT deadline FROM bazaar_auction_payment_windows WHERE listing_id=$1",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(stored, end + time::Duration::hours(72));
    fund(&db, uid("13"), 87).await;
    db.runtime.advance(listing).await.unwrap();
    assert!(awaiting_payment(&db, listing).await);
    assert!(matches!(pay(&db, listing).await, Err(Error::Denied)));
    assert_eq!(portfolio(&db, uid("13")).await, (87, 13));
    authorize_buyer(&db).await;
    assert_buyer_payment_page(&db, listing, stored).await;
    pay(&db, listing).await.unwrap();
    pay(&db, listing).await.unwrap();
    assert_eq!(
        listing_state(&db, listing).await,
        crate::State::AwaitingDelivery
    );
    assert_eq!(portfolio(&db, uid("13")).await, (0, 100));
    db.end().await;
}

async fn assert_buyer_payment_page(
    db: &BrowserFixture,
    listing: Uuid,
    deadline: time::OffsetDateTime,
) {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use tower::ServiceExt;

    let request = Request::builder()
        .uri(format!("/en/bazaar/{listing}"))
        .header(
            header::COOKIE,
            format!("{}={BUYER_SESSION_TOKEN}", oteryn_web::session::COOKIE_NAME),
        )
        .body(Body::empty())
        .unwrap();
    let response = db.runtime.browser_router().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    let html = std::str::from_utf8(&body).unwrap();
    let deadline = deadline
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    assert!(html.contains("<dd>87 Coins</dd>"));
    assert!(html.contains(&format!(r#"<time datetime="{deadline}">{deadline}</time>"#)));
    assert!(html.contains(r#"name="action" value="pay""#));
}

#[tokio::test]
async fn tibia_automatic_payment_respects_outgoing_freeze() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    fund(&db, uid("13"), 150).await;
    coin_bid(&db, listing, uid("13"), 121).await.unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    oteryn_wallet::freeze_outgoing_in(
        &mut tx,
        Uuid::now_v7(),
        uid("13"),
        uid("11"),
        "review",
        "Fixture freeze",
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    close(&db, listing, 1).await;
    assert!(awaiting_payment(&db, listing).await);
    assert_eq!(portfolio(&db, uid("13")).await, (137, 13));
    db.end().await;
}

#[tokio::test]
async fn tibia_suspended_winner_receives_excess_reserve_at_close() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    fund(&db, uid("13"), 150).await;
    coin_bid(&db, listing, uid("13"), 1200).await.unwrap();
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(uid("13"))
        .execute(&db.pool)
        .await
        .unwrap();
    close(&db, listing, 1).await;
    assert!(awaiting_payment(&db, listing).await);
    assert_eq!(portfolio(&db, uid("13")).await, (50, 100));
    db.end().await;
}

async fn annulment(charged: bool) {
    let (db, listing, hash) = tibia_fixture(true, charged).await;
    fund(&db, uid("13"), 13).await;
    coin_bid(&db, listing, uid("13"), 121).await.unwrap();
    let end = close(&db, listing, 72 * 3600 + 1).await;
    assert!(awaiting_payment(&db, listing).await);
    authorize_buyer(&db).await;
    fund(&db, uid("13"), 87).await;
    let (manual, expiry) = tokio::join!(pay(&db, listing), db.runtime.advance(listing));
    assert!(matches!(manual, Err(Error::Denied)), "{manual:?}");
    expiry.unwrap();
    assert_eq!(listing_state(&db, listing).await, crate::State::Active);
    assert!(!awaiting_payment(&db, listing).await);
    assert_eq!(portfolio(&db, uid("13")).await, (87, 0));
    assert_eq!(portfolio(&db, Uuid::nil()).await, (13, 0));
    assert_eq!(available(&db).await, 100);
    let (buyer, deadline, reserve, forfeited, disposition, refund, reason, operation):
        (Uuid, time::OffsetDateTime, i64, i64, String, Option<Uuid>, Option<String>, Uuid) =
        sqlx::query_as(
            "SELECT p.buyer,p.deadline,p.original_reserve,a.forfeited,a.disposition,
                    a.refund_operation,a.no_refund_reason,a.return_operation
             FROM bazaar_auction_annulments a JOIN bazaar_auction_payment_windows p USING(listing_id)
             WHERE a.listing_id=$1",
        ).bind(listing).fetch_one(&db.pool).await.unwrap();
    assert_eq!(
        (buyer, deadline, reserve, forfeited, disposition.as_str()),
        (
            uid("13"),
            end + time::Duration::hours(72),
            13,
            13,
            "ANNULLED"
        )
    );
    assert_eq!(refund.is_some(), charged);
    assert_eq!(
        reason.as_deref(),
        (!charged).then_some("zero_listing_deposit")
    );
    db.runtime.advance(listing).await.unwrap();
    let bind = newest_intent(&db, listing, Command::Bind).await;
    assert_eq!(
        text(&bind.value, "purpose").unwrap(),
        "BAZAAR_ESCROW_RETURN"
    );
    assert_eq!(
        id(text(&bind.value, "transfer_operation_id").unwrap()).unwrap(),
        operation
    );
    let unlocked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM bazaar_game_outbox WHERE listing_id=$1 AND command='UnlockBazaarCharacter')",
    ).bind(listing).fetch_one(&db.pool).await.unwrap();
    assert!(!unlocked);
    character_handoff(&db, listing, &hash, (uid("40"), uid("11")), "RETURNED", "3").await;
    assert_eq!(listing_state(&db, listing).await, crate::State::Annulled);
    assert_eq!(portfolio(&db, Uuid::nil()).await, (13, 0));
    let credits: Vec<i64> = sqlx::query_scalar(
        "SELECT amount FROM wallet_operations WHERE reference_id=$1 AND reason='bazaar-listing-deposit-refund'",
    ).bind(listing).fetch_all(&db.pool).await.unwrap();
    assert_eq!(credits, if charged { vec![50] } else { vec![] });
    let sales: i64 =
        sqlx::query_scalar("SELECT count(*) FROM bazaar_settlements WHERE listing_id=$1")
            .bind(listing)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(sales, 0);
    db.end().await;
}

#[tokio::test]
async fn tibia_annulment_forfeits_and_refunds_paid_deposit_once() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    annulment(true).await;
}

#[tokio::test]
async fn tibia_annulment_forfeits_and_records_zero_deposit() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    annulment(false).await;
}

#[tokio::test]
async fn tibia_payment_wins_racing_early_expiry() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    fund(&db, uid("13"), 13).await;
    coin_bid(&db, listing, uid("13"), 121).await.unwrap();
    close(&db, listing, 1).await;
    authorize_buyer(&db).await;
    fund(&db, uid("13"), 87).await;
    let (manual, expiry) = tokio::join!(pay(&db, listing), db.runtime.advance(listing));
    manual.unwrap();
    match expiry {
        Ok(()) => {}
        // When payment acquires the lock first, the worker moves on to
        // handoff. Delivery is denied until a matching Game receipt exists.
        Err(Error::Denied) => {
            let bind = newest_intent(&db, listing, Command::Bind).await;
            assert_eq!(text(&bind.value, "purpose").unwrap(), "BAZAAR_SETTLEMENT");
        }
        Err(error) => panic!("{error:?}"),
    }
    assert_eq!(
        listing_state(&db, listing).await,
        crate::State::AwaitingDelivery
    );
    assert_eq!(portfolio(&db, Uuid::nil()).await, (0, 0));
    assert_eq!(portfolio(&db, uid("13")).await, (0, 100));
    let (sales, annulments): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM bazaar_settlements WHERE listing_id=$1),
                (SELECT count(*) FROM bazaar_auction_annulments WHERE listing_id=$1)",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!((sales, annulments), (1, 0));
    db.end().await;
}

#[tokio::test]
async fn tibia_expiry_wins_when_wallet_lock_delays_manual_payment_past_deadline() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    authorize_buyer(&db).await;
    fund(&db, uid("13"), 13).await;
    coin_bid(&db, listing, uid("13"), 121).await.unwrap();
    let end = close(&db, listing, 72 * 3600 - 2).await;
    fund(&db, uid("13"), 87).await;

    let mut blocker = db.pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM wallet_accounts WHERE account_id=$1 FOR UPDATE",
    )
    .bind(uid("13"))
    .fetch_one(&mut *blocker)
    .await
    .unwrap();
    let runtime = db.runtime.clone();
    let manual = tokio::spawn(async move {
        runtime
            .control(
                uid("13"),
                buyer_session_hash(),
                listing,
                Uuid::now_v7(),
                "pay",
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_locks
                 WHERE NOT granted AND $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let runtime = db.runtime.clone();
    let expiry = tokio::spawn(async move { runtime.advance(listing).await });
    sqlx::query("SELECT pg_sleep_until($1)")
        .bind(end + time::Duration::hours(72))
        .execute(&mut *blocker)
        .await
        .unwrap();
    blocker.commit().await.unwrap();

    assert!(matches!(manual.await.unwrap(), Err(Error::Denied)));
    expiry.await.unwrap().unwrap();
    assert_eq!(portfolio(&db, uid("13")).await, (87, 0));
    let outcomes: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM bazaar_settlements WHERE listing_id=$1),
                (SELECT count(*) FROM bazaar_auction_annulments WHERE listing_id=$1)",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(outcomes, (0, 1));
    db.end().await;
}

#[tokio::test]
async fn tibia_flag_off_keeps_full_maximum_for_existing_listing() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (mut db, listing, _) = tibia_fixture(false, false).await;
    std::sync::Arc::make_mut(&mut db.runtime.config).tibia_funding = true;
    fund(&db, uid("13"), 13).await;
    assert!(matches!(
        coin_bid(&db, listing, uid("13"), 121).await,
        Err(Error::Denied)
    ));
    assert_eq!(portfolio(&db, uid("13")).await, (13, 0));
    fund(&db, uid("13"), 108).await;
    coin_bid(&db, listing, uid("13"), 121).await.unwrap();
    assert_eq!(portfolio(&db, uid("13")).await, (0, 121));
    close(&db, listing, 1).await;
    assert_eq!(
        listing_state(&db, listing).await,
        crate::State::AwaitingDelivery
    );
    let windows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM bazaar_auction_payment_windows WHERE listing_id=$1",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(windows, 0);
    db.end().await;
}
