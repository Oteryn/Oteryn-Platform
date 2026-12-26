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

async fn prepare_activation(db: &BrowserFixture, listing: Uuid) -> String {
    let character: Uuid =
        sqlx::query_scalar("SELECT asset_id FROM bazaar_authority_assets WHERE listing_id=$1")
            .bind(listing)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let original = decode(vector("locked_character_snapshot").as_bytes(), 262144).unwrap();
    let payload = String::from_utf8(canonical::encode(original.get("snapshot").unwrap()).unwrap())
        .unwrap()
        .replace(&uid("30").to_string(), &listing.to_string())
        .replace(&uid("31").to_string(), &character.to_string());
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
        character,
        uid("32"),
    );
    committed_fact(db.runtime.authority(), &mut tx, &lock, &data, now).await;
    publish_character_status(
        db,
        &mut tx,
        (listing, character, &hash),
        "locked",
        lock_operation,
        ("1", "1"),
        now,
    )
    .await;
    tx.commit().await.unwrap();
    record_character_handoff(db, listing, &hash, (uid("11"), uid("40")), "locked", "2").await;
    hash
}

async fn activate(db: &BrowserFixture, listing: Uuid) -> String {
    let hash = prepare_activation(db, listing).await;
    db.runtime.tick().await.unwrap();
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
    issue_buyer_session(db, BUYER_SESSION_TOKEN, true)
        .await
        .unwrap();
}

async fn issue_buyer_session(
    db: &BrowserFixture,
    token: &str,
    sudo: bool,
) -> Result<[u8; 32], sqlx::Error> {
    let hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                                  idle_expires_at,absolute_expires_at,sudo_until,authorization_generation)
         SELECT $1,id,repeat('c',64),'fixture',now()+interval '1 hour',now()+interval '1 day',
                CASE WHEN $3 THEN now()+interval '15 minutes' END,native_security_generation
         FROM accounts WHERE id=$2 RETURNING account_id",
    )
    .bind(hash.as_slice())
    .bind(uid("13"))
    .bind(sudo)
    .fetch_one(&db.pool)
    .await?;
    Ok(hash)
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

#[tokio::test]
async fn winner_can_confirm_open_payment_after_projection_rebuild() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (mut db, listing, _) = tibia_fixture(true, false).await;
    let buyer = uid("13");
    fund(&db, buyer, 13).await;
    coin_bid(&db, listing, buyer, 121).await.unwrap();
    recovery_tests::recover_character(&mut db, listing).await;
    let end = close(&db, listing, 1).await;
    fund(&db, buyer, 87).await;
    authorize_buyer(&db).await;
    let deadline = end + time::Duration::hours(72);
    assert_buyer_payment_page(&db, listing, deadline).await;
    for path in ["/en/bazaar", "/en/account/bazaar"] {
        let (status, html) = buyer_page_response(&db, path).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(html.contains("<dd>87 Coins</dd>"));
        assert!(
            html.contains(
                &deadline
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap()
            )
        );
        assert!(html.contains(r#"name="action" value="pay""#));
        assert!(html.contains(&format!(r#"name="_csrf" value="{}""#, "c".repeat(64))));
    }
    pay(&db, listing).await.unwrap();
    assert_eq!(
        listing_state(&db, listing).await,
        crate::State::AwaitingDelivery
    );
    assert_eq!(portfolio(&db, buyer).await, (0, 100));
    db.end().await;
}

#[tokio::test]
async fn r3_manual_payment_can_retry_after_escrow_proof_recovers() {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, true).await;
    let buyer = uid("13");
    fund(&db, buyer, 13).await;
    coin_bid(&db, listing, buyer, 121).await.unwrap();
    let end = close(&db, listing, 1).await;
    assert!(awaiting_payment(&db, listing).await);
    fund(&db, buyer, 87).await;
    authorize_buyer(&db).await;

    // Simulate an interruption of the current escrow proof at the materialized watermark.
    let watermark: String = sqlx::query_scalar(
        "DELETE FROM bazaar_game_projections WHERE kind='WATERMARK' RETURNING canonical_body",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let html = buyer_listing_html(&db, listing).await;
    let deadline = (end + time::Duration::hours(72))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    assert!(html.contains("<dd>87 Coins</dd>"));
    assert!(html.contains(&format!(r#"<time datetime="{deadline}">{deadline}</time>"#)));
    assert!(!html.contains(r#"name="action" value="pay""#));
    let request = Uuid::now_v7();
    let app = db.runtime.browser_router();
    let post = |csrf: String| {
        let mut post = Request::post(format!("/en/account/bazaar/{listing}/control"))
            .header(
                "cookie",
                format!("{}={BUYER_SESSION_TOKEN}", oteryn_web::session::COOKIE_NAME),
            )
            .header("origin", "https://portal.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&request_id={request}&action=pay"
            )))
            .unwrap();
        post.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                12345,
            ))));
        app.clone().oneshot(post)
    };
    assert_eq!(
        post("invalid".into()).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post("c".repeat(64)).await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(awaiting_payment(&db, listing).await);
    assert_eq!(portfolio(&db, buyer).await, (87, 13));
    assert_eq!(available(&db).await, 50, "seller deposit stays held");
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM bazaar_auction_funding_failures WHERE listing_id=$1)",
        )
        .bind(listing)
        .fetch_one(&db.pool)
        .await
        .unwrap()
    );

    let mut tx = db.pool.begin().await.unwrap();
    let now = runtime::now(&mut tx).await.unwrap();
    Outbox {
        settings: Settings {
            preparation_enabled: true,
            game_enabled: false,
        },
    }
    .ingest(
        &mut tx,
        &db.runtime.authority().config.projection_authority,
        watermark.as_bytes(),
        now,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    for _ in 0..2 {
        assert_eq!(
            post("c".repeat(64)).await.unwrap().status(),
            StatusCode::SEE_OTHER
        );
    }
    assert_eq!(
        listing_state(&db, listing).await,
        crate::State::AwaitingDelivery
    );
    assert_eq!(portfolio(&db, buyer).await, (0, 100));
    db.end().await;
}

#[tokio::test]
async fn r3_legacy_coin_auction_closes_after_projection_rebuild() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (mut db, listing, _) = tibia_fixture(false, false).await;
    let buyer = uid("13");
    fund(&db, buyer, 150).await;
    coin_bid(&db, listing, buyer, 121).await.unwrap();

    recovery_tests::recover_character(&mut db, listing).await;
    let (_, catalogue) = db.get("/en/bazaar").await;
    assert!(!catalogue.contains(&listing.to_string()));
    assert!(matches!(
        coin_bid(&db, listing, buyer, 130).await,
        Err(Error::Unavailable)
    ));

    close(&db, listing, 1).await;
    assert_eq!(
        listing_state(&db, listing).await,
        crate::State::AwaitingDelivery
    );
    let settlement: (Uuid, i64) =
        sqlx::query_as("SELECT buyer,amount FROM bazaar_settlements WHERE listing_id=$1")
            .bind(listing)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(settlement, (buyer, 100));
    assert_eq!(portfolio(&db, buyer).await, (29, 121));
    db.end().await;
}

#[tokio::test]
async fn tibia_manual_payment_retries_after_stale_watermark() {
    use axum::{
        body::Body,
        extract::ConnectInfo,
        http::{Request, StatusCode, header},
    };
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    let buyer = uid("13");
    fund(&db, buyer, 13).await;
    coin_bid(&db, listing, buyer, 121).await.unwrap();
    close(&db, listing, 1).await;
    assert!(awaiting_payment(&db, listing).await);
    fund(&db, buyer, 87).await;
    authorize_buyer(&db).await;

    let app = db.runtime.browser_router();
    let request_id = Uuid::now_v7();
    let post = || {
        let request = Request::post(format!("/en/account/bazaar/{listing}/control"))
            .extension(ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                12345,
            ))))
            .header(
                header::COOKIE,
                format!("{}={BUYER_SESSION_TOKEN}", oteryn_web::session::COOKIE_NAME),
            )
            .header(header::ORIGIN, "https://portal.test")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "request_id={request_id}&action=pay&_csrf={}",
                "c".repeat(64)
            )))
            .unwrap();
        app.clone().oneshot(request)
    };

    sqlx::query("UPDATE web_sessions SET sudo_until=NULL WHERE id_hash=$1")
        .bind(buyer_session_hash().as_slice())
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(post().await.unwrap().status(), StatusCode::FORBIDDEN);
    assert_eq!(portfolio(&db, buyer).await, (87, 13));
    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '15 minutes' WHERE id_hash=$1")
        .bind(buyer_session_hash().as_slice())
        .execute(&db.pool)
        .await
        .unwrap();

    let mut tx = db.pool.begin().await.unwrap();
    stale_watermark(db.runtime.authority(), &mut tx).await;
    tx.commit().await.unwrap();
    assert_eq!(
        post().await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(portfolio(&db, buyer).await, (87, 13));
    let (failed, cancelling): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM bazaar_auction_funding_failures WHERE listing_id=$1),
                cancel_requested FROM bazaar_authority_assets WHERE listing_id=$1",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!((failed, cancelling), (false, false));

    let mut tx = db.pool.begin().await.unwrap();
    let now = runtime::now(&mut tx).await.unwrap();
    let watermark = format!(
        r#"{{"contract_version":2,"operation":"PublishBazaarWatermarkV1","source_authority":"oteryn:game:primary","projection_epoch":"3","complete_through":"{now}","observed_at":"{now}"}}"#
    );
    publish_fixture_projection(&db, &mut tx, &watermark, now).await;
    tx.commit().await.unwrap();
    assert_eq!(post().await.unwrap().status(), StatusCode::SEE_OTHER);
    assert_eq!(post().await.unwrap().status(), StatusCode::SEE_OTHER);
    assert_eq!(
        listing_state(&db, listing).await,
        crate::State::AwaitingDelivery
    );
    assert_eq!(portfolio(&db, buyer).await, (0, 100));
    db.end().await;
}

