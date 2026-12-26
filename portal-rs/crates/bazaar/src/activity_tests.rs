use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const ROUTE: &str = "/en/account/bazaar/activity";

#[tokio::test]
async fn activity_disabled_and_anonymous_refusal() -> TestResult {
    let db = sqlx::postgres::PgPoolOptions::new().connect_lazy("postgresql://localhost/unused")?;
    for (enabled, expected) in [
        (false, StatusCode::NOT_FOUND),
        (true, StatusCode::SEE_OTHER),
    ] {
        let response = router(db.clone(), enabled)
            .oneshot(Request::get(ROUTE).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), expected);
        if enabled {
            assert_eq!(response.headers()[header::LOCATION], "/en/login");
        }
    }
    Ok(())
}

async fn signed_in(pool: &PgPool) -> Result<(Uuid, String), sqlx::Error> {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES ($1,'test-only','active',now(),'en') RETURNING id",
    )
    .bind(format!("{}@example.test", Uuid::now_v7()))
    .fetch_one(pool)
    .await?;
    let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token)
         VALUES ($1,$2,now()+interval '15 min',now()+interval '1 hour','test',repeat('a',64))",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(id)
    .execute(pool)
    .await?;
    Ok((id, format!("__Host-oteryn_session={token}")))
}

#[tokio::test]
async fn activity_reads_only_session_owned_rows_and_rejects_invalid_requests() -> TestResult {
    let Ok(database_url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Bazaar activity integration test requires PORTAL_TEST_DATABASE_URL");
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let root = PgPool::connect(&database_url).await?;
    let schema = format!("bazaar_activity_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path', $1, false)")
                    .bind(search_path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&database_url)
        .await?;
    let result = match check_activity(&pool).await {
        Ok(()) => check_bid_standing(&pool).await,
        failed => failed,
    };
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    root.close().await;
    result
}

async fn check_activity(pool: &PgPool) -> TestResult {
    oteryn_db::migrate(pool).await?;
    let (seller, seller_cookie) = signed_in(pool).await?;
    let (buyer, buyer_cookie) = signed_in(pool).await?;
    let (_, stranger_cookie) = signed_in(pool).await?;
    let listing = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO bazaar_listings(id, owner, kind, form, currency, price, accept_offers, ends_at, state)
         VALUES ($1,$2,'character','auction','coins',100,false,now(),'awaiting_delivery')",
    ).bind(listing).bind(seller).execute(pool).await?;
    sqlx::query(
        "INSERT INTO bazaar_bids(id, listing_id, account, maximum, idempotency_key, leader, price, ends_at)
         VALUES ($1,$2,$3,371,'activity-test',$3,100,now())",
    ).bind(Uuid::now_v7()).bind(listing).bind(buyer).execute(pool).await?;
    sqlx::query(
        "INSERT INTO bazaar_settlements(id, listing_id, buyer, seller, currency, amount, commission, seller_net, reservation, idempotency_key)
         VALUES ($1,$2,$3,$4,'coins',100,10,90,$5,'activity-test')",
    ).bind(Uuid::now_v7()).bind(listing).bind(buyer).bind(seller).bind(Uuid::now_v7())
        .execute(pool).await?;

    let app = router(pool.clone(), true);
    for (cookie, expected, own_listing, bid) in [
        (seller_cookie.as_str(), StatusCode::OK, true, false),
        (buyer_cookie.as_str(), StatusCode::OK, false, true),
        (
            stranger_cookie.as_str(),
            StatusCode::NOT_FOUND,
            false,
            false,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("{ROUTE}?listing={listing}"))
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), expected);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        if expected == StatusCode::OK {
            let html = String::from_utf8(to_bytes(response.into_body(), 32768).await?.to_vec())?;
            assert_eq!(html.contains("Listed price 100 Coins"), own_listing);
            assert_eq!(html.contains("Maximum bid 371 Coins"), bid);
            assert!(html.contains("Settlement pending"));
            assert!(html.contains("<time datetime="));
        }
    }
    sqlx::query(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,ends_at,state)
         SELECT uuidv7(),$1,'character','auction','coins',100,false,now(),'awaiting_delivery'
         FROM generate_series(1,$2)",
    )
    .bind(buyer)
    .bind(PAGE_SIZE as i32 + 1)
    .execute(pool)
    .await?;
    for (lang, bid, state, previous) in [
        (
            "en",
            "Maximum bid 371 Coins",
            "Settlement pending",
            "Previous page",
        ),
        (
            "pl",
            "Maksymalna stawka 371 Monety",
            "Oczekuje na rozliczenie",
            "Poprzednia strona",
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/account/bazaar/activity?listing={listing}"))
                    .header(header::COOKIE, &buyer_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 32768).await?.to_vec())?;
        assert!(html.contains(bid), "{lang}: {bid}");
        assert!(html.contains(state), "{lang}: {state}");
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/account/bazaar/activity?page=1"))
                    .header(header::COOKIE, &buyer_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 32768).await?.to_vec())?;
        assert!(
            html.contains(&format!(r#"href="?page=0">{previous}</a>"#)),
            "{lang}: {previous}"
        );
    }
    sqlx::query(
        "INSERT INTO bazaar_authority_assets
         (listing_id,request_id,world_id,seller_character_id,asset_id,expected_revision,
          session_hash,quantity,publication_consent,input_binding,refusal_code)
         VALUES ($1,$1,$1,$1,$1,1,$2,1,true,'activity-test','CHAR_CMD_BAZAAR_DESTINATION_UNAVAILABLE')",
    )
    .bind(listing)
    .bind([0_u8; 32].as_slice())
    .execute(pool)
    .await?;
    let refused = app
        .clone()
        .oneshot(
            Request::get(format!("{ROUTE}?listing={listing}"))
                .header(header::COOKIE, &buyer_cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(refused.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(refused.into_body(), 32768).await?.to_vec())?;
    assert!(html.contains("Delivery refused"));
    assert!(!html.contains("Settlement pending"));
    assert!(!html.contains("CHAR_CMD_BAZAAR_DESTINATION_UNAVAILABLE"));

    for (method, uri, expected) in [
        (
            Method::GET,
            format!("{ROUTE}?bids=invalid"),
            StatusCode::BAD_REQUEST,
        ),
        (
            Method::GET,
            format!("{ROUTE}?listing=invalid"),
            StatusCode::BAD_REQUEST,
        ),
        (
            Method::GET,
            format!("{ROUTE}?account={seller}"),
            StatusCode::BAD_REQUEST,
        ),
        (Method::POST, ROUTE.to_owned(), StatusCode::FORBIDDEN),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::COOKIE, &buyer_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), expected);
    }
    check_funding_activity(pool, seller, buyer, &seller_cookie, &buyer_cookie).await
}

