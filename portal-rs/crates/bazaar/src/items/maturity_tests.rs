use super::*;
use crate::game::{
    Authority, AuthorityConfig, CoinReservations, PINNED_CONTRACT_SHA256, RecoveryFence,
};
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode},
};
use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
use oteryn_wallet::{
    Ledger, PurchaseCapture, PurchaseLot, PurchasePolicy, WalletFlags, coin_maturity_enabled,
    wire::{self, DatabasePolicy},
};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

type Wallet = Ledger<DatabasePolicy, DatabasePolicy, DatabasePolicy>;

async fn account(pool: &PgPool) -> Result<Uuid> {
    let account = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
         VALUES($1,$1::text||'@example.invalid','test','active',now(),'en')",
    )
    .bind(account)
    .execute(pool)
    .await?;
    Ok(account)
}

fn wallet(pool: &PgPool) -> Wallet {
    Ledger::new(
        pool.clone(),
        WalletFlags { enabled: true },
        DatabasePolicy,
        DatabasePolicy,
        DatabasePolicy,
    )
}

async fn credit_purchase(
    pool: &PgPool,
    payer: Uuid,
    amount: i64,
    purchased_at: Option<OffsetDateTime>,
) -> Result {
    let mut tx = pool.begin().await?;
    let operation = Uuid::now_v7();
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(payer)
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(payer)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO wallet_operations(id,account_id,kind,amount) VALUES($1,$2,'top_up',$3)",
    )
    .bind(operation)
    .bind(payer)
    .bind(amount)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
         VALUES(uuidv7(),$1,$2,$3,0)",
    )
    .bind(operation)
    .bind(payer)
    .bind(amount)
    .execute(&mut *tx)
    .await?;
    if let Some(purchased_at) = purchased_at {
        PurchaseLot::decide_in(
            &mut tx,
            payer,
            PurchaseCapture {
                purchase_id: Uuid::now_v7(),
                provider: "fixture",
                capture_id: &operation.to_string(),
                method_code: "fixture:card",
                purchased_at,
                sandbox: true,
            },
            PurchasePolicy {
                revision: "fixture",
                hold_days: 30,
                trust_age_days: 90,
                trust_purchases: 3,
                trusted_at_quote: false,
                method_allows_trust: false,
            },
        )
        .await?
        .record_in(&mut tx, operation)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn pg_market_offer_reports_pending_and_partially_fills_mature_reserve() -> Result {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((admin, pool, schema)) = open_schema().await? else {
        return Ok(());
    };
    oteryn_db::migrate(&pool).await?;
    let seller = account(&pool).await?;
    let buyer = account(&pool).await?;
    let now: OffsetDateTime = sqlx::query_scalar("SELECT date_trunc('second',clock_timestamp())")
        .fetch_one(&pool)
        .await?;
    credit_purchase(&pool, seller, 100, Some(now)).await?;
    const PEER: &str = "coins.test.invalid";
    let ledger = wallet(&pool).with_coin_maturity(true);
    let san = Identity::san(PEER)?;
    let identities = IdentityMap::new(vec![Binding {
        identity: san.clone(),
        group: "game-coins".into(),
    }])?;
    let publisher = [vec![1, PEER.len().try_into()?], PEER.as_bytes().to_vec()].concat();
    let session = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO oauth_token_families(id,account_id,client_id,credential_hash,
            native_generation,game_generation)
         SELECT $1,id,'game','fixture',native_security_generation,game_auth_generation
         FROM accounts WHERE id=$2",
    )
    .bind(session)
    .bind(seller)
    .execute(&pool)
    .await?;
    let app = wire::router(
        ledger.clone(),
        wire::Flags {
            transfers: false,
            market: true,
        },
        identities.clone(),
    )
    .merge(ledger.clone().coin_v2_router(true, identities));
    let post = |path: &'static str, body: String| {
        let san = san.clone();
        let app = app.clone();
        async move {
            let mut req = Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(body))?;
            req.extensions_mut()
                .insert(VerifiedClient::from_verified_tls13_http11(san));
            let response = app.oneshot(req).await?;
            let status = response.status();
            assert_eq!(response.headers()["cache-control"], "no-store");
            let body = to_bytes(response.into_body(), 8192).await?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((status, body))
        }
    };
    let authorize = |operation, intent, route: &'static str, session, body: &str| {
        let pool = pool.clone();
        let publisher = publisher.clone();
        let bytes = body.as_bytes().to_vec();
        async move {
            sqlx::query(
                "INSERT INTO wallet_coin_wire_intents(operation_id,intent_id,route,publisher,
                    account_id,security_generation,session_id,request_digest,expires_at)
                 SELECT $1,$2,$3,$4,id,native_security_generation,$5,sha256($6),
                        clock_timestamp()+interval '10 minutes'
                 FROM accounts WHERE id=$7",
            )
            .bind(operation)
            .bind(intent)
            .bind(route)
            .bind(publisher)
            .bind(session)
            .bind(bytes)
            .bind(seller)
            .execute(&pool)
            .await
        }
    };
    let reserve = |offer, amount| {
        let intent = Uuid::now_v7();
        let body = format!(
            r#"{{"operation_id":"{offer}","seller_account_id":"{seller}","amount":"{amount}","gold_price":"10","intent_id":"{intent}","session_id":"{session}"}}"#
        );
        let authorization = authorize(offer, intent, "market/offers", Some(session), &body);
        let request = post("/internal/v2/coins/market/offers", body);
        async move {
            authorization.await?;
            request.await
        }
    };
    let legacy = Uuid::now_v7();
    let (status, body) = post(
        "/internal/v1/coins/market/offers",
        format!(
            r#"{{"operation_id":"{legacy}","seller_account_id":"{seller}","amount":"40","gold_price":"10"}}"#
        ),
    )
    .await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body, r#"{"result":"unavailable"}"#);
    assert!(ledger.operation(legacy).await?.is_none());

    let pending = Uuid::now_v7();
    let (status, body) = reserve(pending, 40).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    let date = (now + Duration::days(30)).format(&time::format_description::well_known::Rfc3339)?;
    let date = date.trim_end_matches('Z');
    assert_eq!(
        body,
        format!(
            r#"{{"result":"coins_pending_maturity","transferable":"0","eligible_at":"{date}.000000000Z"}}"#
        )
    );
    assert!(ledger.operation(pending).await?.is_none());

    credit_purchase(&pool, seller, 40, Some(now - Duration::days(31))).await?;
    let (status, body) = reserve(Uuid::now_v7(), 41).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body,
        format!(
            r#"{{"result":"coins_pending_maturity","transferable":"40","eligible_at":"{date}.000000000Z"}}"#
        )
    );
    let offer = Uuid::now_v7();
    let (status, body) = reserve(offer, 40).await?;
    assert_eq!(status, StatusCode::OK);
    let response: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(response["result"], "ok");
    let receipt = &response["receipt"];
    assert_eq!(receipt["operation_id"], offer.to_string());
    assert_eq!(receipt["kind"], "reserve");
    assert_eq!(receipt["amount"], "40");
    assert_eq!(receipt["transferable_after"], "0");
    assert_eq!(receipt["pending_after"], "100");
    assert_eq!(receipt["reserved_after"], "40");
    assert!(ledger.operation(offer).await?.is_some());
    let split = ledger.maturity_balance(seller).await?;
    assert_eq!(
        (split.pending, split.transferable, split.reserved),
        (100, 0, 40)
    );

    let trade = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wallet_market_scopes(publisher,authority,world,generation)
         VALUES ($1,'game','world','00000000000000000001')",
    )
    .bind(&publisher)
    .execute(&pool)
    .await?;
    let digest = "a".repeat(64);
    let (status, evidence) = post(
        "/internal/v2/coins/market/inventory/gold-intent",
        format!(r#"{{"operation_id":"{trade}","authority":"game","world":"world","generation":"1","seller_account_id":"{seller}","buyer_account_id":"{buyer}","seller_actor_id":"123","buyer_actor_id":"456","offer_id":"{offer}","reservation_id":"{offer}","parent_take_id":null,"quantity":"15","price":"10","gold_amount":"150","hold_source":"take_escrow","gold_debit":"150","seller_gold_credit":"150","fees":"0","price_improvement":"0","hold_evidence_digest":"{digest}"}}"#),
    ).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&evidence)
    );
    let body = format!(
        r#"{{"operation_id":"{trade}","reservation_id":"{offer}","buyer_account_id":"{buyer}","amount":"15"}}"#
    );
    authorize(trade, Uuid::now_v7(), "market/settlements", None, &body).await?;
    let (status, body) = post("/internal/v2/coins/market/settlements", body).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let split = ledger.maturity_balance(seller).await?;
    assert_eq!(
        (split.pending, split.transferable, split.reserved),
        (100, 0, 25)
    );
    let split = ledger.maturity_balance(buyer).await?;
    assert_eq!((split.pending, split.transferable), (0, 15));
    let release = Uuid::now_v7();
    let (status, body) = post(
        "/internal/v2/coins/market/cancellations",
        format!(
            r#"{{"operation_id":"{release}","seller_account_id":"{seller}","reservation_id":"{offer}"}}"#
        ),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let split = ledger.maturity_balance(seller).await?;
    assert_eq!(
        (split.pending, split.transferable, split.reserved),
        (100, 25, 0)
    );
    close_schema(admin, pool, schema).await
}