async fn assert_buyer_payment_page(
    db: &BrowserFixture,
    listing: Uuid,
    deadline: time::OffsetDateTime,
) {
    let html = buyer_listing_html(db, listing).await;
    let deadline = deadline
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    assert!(html.contains("<dd>87 Coins</dd>"));
    assert!(html.contains(&format!(r#"<time datetime="{deadline}">{deadline}</time>"#)));
    assert!(html.contains(r#"name="action" value="pay""#));
}

async fn buyer_listing_html(db: &BrowserFixture, listing: Uuid) -> String {
    let (status, body) = buyer_listing_response(db, listing, "en").await;
    assert_eq!(status, axum::http::StatusCode::OK);
    body
}

async fn buyer_listing_response(
    db: &BrowserFixture,
    listing: Uuid,
    locale: &str,
) -> (axum::http::StatusCode, String) {
    buyer_page_response(db, &format!("/{locale}/bazaar/{listing}")).await
}

async fn buyer_page_response(db: &BrowserFixture, path: &str) -> (axum::http::StatusCode, String) {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, header},
    };
    use tower::ServiceExt;

    let request = Request::builder()
        .uri(path)
        .header(
            header::COOKIE,
            format!("{}={BUYER_SESSION_TOKEN}", oteryn_web::session::COOKIE_NAME),
        )
        .body(Body::empty())
        .unwrap();
    let response = db.runtime.browser_router().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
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
    let end = close(&db, listing, 72 * 3600 - 3).await;
    assert!(awaiting_payment(&db, listing).await);
    authorize_buyer(&db).await;
    fund(&db, uid("13"), 87).await;
    wait_for_deadline(&db, end).await;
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
    let seller = character_sale_session(&db, uid("11")).await;
    for (lang, label) in [("en", "Reserve lost"), ("pl", "Utracona rezerwa")] {
        let (status, html) = buyer_listing_response(&db, listing, lang).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(html.contains(label));
        assert!(html.contains("<dd>13 "));
        assert!(!html.contains(r#"value="pay""#));
        let (status, owner) = character_sale_get(
            &db.runtime.browser_router(),
            format!("/{lang}/bazaar/{listing}"),
            &seller,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(!owner.contains(label));
    }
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

async fn purchase_lot(db: &BrowserFixture, account: Uuid, amount: i64, hold: i16) -> Uuid {
    fund(db, account, amount).await;
    let purchase = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wallet_purchase_lots
         (purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,
          sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
         SELECT $1,$2,id,'fixture',$1::text,'fixture:card',false,
                now(),now()+$4::smallint*interval '24 hours',$4,'fixture',$3,$3
         FROM wallet_operations WHERE account_id=$2 ORDER BY id DESC LIMIT 1",
    )
    .bind(purchase)
    .bind(account)
    .bind(amount)
    .bind(hold)
    .execute(&db.pool)
    .await
    .unwrap();
    purchase
}

#[tokio::test]
async fn postgres_character_browser_bid_on_legacy_listing_respects_retained_lots() {
    use axum::http::StatusCode;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    let buyer = uid("13");
    let request = Uuid::now_v7();
    let pending = purchase_lot(&db, buyer, 150, 30).await;
    assert_eq!(
        db.bid_on(listing, 121, request).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(portfolio(&db, buyer).await, (150, 0));
    assert_eq!(lot_remaining(&db, pending).await, 150);

    let mature = purchase_lot(&db, buyer, 13, 0).await;
    assert_eq!(
        db.bid_on(listing, 121, request).await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        db.bid_on(listing, 121, request).await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        db.bid_on(listing, 131, Uuid::now_v7()).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(portfolio(&db, buyer).await, (150, 13));
    assert_eq!(lot_remaining(&db, mature).await, 0);
    assert_eq!(lot_remaining(&db, pending).await, 150);
    db.end().await;
}

#[tokio::test]
async fn tibia_maturity_refuses_pending_bid() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    let buyer = uid("13");
    purchase_lot(&db, buyer, 150, 30).await;
    assert!(matches!(
        coin_bid(&db, listing, buyer, 121).await,
        Err(Error::CoinsPendingMaturity)
    ));
    assert_eq!(portfolio(&db, buyer).await, (150, 0));
    db.end().await;
}

#[tokio::test]
async fn tibia_maturity_close_uses_only_mature_lots() {
    // Existing listings use the supported handoff wire and fund new coins
    // from retained lots. New maturity listings need a different peer codec.
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, hash) = tibia_fixture(true, false).await;
    let buyer = uid("13");
    let pending = purchase_lot(&db, buyer, 150, 30).await;
    let mature = purchase_lot(&db, buyer, 100, 0).await;
    coin_bid(&db, listing, buyer, 121).await.unwrap();
    let remaining = |id| {
        sqlx::query_scalar::<_, i64>(
            "SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1",
        )
        .bind(id)
        .fetch_one(&db.pool)
    };
    assert_eq!(remaining(mature).await.unwrap(), 87);
    close(&db, listing, 1).await;
    assert_eq!(
        listing_state(&db, listing).await,
        crate::State::AwaitingDelivery
    );
    assert_eq!(remaining(mature).await.unwrap(), 0);
    assert_eq!(remaining(pending).await.unwrap(), 150);
    character_handoff(&db, listing, &hash, (uid("40"), buyer), "DELIVERED", "3").await;
    let proceeds: (i64, i64, i64, bool) = sqlx::query_as(
        "SELECT sum(a.gross)::bigint,sum(a.net)::bigint,sum(a.gross-a.net)::bigint,
                bool_and(s.matures_at=p.matures_at AND s.remaining=a.net)
         FROM wallet_bazaar_sale_allocations a
         JOIN wallet_purchase_lots s ON s.purchase_id=a.seller_lot_id
         JOIN wallet_purchase_lots p ON p.purchase_id=a.purchase_id
         WHERE a.purchase_id=$1",
    )
    .bind(mature)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(proceeds, (100, 90, 10, true));
    assert_eq!(listing_state(&db, listing).await, crate::State::Completed);
    db.end().await;
}

#[tokio::test]
async fn review_suspended_seller_cannot_cause_forfeit() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    fund(&db, uid("13"), 150).await;
    coin_bid(&db, listing, uid("13"), 121).await.unwrap();
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(uid("11"))
        .execute(&db.pool)
        .await
        .unwrap();
    close(&db, listing, 72 * 3600 + 1).await;
    db.runtime.advance(listing).await.unwrap();
    assert_eq!(portfolio(&db, uid("13")).await, (150, 0));
    assert_eq!(portfolio(&db, Uuid::nil()).await, (0, 0));
    db.end().await;
}

#[tokio::test]
async fn review_seller_capacity_failure_during_payment_window_cannot_forfeit() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    fund(&db, uid("13"), 13).await;
    coin_bid(&db, listing, uid("13"), 121).await.unwrap();
    let end = close(&db, listing, 72 * 3600 - 3).await;
    fund(&db, uid("11"), oteryn_wallet::MAX_BALANCE - 100).await;
    fund(&db, uid("13"), 87).await;
    wait_for_deadline(&db, end).await;
    db.runtime.advance(listing).await.unwrap();
    assert_eq!(portfolio(&db, uid("13")).await, (100, 0));
    assert_eq!(portfolio(&db, Uuid::nil()).await, (0, 0));
    db.end().await;
}

#[tokio::test]
async fn review_recovery_after_payment_defers_first_handoff() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    let buyer = uid("13");
    fund(&db, buyer, 150).await;
    coin_bid(&db, listing, buyer, 121).await.unwrap();
    close(&db, listing, 1).await;
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 VALUES($1,'identity.password_reset_completed','password-reset','null','null',$2)",
    )
    .bind(buyer)
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .unwrap();
    let _ = db.runtime.advance(listing).await;
    assert!(!sqlx::query_scalar::<_,bool>(
        "SELECT EXISTS(SELECT 1 FROM bazaar_all_transfers WHERE listing_id=$1 AND purpose='BAZAAR_SETTLEMENT')",
    ).bind(listing).fetch_one(&db.pool).await.unwrap());
    assert_eq!(portfolio(&db, buyer).await, (50, 100));
    db.end().await;
}

#[tokio::test]
async fn review_expiry_commits_without_character_publication_lock() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    fund(&db, uid("13"), 13).await;
    coin_bid(&db, listing, uid("13"), 121).await.unwrap();
    let end = close(&db, listing, 72 * 3600 - 3).await;
    wait_for_deadline(&db, end).await;
    let mut receipt = db.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
        .execute(&mut *receipt)
        .await
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        db.runtime.advance(listing),
    )
    .await;
    receipt.rollback().await.unwrap();
    result.unwrap().unwrap();
    assert_eq!(portfolio(&db, Uuid::nil()).await, (13, 0));
    db.end().await;
}

#[tokio::test]
async fn review_payment_request_cannot_be_reused_for_another_auction() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, first, _) = tibia_fixture(true, false).await;
    let second = create(&db, auction(uid("61"))).await.unwrap();
    activate(&db, second).await;
    fund(&db, uid("13"), 26).await;
    for listing in [first, second] {
        coin_bid(&db, listing, uid("13"), 121).await.unwrap();
        close(&db, listing, 1).await;
        assert!(awaiting_payment(&db, listing).await);
    }
    authorize_buyer(&db).await;
    fund(&db, uid("13"), 174).await;
    let key = Uuid::now_v7();
    let pay = |listing| {
        db.runtime
            .control(uid("13"), buyer_session_hash(), listing, key, "pay")
    };
    pay(first).await.unwrap();
    pay(first).await.unwrap();
    assert!(matches!(pay(second).await, Err(Error::Conflict)));
    assert_eq!(portfolio(&db, uid("13")).await, (87, 113));
    db.end().await;
}