async fn check_funding_activity(
    pool: &PgPool,
    seller: Uuid,
    buyer: Uuid,
    seller_cookie: &str,
    buyer_cookie: &str,
) -> TestResult {
    let (losing_bidder, losing_cookie) = signed_in(pool).await?;
    let (_, stranger_cookie) = signed_in(pool).await?;
    let order: Uuid = sqlx::query_scalar(
        "WITH quote AS (
             INSERT INTO coin_purchase_quotes
               (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
             VALUES (uuidv7(),$1,uuidv7(),100,100,'USD',2,'testing',now()) RETURNING id,package_id
         )
         INSERT INTO coin_purchase_orders
           (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,
            exponent,environment,payment_intent_id,state,code)
         SELECT uuidv7(),$1,uuidv7(),id,package_id,100,100,'USD',2,'testing',uuidv7(),'processing','test'
         FROM quote RETURNING id",
    )
    .bind(buyer)
    .fetch_one(pool)
    .await?;
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES ($1)")
        .bind(buyer)
        .execute(pool)
        .await?;

    let app = router(pool.clone(), true);
    for (scenario, label, timestamp) in [
        ("open", "Awaiting payment", "2020-01-01T00:00:00Z"),
        (
            "elapsed",
            "The payment deadline has passed.",
            "2020-01-02T00:00:00Z",
        ),
        ("failure", "Auction funding failed", "2020-01-03T00:00:00Z"),
        (
            "annulment",
            "Annulled for nonpayment",
            "2020-01-04T00:00:00Z",
        ),
        (
            "reversal",
            "Auction funding reversal recorded",
            "2020-01-05T00:00:00Z",
        ),
        (
            "reversal-applied",
            "Auction funding reversal recorded",
            "2020-01-06T00:00:00Z",
        ),
        (
            "reversal-active",
            "Auction funding reversal recorded",
            "2020-01-06T00:00:00Z",
        ),
    ] {
        let (listing, reservation) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query(
            "INSERT INTO bazaar_listings
               (id,owner,kind,form,currency,price,accept_offers,ends_at,state,tibia_funding,created_at,updated_at)
             VALUES ($1,$2,'character','auction','coins',100,false,'2019-12-31',
                     $3::text::bazaar_state,true,'2019-01-01','2019-01-01')",
        )
        .bind(listing)
        .bind(seller)
        .bind(if matches!(scenario, "reversal" | "reversal-applied") {
            "awaiting_delivery"
        } else {
            "active"
        })
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO bazaar_bids(id,listing_id,account,maximum,idempotency_key,leader,price,ends_at)
             VALUES (uuidv7(),$1,$2,80,'losing-bid',$2,80,'2019-12-31')",
        )
        .bind(listing)
        .bind(losing_bidder)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO bazaar_bids(id,listing_id,account,maximum,idempotency_key,leader,price,ends_at)
             VALUES (uuidv7(),$1,$2,100,'winning-bid',$2,100,'2019-12-31')",
        )
        .bind(listing)
        .bind(buyer)
        .execute(pool)
        .await?;
        // Losing the funding of an active auction clears the leader; every other step keeps it.
        if !matches!(scenario, "failure" | "reversal-active") {
            sqlx::query(
                "UPDATE bazaar_listings SET leader=$2,leader_max=100,reservation=$3 WHERE id=$1",
            )
            .bind(listing)
            .bind(buyer)
            .bind(reservation)
            .execute(pool)
            .await?;
        }
        if matches!(scenario, "open" | "elapsed" | "annulment") {
            let key: Uuid = sqlx::query_scalar(
                "INSERT INTO bazaar_auction_payment_windows
                   (listing_id,buyer,reservation,price,original_reserve,deadline,forfeit_key)
                 VALUES ($1,$2,$3,100,90,$4::text::timestamptz,
                         $5::text::uuid) RETURNING forfeit_key",
            )
            .bind(listing)
            .bind(buyer)
            .bind(reservation)
            .bind(if scenario == "open" {
                "2100-01-01"
            } else {
                "2020-01-02"
            })
            .bind(match scenario {
                "open" => "016f5e66-e800-7000-8000-000000000001",
                "elapsed" => "016f5e66-e800-7000-8000-000000000002",
                _ => "016f5e66-e800-7000-8000-000000000003",
            })
            .fetch_one(pool)
            .await?;
            if scenario == "annulment" {
                sqlx::query(
                    "WITH operation AS (
                        INSERT INTO wallet_operations(id,kind,account_id,amount)
                        VALUES ($2,'capture',$3,90) RETURNING id
                     )
                     INSERT INTO bazaar_auction_annulments
                       (listing_id,forfeited,forfeit_operation,no_refund_reason,return_operation,created_at)
                     SELECT $1,90,id,'zero_listing_deposit',uuidv7(),'2020-01-04' FROM operation",
                )
                .bind(listing)
                .bind(key)
                .bind(buyer)
                .execute(pool)
                .await?;
            }
        }
        match scenario {
            "failure" => {
                sqlx::query(
                    "WITH failure AS (
                        INSERT INTO bazaar_auction_funding_failures
                          (listing_id,buyer,reservation,reason,deadline,created_at)
                        VALUES ($1,$2,$3,'seller_capacity','2020-01-02','2020-01-03') RETURNING listing_id
                     )
                     INSERT INTO bazaar_authority_assets
                       (listing_id,request_id,world_id,seller_character_id,asset_id,expected_revision,
                        session_hash,quantity,publication_consent,input_binding,cancel_requested)
                     SELECT listing_id,uuidv7(),uuidv7(),uuidv7(),uuidv7(),1,$4,1,true,'funding-test',true
                     FROM failure",
                )
                .bind(listing)
                .bind(buyer)
                .bind(reservation)
                .bind([0_u8; 32].as_slice())
                .execute(pool)
                .await?;
            }
            "reversal" | "reversal-applied" => {
                sqlx::query(
                    "INSERT INTO bazaar_settlements
                       (id,listing_id,buyer,seller,currency,amount,commission,seller_net,reservation,
                        idempotency_key,updated_at)
                     VALUES (uuidv7(),$1,$2,$3,'coins',100,10,90,$4,'funding-reversal','2019-12-31')",
                )
                .bind(listing)
                .bind(buyer)
                .bind(seller)
                .bind(reservation)
                .execute(pool)
                .await?;
                sqlx::query(
                    "INSERT INTO bazaar_funding_reversals(listing_id,order_id) VALUES ($1,$2)",
                )
                .bind(listing)
                .bind(order)
                .execute(pool)
                .await?;
                if scenario == "reversal" {
                    sqlx::query(
                        "INSERT INTO bazaar_reversal_waits(order_id,provider_event_id,created_at)
                         VALUES ($1,'funding-reversal','2020-01-05')",
                    )
                    .bind(order)
                    .execute(pool)
                    .await?;
                } else {
                    sqlx::query(
                        "INSERT INTO coin_purchase_reversals
                           (id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome,created_at)
                         VALUES (uuidv7(),$1,$2,'chargeback','test','funding-reversal',100,100,'debited','2020-01-06')",
                    )
                    .bind(order)
                    .bind(buyer)
                    .execute(pool)
                    .await?;
                }
            }
            "reversal-active" => {
                sqlx::query(
                    "INSERT INTO bazaar_funding_reversals(listing_id,order_id) VALUES ($1,$2)",
                )
                .bind(listing)
                .bind(order)
                .execute(pool)
                .await?;
            }
            _ => {}
        }

        for (cookie, amount) in [
            (seller_cookie, "Listed price"),
            (buyer_cookie, "Gross amount"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(format!("{ROUTE}?listing={listing}"))
                        .header(header::COOKIE, cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK, "{scenario}: {amount}");
            let html = String::from_utf8(to_bytes(response.into_body(), 32768).await?.to_vec())?;
            assert!(
                html.contains(&format!(
                    "Character · {label}</p>\n        <p>{amount} 100 Coins</p>\n        <time datetime=\"{timestamp}\""
                )),
                "{scenario}: expected {label} and {timestamp} on the {amount} row"
            );
        }
        for (cookie, expected) in [
            (&losing_cookie, StatusCode::OK),
            (&stranger_cookie, StatusCode::NOT_FOUND),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(format!("{ROUTE}?listing={listing}"))
                        .header(header::COOKIE, cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), expected, "{scenario}");
            let html = String::from_utf8(to_bytes(response.into_body(), 32768).await?.to_vec())?;
            assert_eq!(html.contains("Bid recorded"), expected == StatusCode::OK);
            assert!(!html.contains(label), "{scenario}: private funding state");
        }
        let (payer, others) = match scenario {
            "open" | "elapsed" => ("bid_settling", "bid_settling"),
            "failure" | "annulment" | "reversal-active" => ("bid_closed", "bid_settling"),
            _ => ("bid_settling", "bid_lost"),
        };
        for (cookie, standing) in [(buyer_cookie, payer), (losing_cookie.as_str(), others)] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(format!("{ROUTE}?listing={listing}"))
                        .header(header::COOKIE, cookie)
                        .body(Body::empty())?,
                )
                .await?;
            let html = String::from_utf8(to_bytes(response.into_body(), 32768).await?.to_vec())?;
            assert_eq!(html.matches("data-standing").count(), 1, "{scenario}");
            assert!(
                html.contains(&format!("data-standing=\"{standing}\"")),
                "{scenario}: expected {standing}"
            );
        }
    }
    Ok(())
}