#[tokio::test]
async fn pg_item_offer_requires_mature_coins() -> Result {
    item_funding(Mode::Offers).await
}

#[tokio::test]
async fn pg_item_fixed_price_requires_mature_coins() -> Result {
    item_funding(Mode::Fixed).await
}

#[tokio::test]
async fn pg_item_buy_order_requires_mature_coins() -> Result {
    item_funding(Mode::Buy).await
}

#[tokio::test]
async fn pg_item_hold_increase_requires_mature_coins() -> Result {
    item_funding(Mode::Auction).await
}

#[tokio::test]
async fn pg_fresh_item_offer_respects_retained_lots() -> Result {
    item_funding_case(Mode::Offers, FundingCase::Retained).await
}

#[tokio::test]
async fn pg_item_offer_request_matching_character_listing_respects_retained_lots() -> Result {
    item_funding_case(Mode::Offers, FundingCase::CharacterListingRequest).await
}

enum FundingCase {
    Configured,
    Retained,
    CharacterListingRequest,
}

fn item_reservations() -> CoinReservations {
    CoinReservations {
        authority: Authority {
            config: AuthorityConfig {
                enabled: true,
                contract_sha256: Some(PINNED_CONTRACT_SHA256),
                v2_receipts_accepted: true,
                eligibility_and_escrow_accepted: true,
                inbox_and_item_classes_accepted: true,
                common_recovery_scope_qualified: true,
                signing_and_retention_accepted: true,
                receipt_authority: "fixture:receipts".into(),
                projection_authority: "fixture:projection".into(),
                snapshot_keys: vec![(
                    "fixture".into(),
                    ed25519_dalek::SigningKey::from_bytes(&[1; 32]).verifying_key(),
                )],
                ..AuthorityConfig::default()
            },
            fence: RecoveryFence {
                projection_epoch: 1,
                recovery_generation: 1,
            },
        },
    }
}