#[tokio::test]
async fn review_deposit_refund_restores_lots_and_uses_stable_uuidv7() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = fixture(100).await;
    let seller = uid("11");
    create(&db, auction(uid("61"))).await.unwrap();
    let purchase = purchase_lot(&db, seller, 50, 0).await;
    let listing = create(&db, auction(uid("31"))).await.unwrap();
    assert_eq!(lot_remaining(&db, purchase).await, 0);
    let mut tx = db.pool.begin().await.unwrap();
    let refund = super::super::listing_deposit::refund(&mut tx, listing)
        .await
        .unwrap()
        .unwrap();
    let replay = super::super::listing_deposit::refund(&mut tx, listing)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1",
        )
        .bind(purchase)
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        50
    );
    assert_eq!(refund.get_version_num(), 7);
    assert_eq!(replay, refund);
    db.end().await;
}

#[tokio::test]
async fn review_winner_sees_applied_reserve() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    fund(&db, uid("13"), 13).await;
    coin_bid(&db, listing, uid("13"), 121).await.unwrap();
    let end = close(&db, listing, 1).await;
    authorize_buyer(&db).await;
    assert_buyer_payment_page(&db, listing, end + time::Duration::hours(72)).await;
    let html = buyer_auction_html(&db, listing, BUYER_SESSION_TOKEN).await;
    assert!(html.contains("Bid reserve applied"));
    assert!(html.contains("<dd>13 Coins</dd>"));
    db.end().await;
}

async fn buyer_auction_html(db: &BrowserFixture, listing: Uuid, token: &str) -> String {
    let request = axum::http::Request::builder()
        .uri(format!("/en/bazaar/{listing}"))
        .header(
            axum::http::header::COOKIE,
            format!("{}={token}", oteryn_web::session::COOKIE_NAME),
        )
        .body(axum::body::Body::empty())
        .unwrap();
    let response = tower::ServiceExt::oneshot(db.runtime.browser_router(), request)
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), 128 * 1024)
        .await
        .unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