/// Longer than any digit run in an identifier or a timestamp.
const LEADER_MAXIMUM: i64 = 913_913_913_913_913;

/// Own bids, both listing kinds: (kind, currency, state, phase, leader, English, Polish).
type Standing = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    Option<bool>,
    &'static str,
    &'static str,
);
const STANDINGS: [Standing; 16] = [
    (
        "character",
        "coins",
        "active",
        "open",
        Some(true),
        "You are the highest bidder",
        "Prowadzisz w licytacji",
    ),
    (
        "item",
        "gold",
        "active",
        "open",
        Some(false),
        "Another player leads the auction",
        "W licytacji prowadzi inny gracz",
    ),
    (
        "item",
        "coins",
        "awaiting_delivery",
        "open",
        Some(true),
        "You won the auction",
        "Wygrana licytacja",
    ),
    (
        "character",
        "gold",
        "completed",
        "open",
        Some(true),
        "You won the auction",
        "Wygrana licytacja",
    ),
    (
        "character",
        "coins",
        "completed",
        "open",
        Some(false),
        "Another player won the auction",
        "Licytację wygrał inny gracz",
    ),
    (
        "item",
        "coins",
        "cancelled",
        "open",
        Some(true),
        "The auction ended without a sale",
        "Licytacja zakończona bez sprzedaży",
    ),
    (
        "character",
        "gold",
        "expired",
        "open",
        None,
        "The auction ended without a sale",
        "Licytacja zakończona bez sprzedaży",
    ),
    (
        "character",
        "coins",
        "annulled",
        "open",
        None,
        "The auction ended without a sale",
        "Licytacja zakończona bez sprzedaży",
    ),
    ("item", "gold", "active", "open", None, "", ""),
    (
        "character",
        "coins",
        "active",
        "ended",
        Some(true),
        "The auction is closed and being settled",
        "Licytacja zamknięta, trwa rozliczenie",
    ),
    (
        "item",
        "gold",
        "active",
        "ended",
        Some(false),
        "The auction is closed and being settled",
        "Licytacja zamknięta, trwa rozliczenie",
    ),
    (
        "item",
        "coins",
        "active",
        "cancelling",
        Some(true),
        "The auction is closed and being settled",
        "Licytacja zamknięta, trwa rozliczenie",
    ),
    (
        "character",
        "gold",
        "active",
        "cancelling",
        None,
        "The auction is closed and being settled",
        "Licytacja zamknięta, trwa rozliczenie",
    ),
    (
        "character",
        "coins",
        "active",
        "held",
        Some(true),
        "Suspended",
        "Wstrzymana",
    ),
    (
        "item",
        "gold",
        "active",
        "held-ended",
        Some(false),
        "Suspended",
        "Wstrzymana",
    ),
    (
        "item",
        "coins",
        "active",
        "restricted",
        Some(true),
        "Suspended",
        "Wstrzymana",
    ),
];