async fn item_funding(mode: Mode) -> Result {
    item_funding_case(mode, FundingCase::Configured).await
}

async fn item_funding_case(mode: Mode, case: FundingCase) -> Result {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((admin, pool, schema)) = open_schema().await? else {
        return Ok(());
    };
    oteryn_db::migrate(&pool).await?;
    sqlx::query("UPDATE bazaar_game_issuer SET projection_epoch=1,recovery_generation=1")
        .execute(&pool)
        .await?;
    let owner = account(&pool).await?;
    let other = account(&pool).await?;
    let payer = if mode == Mode::Buy { owner } else { other };
    let authority = TestAuthority::default();
    authority.0.store(true, Ordering::SeqCst);
    let items = Items::new(
        pool.clone(),
        TestAccounts,
        item_reservations(),
        authority,
        ItemFlags { enabled: true },
    );
    let listing = items.create(owner, input(mode)).await?;
    items.publish(listing, owner).await?;
    let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    if mode == Mode::Auction {
        credit_purchase(&pool, payer, 200, None).await?;
        items.bid(listing, payer, 100, Uuid::now_v7()).await?;
    }
    let request = Uuid::now_v7();
    if matches!(case, FundingCase::CharacterListingRequest) {
        sqlx::query(
            "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,ends_at)
             VALUES($1,$2,'character','auction','coins',100,false,now()+interval '1 day')",
        )
        .bind(request)
        .bind(owner)
        .execute(&pool)
        .await?;
    }
    let (action, form) = match mode {
        Mode::Auction => ("bid", format!("request_id={request}&amount=200")),
        Mode::Buy => {
            let response = items.offer(listing, other, 100, Uuid::now_v7()).await?;
            (
                "accept",
                format!("request_id={request}&offer_id={}", response.id),
            )
        }
        _ => ("offer", format!("request_id={request}&amount=100")),
    };
    let token = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token)
         VALUES($1,$2,now()+interval '1 hour',now()+interval '1 hour','test',$3)",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(payer)
    .bind(&csrf)
    .execute(&pool)
    .await?;
    let app = web::router(
        items,
        pool.clone(),
        oteryn_web::csrf::CsrfConfig {
            trusted_origins: vec!["https://example.test".into()],
            ..Default::default()
        },
    );
    let post = |lang| {
        let app = app.clone();
        let req = item_form(lang, listing, action, &form, &token, &csrf);
        async move { Ok::<_, Box<dyn std::error::Error + Send + Sync>>(app.oneshot(req?).await?) }
    };

    let check_lots = coin_maturity_enabled() || !matches!(case, FundingCase::Configured);
    if check_lots {
        credit_purchase(&pool, payer, 200, Some(now - Duration::days(29))).await?;
        for (lang, message) in [
            ("en", "This item purchase requires mature coins."),
            (
                "pl",
                "Do zakupu tego przedmiotu potrzebujesz monet, które można już przenosić.",
            ),
        ] {
            let response = post(lang).await?;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let html = to_bytes(response.into_body(), 8192).await?;
            assert!(std::str::from_utf8(&html)?.contains(message));
        }
        let split = wallet(&pool).maturity_balance(payer).await?;
        assert_eq!((split.pending, split.transferable), (200, 0));
        assert_eq!(split.reserved, if mode == Mode::Auction { 200 } else { 0 });
    }
    let mature = check_lots.then_some(now - Duration::days(31));
    credit_purchase(&pool, payer, 200, mature).await?;
    assert_eq!(post("en").await?.status(), StatusCode::SEE_OTHER);
    if matches!(
        case,
        FundingCase::Retained | FundingCase::CharacterListingRequest
    ) {
        assert_eq!(post("en").await?.status(), StatusCode::SEE_OTHER);
        let hold: (Uuid, i64) = sqlx::query_as(
            "SELECT o.id,h.amount FROM bazaar_offers o
             JOIN bazaar_coin_holds h ON h.id=o.id AND h.account_id=o.account
             WHERE o.listing_id=$1 AND o.idempotency_key=$2",
        )
        .bind(listing)
        .bind(request.to_string())
        .fetch_one(&pool)
        .await?;
        assert_ne!(hold.0, request);
        assert_eq!(hold.1, 200);
    }
    let held = wallet(&pool).balance(payer).await?;
    assert_eq!(held.reserved, if mode == Mode::Auction { 400 } else { 200 });
    if check_lots {
        let split = wallet(&pool).maturity_balance(payer).await?;
        assert_eq!((split.pending, split.transferable), (200, 0));
    }
    close_schema(admin, pool, schema).await
}

fn item_form(
    lang: &str,
    listing: Uuid,
    action: &str,
    form: &str,
    token: &str,
    csrf: &str,
) -> Result<Request<Body>> {
    Ok(
        Request::post(format!("/{lang}/bazaar/items/{listing}/{action}"))
            .header(
                "cookie",
                format!("{}={token}", oteryn_web::session::COOKIE_NAME),
            )
            .header("origin", "https://example.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .extension(ConnectInfo(
                "127.0.0.1:44000".parse::<std::net::SocketAddr>()?,
            ))
            .body(Body::from(format!("_csrf={csrf}&{form}")))?,
    )
}