#[tokio::test]
async fn review_automatic_payment_shows_excess_reserve_released() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    fund(&db, uid("13"), 150).await;
    coin_bid(&db, listing, uid("13"), 1200).await.unwrap();
    close(&db, listing, 1).await;
    authorize_buyer(&db).await;
    let html = buyer_auction_html(&db, listing, BUYER_SESSION_TOKEN).await;
    assert!(html.contains("Excess bid reserve released"));
    assert!(html.contains("<dd>20 Coins</dd>"));
    assert!(html.contains("<dd>100 Coins</dd>"));
    assert!(!html.contains("Amount due"));
    db.end().await;
}
async fn wait_for_deadline(db: &BrowserFixture, end: time::OffsetDateTime) {
    sqlx::query("SELECT pg_sleep_until($1)")
        .bind(end + time::Duration::hours(72))
        .execute(&db.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn review_item_bid_refuses_immature_lot_and_preserves_balance() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = BrowserFixture::new().await;
    let listing = uid("20");
    let buyer = uid("13");
    sqlx::query("UPDATE bazaar_listings SET mature_coin_funding=true WHERE id=$1")
        .bind(listing)
        .execute(&db.pool)
        .await
        .unwrap();
    let lot = purchase_lot(&db, buyer, 10_000, 30).await;
    assert!(matches!(
        coin_bid(&db, listing, buyer, 10_000).await,
        Err(Error::CoinsPendingMaturity)
    ));
    assert_eq!(lot_remaining(&db, lot).await, 10_000);
    assert_eq!(portfolio(&db, buyer).await, (10_000, 0));
    db.end().await;
}

async fn lot_remaining(db: &BrowserFixture, lot: Uuid) -> i64 {
    sqlx::query_scalar("SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1")
        .bind(lot)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn tibia_maturity_manual_payment_waits_for_eligible_funds_and_forfeit_uses_original_lot() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    let buyer = uid("13");
    let mature = purchase_lot(&db, buyer, 13, 0).await;
    let pending = purchase_lot(&db, buyer, 100, 30).await;
    coin_bid(&db, listing, buyer, 121).await.unwrap();
    let end = close(&db, listing, 72 * 3600 - 5).await;
    assert!(awaiting_payment(&db, listing).await);
    authorize_buyer(&db).await;
    assert!(matches!(
        pay(&db, listing).await,
        Err(Error::CoinsPendingMaturity)
    ));
    assert_eq!(lot_remaining(&db, pending).await, 100);
    wait_for_deadline(&db, end).await;
    db.runtime.advance(listing).await.unwrap();
    assert_eq!(portfolio(&db, buyer).await, (100, 0));
    let allocated: (Uuid, i64) = sqlx::query_as(
        "SELECT a.purchase_id,a.coins FROM bazaar_auction_annulments n
         JOIN wallet_lot_allocations a ON a.operation_id=n.forfeit_operation WHERE n.listing_id=$1",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(allocated, (mature, 13));
    db.end().await;
}

#[tokio::test]
async fn tibia_maturity_trusted_zero_hold_purchase_funds_bid() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    let buyer = uid("13");
    authorize_buyer(&db).await;
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("UPDATE accounts SET created_at=now()-interval '100 days' WHERE id=$1")
        .bind(buyer)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(buyer)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(buyer)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    for _ in 0..3 {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                     VALUES($1,$2,'fixture',$1::uuid::text,499,'EUR','succeeded')")
            .bind(id).bind(buyer).execute(&mut *tx).await.unwrap();
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'top_up',$2,50)",
        )
        .bind(id)
        .bind(buyer)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("INSERT INTO wallet_purchase_lots
                     (purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,sandbox,
                      purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
                     VALUES($1,$2,$1,'fixture',$1::uuid::text,'fixture:card',false,
                            now()-interval '31 days',now()-interval '1 day',30,'fixture',50,0)")
            .bind(id).bind(buyer).execute(&mut *tx).await.unwrap();
    }
    let id = Uuid::now_v7();
    let now: time::OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let capture = id.to_string();
    let lot = oteryn_wallet::PurchaseLot::decide_in(
        &mut tx,
        buyer,
        oteryn_wallet::PurchaseCapture {
            purchase_id: id,
            provider: "fixture",
            capture_id: &capture,
            method_code: "fixture:card",
            purchased_at: now,
            sandbox: false,
        },
        oteryn_wallet::PurchasePolicy {
            revision: "fixture",
            hold_days: 30,
            trust_age_days: 90,
            trust_purchases: 3,
            trusted_at_quote: true,
            method_allows_trust: true,
        },
    )
    .await
    .unwrap();
    // Seed the gross purchase credit so recording the lot owns the receipt.
    sqlx::query(
        "WITH credit AS (
             INSERT INTO wallet_operations(id,kind,account_id,amount)
             VALUES($1,'top_up',$2,100) RETURNING id,account_id,amount
         )
         INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
         SELECT uuidv7(),id,account_id,amount,0 FROM credit",
    )
    .bind(id)
    .bind(buyer)
    .execute(&mut *tx)
    .await
    .unwrap();
    lot.record_in(&mut tx, id).await.unwrap();
    tx.commit().await.unwrap();
    let hold_days: i16 =
        sqlx::query_scalar("SELECT hold_days FROM wallet_purchase_lots WHERE purchase_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(hold_days, 0);
    coin_bid(&db, listing, buyer, 121).await.unwrap();
    assert_eq!(lot_remaining(&db, id).await, 87);
    db.end().await;
}

#[tokio::test]
async fn review_window_opened_after_deadline_returns_the_bid_reserve() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    let buyer = uid("13");
    fund(&db, buyer, 13).await;
    coin_bid(&db, listing, buyer, 121).await.unwrap();
    close(&db, listing, 72 * 3600 + 1).await;
    assert_eq!(portfolio(&db, buyer).await, (13, 0));
    assert_eq!(portfolio(&db, Uuid::nil()).await, (0, 0));
    let reason: String = sqlx::query_scalar(
        "SELECT reason FROM bazaar_auction_funding_failures WHERE listing_id=$1",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(reason, "window_unavailable");
    authorize_buyer(&db).await;
    for path in ["/en/account/bazaar".into(), format!("/en/bazaar/{listing}")] {
        let (status, html) = buyer_page_response(&db, &path).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(html.contains("Payment could not be arranged"));
        assert!(html.contains("<dd>13 Coins</dd>"));
        assert!(!html.contains("Reserve lost"));
        assert!(!html.contains(r#"value="pay""#));
    }
    db.end().await;
}

fn run_with_scoped_authorization(test_name: &str) -> Result<bool, Box<dyn std::error::Error>> {
    if oteryn_wallet::op_auth::enabled() {
        return Ok(false);
    }
    let module = module_path!()
        .split_once("::")
        .map_or(module_path!(), |(_, suffix)| suffix);
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", &format!("{module}::{test_name}")])
        .env("OTERYN_COIN_OP_AUTH_ENABLED", "true")
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("running 1 test"),
        "{stdout}"
    );
    Ok(true)
}

async fn confirm(
    pool: &sqlx::PgPool,
    binding: &oteryn_wallet::op_auth::Binding<'_>,
    hash: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    use oteryn_wallet::op_auth::{self, Challenge};

    let mut tx = pool.begin().await?;
    assert_eq!(
        op_auth::prepare_in(&mut tx, binding, hash).await?,
        Challenge::Email
    );
    tx.commit().await?;
    let code: String = sqlx::query_scalar(
        "SELECT split_part(text_body,'Code: ',2) FROM email_outbox
         WHERE account_id=$1 AND text_body LIKE '%'||$2::uuid::text||'%'",
    )
    .bind(binding.sender)
    .bind(binding.operation)
    .fetch_one(pool)
    .await?;
    let mut tx = pool.begin().await?;
    assert_eq!(
        op_auth::prepare_in(&mut tx, binding, hash).await?,
        Challenge::Email
    );
    assert!(op_auth::approve_in(&mut tx, binding, hash, Some(code.parse()?), false).await?);
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_scoped_bid_and_email_winner_payment() -> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    if run_with_scoped_authorization("postgres_scoped_bid_and_email_winner_payment")? {
        return Ok(());
    }

    async fn post(
        db: &BrowserFixture,
        path: &str,
        token: &str,
        form: &str,
    ) -> Result<StatusCode, Box<dyn std::error::Error>> {
        let mut request = Request::post(path)
            .header(
                "cookie",
                format!("{}={token}", oteryn_web::session::COOKIE_NAME),
            )
            .header("origin", "https://portal.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf={}&{form}", "c".repeat(64))))?;
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                12345,
            ))));
        Ok(db.runtime.browser_router().oneshot(request).await?.status())
    }

    use oteryn_wallet::op_auth::{Binding, Effect};

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (db, listing, _) = tibia_fixture(true, false).await;
    let (buyer, seller, character) = (uid("13"), uid("11"), uid("14"));
    fund(&db, buyer, 13).await;
    let hash = buyer_session_hash();
    // A sudo session would have admitted the old payment. The transaction
    // must require the operation proof even with both sudo and MFA.
    authorize_buyer(&db).await;
    let bid = Uuid::now_v7();
    assert!(
        db.runtime
            .bid_with_session(buyer, listing, 121, character, bid, Some(&hash))
            .await
            .is_err()
    );
    assert_eq!(portfolio(&db, buyer).await, (13, 0));
    sqlx::query("DELETE FROM account_mfa_totp WHERE account_id=$1")
        .bind(buyer)
        .execute(&db.pool)
        .await?;
    // MFA removal invalidates the original session. Sign in for the email proof.
    let bid_token = "e".repeat(64);
    let hash = issue_buyer_session(&db, &bid_token, false).await?;
    let bid_context = format!("{listing}:{character}");
    confirm(
        &db.pool,
        &Binding {
            operation: bid,
            effect: Effect::BazaarBid,
            sender: buyer,
            recipient: seller,
            amount: 121,
            context: &bid_context,
        },
        &hash,
    )
    .await?;
    assert!(
        db.runtime
            .bid_with_session(buyer, listing, 122, character, bid, Some(&hash))
            .await
            .is_err()
    );
    assert!(matches!(
        db.runtime.bid(buyer, listing, 121, character, bid).await,
        Err(Error::Denied)
    ));
    assert_eq!(portfolio(&db, buyer).await, (13, 0));

    let other_token = "a".repeat(64);
    issue_buyer_session(&db, &other_token, false).await?;
    let bid_path = format!("/en/account/bazaar/{listing}/bids");
    let bid_form = format!("request_id={bid}&maximum=121&buyer_character_id={character}");
    let wrong_session = post(&db, &bid_path, &other_token, &bid_form).await?;
    let wrong_session_balance = portfolio(&db, buyer).await;
    let invalid_form = format!(
        "request_id={}&maximum=121&buyer_character_id={character}",
        Uuid::nil()
    );
    assert_eq!(
        post(&db, &bid_path, &bid_token, &invalid_form).await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (consumed, recorded): (bool, bool) = sqlx::query_as(
        "SELECT consumed_at IS NOT NULL,
                EXISTS(SELECT FROM bazaar_authority_bid_requests WHERE request_id=$1)
         FROM wallet_op_authorizations WHERE operation_id=$1",
    )
    .bind(bid)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!((consumed, recorded), (false, false));
    assert_eq!(portfolio(&db, buyer).await, (13, 0));
    assert_eq!(
        post(&db, &bid_path, &bid_token, &bid_form).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(&db, &bid_path, &other_token, &bid_form).await?,
        StatusCode::SEE_OTHER
    );
    db.runtime.bid(buyer, listing, 121, character, bid).await?;
    assert_eq!(portfolio(&db, buyer).await, (0, 13));
    let recorded: Uuid = sqlx::query_scalar(
        "SELECT funding_authorization FROM bazaar_authority_bid_requests WHERE request_id=$1",
    )
    .bind(bid)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(recorded, bid);
    let changed_form = format!("request_id={bid}&maximum=122&buyer_character_id={character}");
    assert_eq!(
        post(&db, &bid_path, &other_token, &changed_form).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(portfolio(&db, buyer).await, (0, 13));

    close(&db, listing, 1).await;
    assert!(awaiting_payment(&db, listing).await);
    fund(&db, buyer, 100).await;
    sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true)")
        .bind(buyer)
        .bind([0u8; 32].as_slice())
        .execute(&db.pool)
        .await?;
    let sudo_token = "f".repeat(64);
    let sudo_hash = issue_buyer_session(&db, &sudo_token, true).await?;
    let payment = Uuid::now_v7();
    let status = post(
        &db,
        &format!("/en/account/bazaar/{listing}/control"),
        &sudo_token,
        &format!("request_id={payment}&action=pay"),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "session sudo must not admit payment"
    );
    assert!(
        db.runtime
            .pay_auction_with_authorization(buyer, sudo_hash, listing, payment, true)
            .await
            .is_err()
    );
    assert_eq!(portfolio(&db, buyer).await, (100, 13));
    sqlx::query("DELETE FROM account_mfa_totp WHERE account_id=$1")
        .bind(buyer)
        .execute(&db.pool)
        .await?;
    let payment_token = "7".repeat(64);
    let hash = issue_buyer_session(&db, &payment_token, false).await?;

    let (reservation, price, remaining): (Uuid, i64, i64) = sqlx::query_as(
        "SELECT reservation,price,price-original_reserve FROM bazaar_auction_payment_windows WHERE listing_id=$1",
    ).bind(listing).fetch_one(&db.pool).await?;
    let context = format!("{listing}:{reservation}:{price}");
    let payment_binding = Binding {
        operation: payment,
        effect: Effect::BazaarPayment,
        sender: buyer,
        recipient: seller,
        amount: remaining,
        context: &context,
    };
    confirm(&db.pool, &payment_binding, &hash).await?;
    assert!(
        db.runtime
            .pay_auction_with_authorization(buyer, hash, listing, bid, true)
            .await
            .is_err()
    );
    assert!(
        db.runtime
            .pay_auction_with_authorization(buyer, [2; 32], listing, payment, true)
            .await
            .is_err()
    );
    db.runtime
        .pay_auction_with_authorization(buyer, hash, listing, payment, true)
        .await?;
    db.runtime
        .pay_auction_with_authorization(buyer, hash, listing, payment, true)
        .await?;
    // An exact operation replay keeps its response across a flag rollback.
    db.runtime
        .pay_auction_with_authorization(buyer, hash, listing, payment, false)
        .await?;
    assert!(
        db.runtime
            .pay_auction_with_authorization(buyer, hash, listing, Uuid::now_v7(), true)
            .await
            .is_err()
    );
    assert_eq!(portfolio(&db, buyer).await, (100 - remaining, price));
    db.end().await;
    assert_eq!(
        wrong_session,
        StatusCode::FORBIDDEN,
        "fresh bid needs the posting session's proof"
    );
    assert_eq!(wrong_session_balance, (13, 0));
    let hash = buyer_session_hash();
    // A legacy bid can precede a window that opens while scoped payments
    // are enabled. That opening decision must survive a subsequent rollback.
    let (db, listing, _) = tibia_fixture(true, false).await;
    authorize_buyer(&db).await;
    fund(&db, buyer, 13).await;
    accept_legacy_core_bid(&db, listing, buyer, Uuid::now_v7()).await?;
    close(&db, listing, 1).await;
    assert!(awaiting_payment(&db, listing).await);
    fund(&db, buyer, 100).await;
    assert!(
        db.runtime
            .pay_auction_with_authorization(buyer, hash, listing, Uuid::now_v7(), false,)
            .await
            .is_err()
    );
    assert_eq!(portfolio(&db, buyer).await, (100, 13));
    db.end().await;
    Ok(())
}