async fn check_bid_standing(pool: &PgPool) -> TestResult {
    let (seller, seller_cookie) = signed_in(pool).await?;
    let (bidder, bidder_cookie) = signed_in(pool).await?;
    let (rival, _) = signed_in(pool).await?;
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1),($2) ON CONFLICT DO NOTHING")
        .bind(bidder)
        .bind(rival)
        .execute(pool)
        .await?;
    let app = router(pool.clone(), true);
    for (kind, currency, state, phase, leads, en, pl) in STANDINGS {
        let listing = Uuid::now_v7();
        let leader = leads.map(|own| if own { bidder } else { rival });
        sqlx::query(
            "INSERT INTO bazaar_listings
               (id,owner,kind,form,currency,price,accept_offers,ends_at,state,leader,leader_max,reservation)
             VALUES ($1,$2,$3::text::bazaar_kind,'auction',$4::text::bazaar_currency,100,false,
                     now()+CASE WHEN $7 THEN interval '-1 minute' ELSE interval '1 day' END,
                     $5::text::bazaar_state,$6,CASE WHEN $6 IS NOT NULL THEN $8 END,CASE WHEN $6 IS NOT NULL THEN $1 END)",
        )
        .bind(listing)
        .bind(seller)
        .bind(kind)
        .bind(currency)
        .bind(state)
        .bind(leader)
        .bind(matches!(phase, "ended" | "held-ended"))
        .bind(LEADER_MAXIMUM)
        .execute(pool)
        .await?;
        if phase == "cancelling" {
            sqlx::query(
                "INSERT INTO bazaar_authority_assets
                   (listing_id,request_id,world_id,seller_character_id,asset_id,expected_revision,
                    session_hash,quantity,publication_consent,input_binding,cancel_requested)
                 VALUES ($1,uuidv7(),uuidv7(),uuidv7(),uuidv7(),1,$2,1,true,'standing-test',true)",
            )
            .bind(listing)
            .bind([0_u8; 32].as_slice())
            .execute(pool)
            .await?;
        }
        sqlx::query(
            "INSERT INTO bazaar_bids(id,listing_id,account,maximum,idempotency_key,leader,price,ends_at)
             VALUES ($1,$2,$3,371,'standing-test',$3,100,now())",
        )
        .bind(Uuid::now_v7())
        .bind(listing)
        .bind(bidder)
        .execute(pool)
        .await?;
        if currency == "coins" && state == "active" && phase == "open" && leads == Some(true) {
            sqlx::query("INSERT INTO bazaar_coin_holds(id,account_id,amount) VALUES($1,$2,38),($1,$3,76543)")
                .bind(listing).bind(bidder).bind(rival).execute(pool).await?;
            let reference: Uuid =
                sqlx::query_scalar("SELECT id FROM bazaar_bids WHERE listing_id=$1 AND account=$2")
                    .bind(listing)
                    .bind(bidder)
                    .fetch_one(pool)
                    .await?;
            for cookie in [&bidder_cookie, &seller_cookie] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::get(format!("{ROUTE}?listing={listing}&bids=true"))
                            .header(header::COOKIE, cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                if cookie == &seller_cookie {
                    assert_eq!(response.status(), StatusCode::NOT_FOUND);
                } else {
                    assert_eq!(response.status(), StatusCode::OK);
                    let html =
                        String::from_utf8(to_bytes(response.into_body(), 32768).await?.to_vec())?;
                    assert!(html.contains("Bid reserve: 38 Coins"));
                    assert!(html.contains(&reference.to_string()));
                    assert!(!html.contains("76543 Coins"));
                    assert!(!html.contains(r#"data-activity="settlements""#));
                }
            }
        }
        // The fences refuse new bids, so they follow the bid.
        if phase.starts_with("held") {
            sqlx::query(
                "INSERT INTO bazaar_moderation_holds(listing_id,revision,actor,reason)
                 VALUES ($1,1,$2,'standing test hold')",
            )
            .bind(listing)
            .bind(rival)
            .execute(pool)
            .await?;
        }
        if phase == "restricted" {
            // Any restriction fences an item listing without a verified receipt.
            sqlx::query(
                "INSERT INTO bazaar_item_restrictions
                   (id,world_id,family,production_key,revision_ref,minimum_value,denied,actor,reason)
                 VALUES (uuidv7(),uuidv7(),'item','fixture','fixture',1,true,$1,'standing test restriction')",
            )
            .bind(rival)
            .execute(pool)
            .await?;
        }
        for (lang, expected) in [("en", en), ("pl", pl)] {
            for (cookie, own_bid) in [(&bidder_cookie, true), (&seller_cookie, false)] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::get(format!("/{lang}/account/bazaar/activity?listing={listing}"))
                            .header(header::COOKIE, cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::OK);
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 32768).await?.to_vec())?;
                let shown = own_bid && !expected.is_empty();
                assert_eq!(
                    html.contains("data-standing"),
                    shown,
                    "{lang}: {kind} {state} {phase} {leads:?}"
                );
                assert_eq!(
                    shown && html.contains(expected),
                    shown,
                    "{lang}: {kind} {state} {phase} {leads:?}"
                );
                // The rival's private maximum stays private.
                assert!(!html.contains(&LEADER_MAXIMUM.to_string()));
                assert!(!html.contains(&rival.to_string()));
            }
        }
    }
    Ok(())
}