#[tokio::test]
async fn review_coin_auction_wallet_ceiling_at_admission() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    let maximum = oteryn_wallet::MAX_BALANCE;
    let mut input = auction(uid("61"));
    input.starting_bid = maximum + 1;
    let creation = create(&db, input).await;
    fund(&db, uid("13"), maximum / 10 + 1).await;
    let bid = coin_bid(&db, listing, uid("13"), maximum + 1).await;
    assert!(matches!(bid, Err(Error::Invalid)), "{bid:?}");
    assert!(matches!(creation, Err(Error::Invalid)), "{creation:?}");
    coin_bid(&db, listing, uid("13"), maximum).await.unwrap();
    db.end().await;
}

#[tokio::test]
async fn review_existing_unpayable_auction_releases_reserve_at_close_and_expiry() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    for open_before_upgrade in [false, true] {
        let (db, listing, _) = tibia_fixture(true, false).await;
        let buyer = uid("13");
        fund(&db, buyer, 13).await;
        coin_bid(&db, listing, buyer, 121).await.unwrap();
        let price = oteryn_wallet::MAX_BALANCE + 1;
        let elapsed = if open_before_upgrade {
            72 * 3600 + 1
        } else {
            1
        };
        let end: time::OffsetDateTime = sqlx::query_scalar(
            "UPDATE bazaar_listings SET price=$2,leader_max=$2,
                 ends_at=clock_timestamp()-$3*interval '1 second' WHERE id=$1 RETURNING ends_at",
        )
        .bind(listing)
        .bind(price)
        .bind(f64::from(elapsed))
        .fetch_one(&db.pool)
        .await
        .unwrap();
        if open_before_upgrade {
            sqlx::query(
                "INSERT INTO bazaar_auction_payment_windows
                     (listing_id,buyer,reservation,price,original_reserve,deadline,forfeit_key)
                 SELECT id,leader,reservation,price,13,$2,uuidv7() FROM bazaar_listings WHERE id=$1",
            )
            .bind(listing)
            .bind(end + time::Duration::hours(72))
            .execute(&db.pool)
            .await
            .unwrap();
        }
        db.runtime.advance(listing).await.unwrap();
        assert_eq!(portfolio(&db, buyer).await, (13, 0));
        assert_eq!(portfolio(&db, Uuid::nil()).await, (0, 0));
        db.end().await;
    }
}

#[tokio::test]
async fn review_fully_reserved_auction_retries_or_returns_without_forfeit()
-> Result<(), Box<dyn std::error::Error>> {
    if run_with_scoped_authorization(
        "review_fully_reserved_auction_retries_or_returns_without_forfeit",
    )? {
        return Ok(());
    }
    use oteryn_wallet::op_auth::{Binding, Effect};

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let buyer = uid("13");
    let seller = uid("11");
    for clear_hold in [true, false] {
        let (mut db, listing, _) = tibia_fixture(true, false).await;
        std::sync::Arc::make_mut(&mut db.runtime.config).payment_window_hours = 1;
        fund(&db, buyer, 100).await;
        authorize_buyer(&db).await;
        sqlx::query("DELETE FROM account_mfa_totp WHERE account_id=$1")
            .bind(buyer)
            .execute(&db.pool)
            .await?;
        let character = uid("14");
        let key = Uuid::now_v7();
        let hash = issue_buyer_session(&db, &"e".repeat(64), false).await?;
        confirm(
            &db.pool,
            &Binding {
                operation: key,
                effect: Effect::BazaarBid,
                sender: buyer,
                recipient: seller,
                amount: 1000,
                context: &format!("{listing}:{character}"),
            },
            &hash,
        )
        .await?;
        db.runtime
            .bid_with_session(buyer, listing, 1000, character, key, Some(&hash))
            .await?;
        let mut tx = db.pool.begin().await.unwrap();
        oteryn_wallet::freeze_outgoing_in(
            &mut tx,
            Uuid::now_v7(),
            buyer,
            seller,
            "review",
            "Fixture freeze",
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let end = close(&db, listing, if clear_hold { 1 } else { 3597 }).await;
        assert!(awaiting_payment(&db, listing).await);
        assert_eq!(portfolio(&db, buyer).await, (0, 100));
        if clear_hold {
            let mut tx = db.pool.begin().await.unwrap();
            oteryn_wallet::unfreeze_outgoing_in(
                &mut tx,
                Uuid::now_v7(),
                buyer,
                seller,
                "Fixture released",
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        } else {
            let delay = end + time::Duration::hours(1) - time::OffsetDateTime::now_utc();
            tokio::time::sleep((delay + time::Duration::milliseconds(50)).unsigned_abs()).await;
        }
        db.runtime.tick().await?;
        if clear_hold {
            assert_eq!(
                listing_state(&db, listing).await,
                crate::State::AwaitingDelivery
            );
            assert_eq!(portfolio(&db, buyer).await, (0, 100));
        } else {
            assert_eq!(portfolio(&db, buyer).await, (100, 0));
        }
        assert_eq!(portfolio(&db, Uuid::nil()).await, (0, 0));
        db.end().await;
    }
    Ok(())
}

async fn accept_legacy_core_bid(
    db: &BrowserFixture,
    listing: Uuid,
    buyer: Uuid,
    bid: Uuid,
) -> Result<(), crate::Error> {
    let authority = db.runtime.authority().clone();
    let core = crate::Bazaar::new(
        db.pool.clone(),
        PlatformAccounts {
            enabled: true,
            session_hash: None,
        },
        super::coin_ports::CoinReservations {
            authority: authority.clone(),
        },
        authority,
        crate::Flags {
            enabled: true,
            gold_enabled: true,
        },
    );
    core.bid(listing, buyer, 121, &bid.to_string()).await?;
    Ok(())
}

#[tokio::test]
async fn review_rollback_honors_stored_winning_bid_and_payment_proof() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    let (buyer, seller, character) = (uid("13"), uid("11"), uid("14"));
    let hash = buyer_session_hash();
    authorize_buyer(&db).await;
    fund(&db, buyer, 150).await;
    let bid = Uuid::now_v7();
    accept_legacy_core_bid(&db, listing, buyer, bid)
        .await
        .unwrap();
    // Restore the durable rows produced by a scoped bid before a password
    // change and restart with the flag disabled.
    sqlx::query(
        "INSERT INTO wallet_op_authorizations
             (operation_id,effect,sender_id,recipient_id,amount,context,session_hash,
              security_generation,factor,expires_at,verified_at,consumed_at)
         SELECT $1,'bazaar_bid',$2,$3,121,$4,$5,native_security_generation,
                'totp',now()+interval '1 hour',now(),now() FROM accounts WHERE id=$2",
    )
    .bind(bid)
    .bind(buyer)
    .bind(seller)
    .bind(format!("{listing}:{character}"))
    .bind(hash.as_slice())
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO bazaar_authority_bid_requests
        (request_id,listing_id,buyer,character_id,maximum,funding_authorization)
        VALUES($1,$2,$3,$4,121,$1)",
    )
    .bind(bid)
    .bind(listing)
    .bind(buyer)
    .bind(character)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE accounts SET native_security_generation=native_security_generation+1 WHERE id=$1",
    )
    .bind(buyer)
    .execute(&db.pool)
    .await
    .unwrap();
    close(&db, listing, 1).await;
    assert!(awaiting_payment(&db, listing).await);
    assert_eq!(portfolio(&db, buyer).await, (137, 13));
    let token = "e".repeat(64);
    let hash = issue_buyer_session(&db, &token, true).await.unwrap();
    let html = buyer_auction_html(&db, listing, &token).await;
    assert!(html.contains(&format!("/en/shop/authorize-auction/{listing}\"")));
    let request = Uuid::now_v7();
    assert!(
        db.runtime
            .control(buyer, hash, listing, request, "pay")
            .await
            .is_err()
    );
    assert_eq!(portfolio(&db, buyer).await, (137, 13));
    db.runtime
        .bid(buyer, listing, 121, character, bid)
        .await
        .unwrap();
    // The Store route issues the same binding tested in its PostgreSQL browser test.
    sqlx::query("DELETE FROM account_mfa_totp WHERE account_id=$1")
        .bind(buyer)
        .execute(&db.pool)
        .await
        .unwrap();
    let hash = issue_buyer_session(&db, &"f".repeat(64), false)
        .await
        .unwrap();
    let (reservation, price, remaining): (Uuid, i64, i64) = sqlx::query_as(
        "SELECT reservation,price,price-original_reserve FROM bazaar_auction_payment_windows WHERE listing_id=$1",
    ).bind(listing).fetch_one(&db.pool).await.unwrap();
    confirm(
        &db.pool,
        &oteryn_wallet::op_auth::Binding {
            operation: request,
            effect: oteryn_wallet::op_auth::Effect::BazaarPayment,
            sender: buyer,
            recipient: seller,
            amount: remaining,
            context: &format!("{listing}:{reservation}:{price}"),
        },
        &hash,
    )
    .await
    .unwrap();
    db.runtime
        .control(buyer, hash, listing, request, "pay")
        .await
        .unwrap();
    assert_eq!(
        listing_state(&db, listing).await,
        crate::State::AwaitingDelivery
    );
    assert_eq!(portfolio(&db, buyer).await, (137 - remaining, price));
    assert_eq!(portfolio(&db, Uuid::nil()).await, (0, 0));
    db.end().await;
}

#[tokio::test]
async fn r2_sell_form_offers_supported_pairs_with_maturity_enabled()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let mut db = fixture(100).await;
    std::sync::Arc::make_mut(&mut db.runtime.config).coin_maturity = true;
    let token = "a".repeat(64);
    let csrf = "c".repeat(64);
    sqlx::query("UPDATE web_sessions SET id_hash=$1,csrf_token=$2 WHERE id_hash=$3")
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(&csrf)
        .bind([1u8; 32].as_slice())
        .execute(&db.pool)
        .await?;
    let request = |method| {
        Request::builder()
            .method(method)
            .uri("/pl/account/bazaar/sell")
            .header(
                "cookie",
                format!("{}={token}", oteryn_web::session::COOKIE_NAME),
            )
    };
    let app = db.runtime.browser_router();
    let response = app
        .clone()
        .oneshot(request("GET").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    for value in ["character-gold", "item-coins", "item-gold"] {
        assert!(html.contains(&format!("value=\"{value}\"")));
    }
    assert!(!html.contains(r#"<select name="currency""#));
    assert!(html.contains(r#"name="currency" value="PAIR""#));
    assert!(html.contains("Aukcje postaci za monety są obecnie niedostępne."));
    let id = html
        .split_once(r#"name="request_id" value=""#)
        .ok_or("missing quote")?
        .1
        .split_once('"')
        .ok_or("unclosed quote")?
        .0;
    for (pair, csrf, expected) in [
        (
            "kind=character&currency=COINS",
            csrf.as_str(),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            "kind=character-gold&currency=PAIR",
            "invalid",
            StatusCode::FORBIDDEN,
        ),
        (
            "kind=character-gold&currency=PAIR",
            csrf.as_str(),
            StatusCode::SEE_OTHER,
        ),
    ] {
        let character = uid("61");
        let mut post = request("POST")
            .header("origin", "https://portal.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&request_id={id}&{pair}&world_id={}&seller_character_id={character}&asset_id={character}&expected_revision=7&quantity=1&definition_key=item&definition_revision=v1&starting_bid=100&duration_days=1&publish_snapshot=true",
                uid("12"),
            )))?;
        post.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                12345,
            ))));
        assert_eq!(app.clone().oneshot(post).await?.status(), expected);
    }
    let currency: crate::Currency = sqlx::query_scalar(
        "SELECT currency FROM bazaar_listings WHERE owner=$1 AND kind='character'",
    )
    .bind(uid("11"))
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(currency, crate::Currency::Gold);
    assert_eq!(character_count(&db).await, 1);
    db.end().await;
    Ok(())
}

#[tokio::test]
async fn r3_item_only_sell_form_hides_character_options_in_both_locales()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let mut db = fixture(100).await;
    let token = "a".repeat(64);
    let csrf = "c".repeat(64);
    sqlx::query("UPDATE web_sessions SET id_hash=$1,csrf_token=$2 WHERE id_hash=$3")
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(&csrf)
        .bind([1u8; 32].as_slice())
        .execute(&db.pool)
        .await?;
    let recent_history = {
        let mut db = db.pool.acquire().await?;
        runtime::now(&mut db).await?
    };
    for (escrow, since, maturity) in [
        (None, Some(1), false),
        (Some(uid("40")), None, true),
        (Some(uid("40")), Some(recent_history), true),
    ] {
        let config = std::sync::Arc::make_mut(&mut db.runtime.config);
        config.escrow_account = escrow;
        config.authority.config.escrow_account_id = escrow;
        config.fence.character_history_complete_since = since;
        config.authority.config.character_history_complete_since = since;
        config.coin_maturity = maturity;
        std::fs::write(
            &config.fence_file,
            serde_json::json!({
                "projection_epoch": config.fence.projection_epoch,
                "recovery_generation": config.fence.recovery_generation,
                "incarnation": config.fence.incarnation,
                "character_history_complete_since": since,
            })
            .to_string(),
        )?;

        let app = db.runtime.browser_router();
        for lang in ["en", "pl"] {
            let request = Request::get(format!("/{lang}/account/bazaar/sell"))
                .header(
                    "cookie",
                    format!("{}={token}", oteryn_web::session::COOKIE_NAME),
                )
                .body(Body::empty())?;
            let response = app.clone().oneshot(request).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html =
                String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
            assert!(!html.contains(r#"value="character""#));
            assert!(!html.contains(r#"value="character-gold""#));
            for option in if maturity {
                ["item-coins", "item-gold"]
            } else {
                ["item", "GOLD"]
            } {
                assert!(html.contains(&format!(r#"value="{option}""#)));
            }
        }

        let post = |kind, currency, character, asset| -> Result<_, axum::http::Error> {
            let mut post = Request::post("/en/account/bazaar/sell")
                .header("cookie", format!("{}={token}", oteryn_web::session::COOKIE_NAME))
                .header("origin", "https://portal.test")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&request_id={}&kind={kind}&currency={currency}&world_id={}&seller_character_id={character}&asset_id={asset}&expected_revision=7&quantity=1&definition_key=fixture-sword&definition_revision=v1&starting_bid=100&duration_days=1&publish_snapshot=true",
                    Uuid::now_v7(), uid("12"),
                )))?;
            post.extensions_mut()
                .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                    [127, 0, 0, 1],
                    12345,
                ))));
            Ok(app.clone().oneshot(post))
        };
        if since != Some(recent_history) {
            assert_eq!(
                post("character", "GOLD", uid("61"), uid("61"))?
                    .await?
                    .status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        if escrow.is_none() {
            assert_eq!(
                post("item", "COINS", uid("21"), uid("62"))?.await?.status(),
                StatusCode::SEE_OTHER
            );
        }
    }
    assert_eq!(character_count(&db).await, 0);
    assert_eq!(available(&db).await, 100);
    db.end().await;
    Ok(())
}

#[tokio::test]
async fn review_browser_must_quote_and_reconfirm_listing_deposit()
-> Result<(), Box<dyn std::error::Error>> {
    browser_deposit_quotes(false).await
}

#[tokio::test]
async fn postgres_concurrent_browser_quotes_and_insufficient_funds()
-> Result<(), Box<dyn std::error::Error>> {
    browser_deposit_quotes(true).await
}

async fn browser_deposit_quotes(concurrent: bool) -> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = fixture(if concurrent { 49 } else { 100 }).await;
    let seller = uid("11");
    let token = "a".repeat(64);
    let csrf = "c".repeat(64);
    use sha2::{Digest, Sha256};
    sqlx::query("UPDATE web_sessions SET id_hash=$1,csrf_token=$2 WHERE id_hash=$3")
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(&csrf)
        .bind([1u8; 32].as_slice())
        .execute(&db.pool)
        .await?;
    let request = |method| {
        Request::builder()
            .method(method)
            .uri("/en/account/bazaar/sell")
            .header(
                "cookie",
                format!("{}={token}", oteryn_web::session::COOKIE_NAME),
            )
    };
    let app = db.runtime.browser_router();
    let read_quote = || async {
        let response = app
            .clone()
            .oneshot(request("GET").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        String::from_utf8(
            to_bytes(response.into_body(), 128 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    };
    let field = |html: &str, name: &str| {
        html.split_once(&format!("name=\"{name}\" value=\""))
            .unwrap()
            .1
            .split_once('"')
            .unwrap()
            .0
            .to_owned()
    };
    let submit = |html: &str, character: Uuid| {
        let id = field(html, "request_id");
        let mut request = request("POST")
            .header("origin", "https://portal.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&request_id={id}&kind=character&currency=COINS&world_id={}&seller_character_id={character}&asset_id={character}&expected_revision=7&quantity=1&definition_key=item&definition_revision=v1&starting_bid=100&duration_days=1&publish_snapshot=true",
                uid("12"),
            ))).unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                12345,
            ))));
        app.clone().oneshot(request)
    };
    let waived = read_quote().await;
    let stale = read_quote().await;
    assert!(waived.contains("You receive at the starting price"));
    if concurrent {
        let (first, second) =
            tokio::try_join!(submit(&waived, uid("61")), submit(&stale, uid("31")))?;
        let (winner, loser, retry) = if first.status() == StatusCode::SEE_OTHER {
            (first, second, uid("31"))
        } else {
            (second, first, uid("61"))
        };
        assert_eq!(winner.status(), StatusCode::SEE_OTHER);
        assert_eq!(loser.status(), StatusCode::CONFLICT);
        let quote = String::from_utf8(to_bytes(loser.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(quote.contains("50 Coins"));
        assert_eq!(submit(&quote, retry).await?.status(), StatusCode::FORBIDDEN);
        assert_eq!(character_count(&db).await, 1);
        assert_eq!(portfolio(&db, seller).await, (49, 0));
        db.end().await;
        return Ok(());
    }
    assert!(waived.contains("0 Coins"));
    assert_eq!(
        submit(&waived, uid("61")).await?.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        submit(&stale, uid("31")).await?.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(portfolio(&db, seller).await, (100, 0));
    let paid = read_quote().await;
    assert!(paid.contains("50 Coins"));
    assert_eq!(
        submit(&paid, uid("31")).await?.status(),
        StatusCode::SEE_OTHER
    );
    // Replay after the browser rate-limit window, without a wall-clock sleep.
    sqlx::query(
        "UPDATE web_rate_limits SET window_start=window_start-interval '1 minute'
                 WHERE limiter_name='marketplace-listing'",
    )
    .execute(&db.pool)
    .await?;
    assert_eq!(
        submit(&paid, uid("31")).await?.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(portfolio(&db, seller).await, (50, 0));
    db.end().await;
    Ok(())
}

#[tokio::test]
async fn review_expired_auction_detail_does_not_offer_bid_or_payment() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (db, listing, _) = tibia_fixture(true, false).await;
    authorize_buyer(&db).await;
    let buyer = uid("13");
    fund(&db, buyer, 13).await;
    coin_bid(&db, listing, buyer, 121).await.unwrap();
    sqlx::query(
        "UPDATE bazaar_listings SET ends_at=clock_timestamp()-interval '1 second' WHERE id=$1",
    )
    .bind(listing)
    .execute(&db.pool)
    .await
    .unwrap();
    let html = buyer_listing_html(&db, listing).await;
    assert!(!html.contains(r#"name="maximum""#));
    sqlx::query(
        "INSERT INTO bazaar_auction_payment_windows
             (listing_id,buyer,reservation,price,original_reserve,deadline,forfeit_key)
         SELECT id,leader,reservation,price,13,clock_timestamp()-interval '1 second',uuidv7()
         FROM bazaar_listings WHERE id=$1",
    )
    .bind(listing)
    .execute(&db.pool)
    .await
    .unwrap();
    let html = buyer_listing_html(&db, listing).await;
    assert!(!html.contains(r#"name="action" value="pay""#));
    assert!(!html.contains(r#"name="maximum""#));
    assert!(html.contains(r#"data-state="payment_expired""#));
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(uid("11"))
        .execute(&db.pool)
        .await
        .unwrap();
    db.runtime.advance(listing).await.unwrap();
    let html = buyer_listing_html(&db, listing).await;
    assert!(html.contains(r#"data-state="returning""#));
    assert!(html.contains("Your reserve was released"));
    assert!(html.contains("<dd>13 Coins</dd>"));
    assert!(!html.contains(r#"name="maximum""#));
    assert!(!html.contains(r#"name="action" value="pay""#));
    db.end().await;
}

#[tokio::test]
async fn postgres_delayed_publication_preserves_duration_and_extensions()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = fixture(100).await;
    let mut request = auction(uid("31"));
    for invalid in [0, 15] {
        request.duration_days = invalid;
        assert!(matches!(
            create(&db, request.clone()).await,
            Err(Error::Invalid)
        ));
    }
    request.duration_days = 14;
    let listing = create(&db, request.clone()).await?;
    prepare_activation(&db, listing).await;
    sqlx::query(
        "UPDATE bazaar_listings SET ends_at=clock_timestamp()-interval '1 second' WHERE id=$1",
    )
    .bind(listing)
    .execute(&db.pool)
    .await?;
    let before: time::OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&db.pool)
        .await?;
    tokio::try_join!(db.runtime.advance(listing), db.runtime.advance(listing))?;
    let (published, end): (time::OffsetDateTime, time::OffsetDateTime) = sqlx::query_as(
        "SELECT updated_at,ends_at FROM bazaar_listings WHERE id=$1 AND state='active'",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await?;
    assert!(published >= before);
    assert_eq!(end - published, time::Duration::days(14));
    let extended = end + time::Duration::minutes(5);
    sqlx::query("UPDATE bazaar_listings SET ends_at=$2 WHERE id=$1")
        .bind(listing)
        .bind(extended)
        .execute(&db.pool)
        .await?;
    assert_eq!(create(&db, request).await?, listing);
    db.runtime.advance(listing).await?;
    assert_eq!(
        sqlx::query_scalar::<_, time::OffsetDateTime>(
            "SELECT ends_at FROM bazaar_listings WHERE id=$1"
        )
        .bind(listing)
        .fetch_one(&db.pool)
        .await?,
        extended
    );
    db.end().await;
    Ok(())
}

#[tokio::test]
async fn postgres_auction_return_reasons_in_both_currencies()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    for currency in ["COINS", "GOLD"] {
        for cancelled in [true, false] {
            let db = fixture(100).await;
            let mut input = auction(uid("31"));
            input.currency = currency.into();
            let listing = create(&db, input).await?;
            if cancelled {
                let hash = activate(&db, listing).await;
                let key = Uuid::now_v7();
                let cancel = || {
                    db.runtime
                        .control(uid("11"), [1; 32], listing, key, "cancel")
                };
                tokio::try_join!(cancel(), cancel())?;
                character_handoff(&db, listing, &hash, (uid("40"), uid("11")), "RETURNED", "3")
                    .await;
            } else {
                let lock = newest_intent(&db, listing, Command::Lock).await;
                reject(&db, &lock, "CHAR_CMD_BAZAAR_STALE_REVISION").await;
                db.runtime.advance(listing).await?;
            }
            assert_eq!(listing_state(&db, listing).await, crate::State::Cancelled);
            let cookie = character_sale_session(&db, uid("11")).await;
            let (status, html) = character_sale_get(
                &db.runtime.browser_router(),
                format!("/en/bazaar/{listing}"),
                &cookie,
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::OK);
            assert_eq!(
                html.contains("Cancelled after verified safe return"),
                cancelled
            );
            assert_eq!(html.contains("Use its latest details"), !cancelled);
            assert!(!html.contains("without bids"));
            db.end().await;
        }
    }
    Ok(())
}

#[tokio::test]
async fn psw_bazaar_overdue_draft_returns_and_keeps_deposit() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = fixture(100).await;
    create(&db, auction(uid("61"))).await.unwrap();
    let listing = create(&db, auction(uid("31"))).await.unwrap();
    let hash = prepare_activation(&db, listing).await;
    assert_eq!(deposit(&db, listing).await, (50, false));
    sqlx::query("UPDATE bazaar_listings SET ends_at=now()-interval '1 second' WHERE id=$1")
        .bind(listing)
        .execute(&db.pool)
        .await
        .unwrap();
    db.runtime
        .control(uid("11"), [1; 32], listing, Uuid::now_v7(), "cancel")
        .await
        .unwrap();
    db.runtime.tick().await.unwrap();
    assert_eq!(listing_state(&db, listing).await, crate::State::Draft);
    character_handoff(&db, listing, &hash, (uid("40"), uid("11")), "RETURNED", "3").await;
    assert_eq!(listing_state(&db, listing).await, crate::State::Cancelled);
    assert_eq!(available(&db).await, 50);
    db.end().await;
}

#[tokio::test]
async fn psw_bazaar_stale_draft_stays_unpublished() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let mut db = fixture(100).await;
    let listing = create(&db, auction(uid("31"))).await.unwrap();
    prepare_activation(&db, listing).await;
    recovery_tests::recover_character(&mut db, listing).await;
    db.runtime.tick().await.unwrap();
    assert_eq!(listing_state(&db, listing).await, crate::State::Draft);
    db.end().await;
}

#[tokio::test]
async fn psw_bazaar_tibia_settles_after_epoch_advance() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (mut db, listing, hash) = tibia_fixture(true, false).await;
    fund(&db, uid("13"), 150).await;
    coin_bid(&db, listing, uid("13"), 121).await.unwrap();
    recovery_tests::recover_character(&mut db, listing).await;
    close(&db, listing, 1).await;
    assert_eq!(
        listing_state(&db, listing).await,
        crate::State::AwaitingDelivery
    );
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
    assert_eq!(portfolio(&db, uid("13")).await, (50, 0));
    db.end().await;
}

#[tokio::test]
async fn legacy_coin_close_refuses_revoked_snapshot_after_projection_rebuild() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (mut db, listing, snapshot_hash) = tibia_fixture(false, false).await;
    let buyer = uid("13");
    fund(&db, buyer, 150).await;
    coin_bid(&db, listing, buyer, 121).await.unwrap();
    sqlx::query(
        "UPDATE bazaar_listings SET ends_at=clock_timestamp()-interval '1 second' WHERE id=$1",
    )
    .bind(listing)
    .execute(&db.pool)
    .await
    .unwrap();

    let old_worker = db.runtime.clone();
    let mut authority = old_worker.authority().clone();
    let (kid, key) = authority.config.snapshot_keys.pop().unwrap();
    authority.config.snapshot_keys.push((
        "replacement".into(),
        SigningKey::from_bytes(&[42; 32]).verifying_key(),
    ));
    sqlx::query(
        "INSERT INTO bazaar_authority_snapshot_keys(kid,public_key,revoked) VALUES($1,$2,true)",
    )
    .bind(&kid)
    .bind(key.as_bytes().as_slice())
    .execute(&db.pool)
    .await
    .unwrap();
    db.runtime.config = std::sync::Arc::new(runtime::Config::fixture(authority, &db.directory));
    recovery_tests::recover_character(&mut db, listing).await;
    assert!(matches!(old_worker.tick().await, Err(Error::Unavailable)));

    let mut tx = db.pool.begin().await.unwrap();
    let a = db.runtime.authority();
    assert!(a.fresh(&mut tx).await.unwrap());
    let (_, _, signed) = runtime::characters::lock_record(a, &mut tx, listing)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(text(&signed, "kid").unwrap(), kid);
    assert_eq!(text(&signed, "snapshot_hash").unwrap(), snapshot_hash);
    tx.commit().await.unwrap();

    for _ in 0..2 {
        db.runtime.tick().await.unwrap();
        let sales: i64 =
            sqlx::query_scalar("SELECT count(*) FROM bazaar_settlements WHERE listing_id=$1")
                .bind(listing)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(
            sales, 0,
            "replayed Lock must not authorize a new settlement"
        );
    }
    let transfers: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM bazaar_all_transfers WHERE listing_id=$1 AND purpose='BAZAAR_SETTLEMENT'",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(transfers, 0);
    assert_eq!(listing_state(&db, listing).await, crate::State::Active);
    assert_eq!(portfolio(&db, buyer).await, (29, 121));
    authorize_buyer(&db).await;
    for locale in ["en", "pl"] {
        let (status, catalogue) = db.get(&format!("/{locale}/bazaar")).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(catalogue.contains("fixture-sword"));
        assert!(!catalogue.contains(&listing.to_string()));
        let (status, detail) = buyer_listing_response(&db, listing, locale).await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
        assert!(!detail.contains(&format!(r#"data-listing="{listing}""#)));
    }
    db.end().await;
}

#[tokio::test]
async fn postgres_saved_draft_returns_once_after_grace() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = fixture(100).await;
    let listing = create(&db, auction(uid("31"))).await?;
    let hash = prepare_activation(&db, listing).await;
    sqlx::query("UPDATE web_sessions SET sudo_until=NULL WHERE account_id=$1")
        .bind(uid("11"))
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE bazaar_listings SET ends_at=now()-interval '23 hours' WHERE id=$1")
        .bind(listing)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        db.runtime.advance(listing).await,
        Err(Error::Denied)
    ));
    let cancelling = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT cancel_requested FROM bazaar_authority_assets WHERE listing_id=$1",
        )
        .bind(listing)
        .fetch_one(&db.pool)
    };
    assert!(!cancelling().await?);
    sqlx::query("UPDATE bazaar_listings SET ends_at=now()-interval '25 hours' WHERE id=$1")
        .bind(listing)
        .execute(&db.pool)
        .await?;
    tokio::try_join!(db.runtime.advance(listing), db.runtime.advance(listing))?;
    assert!(cancelling().await?);
    sqlx::query(
        "UPDATE web_sessions SET sudo_until=now()+interval '10 minutes' WHERE account_id=$1",
    )
    .bind(uid("11"))
    .execute(&db.pool)
    .await?;
    let (advance, resume) = tokio::join!(
        db.runtime.advance(listing),
        db.runtime
            .control(uid("11"), [1; 32], listing, Uuid::now_v7(), "resume")
    );
    advance?;
    assert!(matches!(resume, Err(Error::Denied)));
    assert_eq!(listing_state(&db, listing).await, crate::State::Draft);
    character_handoff(&db, listing, &hash, (uid("40"), uid("11")), "RETURNED", "3").await;
    db.runtime.advance(listing).await?;
    assert_eq!(listing_state(&db, listing).await, crate::State::Cancelled);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM bazaar_game_outbox
        WHERE listing_id=$1 AND command='BindBazaarCharacterTransfer'
          AND intent::jsonb->>'purpose'='BAZAAR_ESCROW_RETURN'"
        )
        .bind(listing)
        .fetch_one(&db.pool)
        .await?,
        1
    );
    db.end().await;
    Ok(())
}

#[tokio::test]
async fn postgres_saved_draft_resume_and_return_choose_one_outcome()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = fixture(100).await;
    let listing = create(&db, auction(uid("31"))).await?;
    prepare_activation(&db, listing).await;
    // The seller verified again in a different session.
    sqlx::query("UPDATE web_sessions SET id_hash=$1 WHERE id_hash=$2")
        .bind([2u8; 32].as_slice())
        .bind([1u8; 32].as_slice())
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE bazaar_listings SET ends_at=now()-interval '25 hours' WHERE id=$1")
        .bind(listing)
        .execute(&db.pool)
        .await?;
    let (advance, resume) = tokio::join!(
        db.runtime.advance(listing),
        db.runtime
            .control(uid("11"), [2; 32], listing, Uuid::now_v7(), "resume")
    );
    advance?;
    db.runtime.advance(listing).await?;
    let (cancelling, returning): (bool, bool) = sqlx::query_as(
        "SELECT cancel_requested,
        EXISTS(SELECT FROM bazaar_game_outbox WHERE listing_id=$1
          AND intent::jsonb->>'purpose'='BAZAAR_ESCROW_RETURN')
        FROM bazaar_authority_assets WHERE listing_id=$1",
    )
    .bind(listing)
    .fetch_one(&db.pool)
    .await?;
    if resume.is_ok() {
        assert_eq!(listing_state(&db, listing).await, crate::State::Active);
        assert!(!cancelling && !returning);
    } else {
        assert!(matches!(resume, Err(Error::Denied)));
        assert_eq!(listing_state(&db, listing).await, crate::State::Draft);
        assert!(cancelling && returning);
    }
    db.end().await;
    Ok(())
}

mod mounted;
