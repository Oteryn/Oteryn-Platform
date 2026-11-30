mod maturity_support;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use maturity_support::{Database, TestResult};
use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
use oteryn_wallet::{Error, Refusal, wire};
use time::Duration;
use tower::ServiceExt;
use uuid::Uuid;

const PEER: &str = "maturity.test.invalid";
const OTHER_PEER: &str = "other-maturity.test.invalid";

fn app(db: &Database, maturity: bool) -> TestResult<Router> {
    let identities = IdentityMap::new(vec![
        Binding {
            identity: Identity::san(PEER)?,
            group: "game-coins".into(),
        },
        Binding {
            identity: Identity::san(OTHER_PEER)?,
            group: "game-coins".into(),
        },
    ])?;
    let wallet = db.wallet(maturity);
    Ok(wire::router(
        wallet.clone(),
        wire::Flags {
            market: true,
            transfers: true,
        },
        identities.clone(),
    )
    .merge(wallet.coin_v2_router(maturity, identities)))
}

async fn call(app: Router, path: &str, body: Option<String>) -> TestResult<(StatusCode, String)> {
    call_as(app, path, body, PEER).await
}

async fn call_as(
    app: Router,
    path: &str,
    body: Option<String>,
    peer: &str,
) -> TestResult<(StatusCode, String)> {
    let mut request = match body {
        Some(body) => Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(body))?,
        None => Request::get(path).body(Body::empty())?,
    };
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(Identity::san(
            peer,
        )?));
    let response = app.oneshot(request).await?;
    Ok((
        response.status(),
        String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?,
    ))
}

fn offer(operation: Uuid, seller: Uuid) -> String {
    format!(
        r#"{{"operation_id":"{operation}","seller_account_id":"{seller}","amount":"100","gold_price":"10"}}"#
    )
}

async fn approve_offer(db: &Database, operation: Uuid, seller: Uuid) -> TestResult<String> {
    let session = Uuid::now_v7();
    let intent = Uuid::now_v7();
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
    .await?;
    let request = offer(operation, seller);
    let request = format!(
        r#"{},"intent_id":"{intent}","session_id":"{session}"}}"#,
        request.trim_end_matches('}')
    );
    let publisher = [vec![1, PEER.len().try_into()?], PEER.as_bytes().to_vec()].concat();
    sqlx::query(
        "INSERT INTO wallet_market_scopes(publisher,authority,world,generation)
         VALUES ($1,'game','maturity-test','00000000000000000001')
         ON CONFLICT (publisher) DO NOTHING",
    )
    .bind(&publisher)
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO wallet_coin_wire_intents(operation_id,intent_id,route,publisher,
             account_id,security_generation,session_id,request_digest,expires_at,market_generation)
         SELECT $1,$2,'market/offers',$3,id,native_security_generation,$4,sha256($5),
                clock_timestamp()+interval '10 minutes',s.generation
         FROM accounts JOIN wallet_market_scopes s ON s.publisher=$3 WHERE id=$6",
    )
    .bind(operation)
    .bind(intent)
    .bind(publisher)
    .bind(session)
    .bind(request.as_bytes())
    .bind(seller)
    .execute(&db.pool)
    .await?;
    Ok(request)
}

#[tokio::test]
async fn legacy_peer_cannot_create_fresh_market_offer_in_maturity_scope() -> TestResult {
    let db = Database::open().await?;
    let scenario = async {
        let (seller, purchase, operation) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        db.account(seller).await?;
        let purchased = db.clock().await?;
        db.credit_purchase(seller, purchase, purchased, 100, true)
            .await?;
        db.set_clock(purchased + Duration::days(30)).await?;
        let wallet = db.wallet(true);
        let before = wallet.maturity_balance(seller).await?;
        assert_eq!(
            (before.transferable, before.pending, before.reserved),
            (100, 0, 0)
        );

        let (status, body) = call(
            app(&db, true)?,
            "/internal/v1/coins/market/offers",
            Some(offer(operation, seller)),
        )
        .await?;
        let after = wallet.maturity_balance(seller).await?;
        let offers: i64 =
            sqlx::query_scalar("SELECT count(*) FROM wallet_reservations WHERE account_id=$1")
                .bind(seller)
                .fetch_one(&db.pool)
                .await?;
        let recorded = wallet.operation(operation).await?;
        TestResult::Ok((status, body, before, after, offers, recorded.is_some()))
    }
    .await;
    let cleanup = db.close().await;
    let (status, body, before, after, offers, recorded) = scenario?;
    cleanup?;
    assert!(
        !status.is_success() && after == before && offers == 0 && !recorded,
        "legacy offer must refuse with no Wallet effects; HTTP {status} {body}; \
         available {} -> {}, reserved {} -> {}; offers={offers}; operation_recorded={recorded}",
        before.available,
        after.available,
        before.reserved,
        after.reserved
    );
    Ok(())
}

#[tokio::test]
async fn known_maturity_refusal_remains_inspectable_by_operation_id() -> TestResult {
    let db = Database::open().await?;
    let scenario = async {
        let (seller, purchase, operation) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        db.account(seller).await?;
        let purchased = db.clock().await?;
        db.credit_purchase(seller, purchase, purchased, 100, true)
            .await?;
        let wallet = db.wallet(true);
        let before = wallet.maturity_balance(seller).await?;
        approve_offer(&db, operation, seller).await?;
        let refused = wallet.reserve_offer(operation, seller, 100, 10).await;
        assert!(
            matches!(refused, Err(Error::Refused(Refusal::CoinsPendingMaturity {
                transferable: 0, eligible_at,
            })) if eligible_at == purchased + Duration::days(30)),
            "{refused:?}"
        );
        assert_eq!(wallet.maturity_balance(seller).await?, before);
        let app = app(&db, true)?;
        let path = format!("/internal/v2/coins/operations/{operation}");
        let (status, body) = call(app.clone(), &path, None).await?;
        assert_eq!(
            call_as(app.clone(), &path, None, OTHER_PEER).await?,
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                r#"{"result":"unknown_account"}"#.into(),
            )
        );

        let wire_operation = Uuid::now_v7();
        let request = approve_offer(&db, wire_operation, seller).await?;
        let reply = call(
            app.clone(),
            "/internal/v2/coins/market/offers",
            Some(request),
        )
        .await?;
        assert_eq!(reply, (StatusCode::CONFLICT, body.clone()));
        let wire_path = format!("/internal/v2/coins/operations/{wire_operation}");
        db.set_clock(purchased + Duration::days(30)).await?;
        assert_eq!(
            call(app, &wire_path, None).await?,
            (StatusCode::OK, body.clone())
        );
        TestResult::Ok((status, body))
    }
    .await;
    let cleanup = db.close().await;
    let (status, body) = scenario?;
    cleanup?;
    assert!(
        status == StatusCode::OK && body.contains("\"coins_pending_maturity\""),
        "operation lookup must expose the known maturity refusal; HTTP {status} {body:?}"
    );
    Ok(())
}

#[tokio::test]
async fn flag_off_keeps_legacy_offer_lookup_and_release_after_top_up() -> TestResult {
    let db = Database::open().await?;
    let scenario = async {
        let (seller, purchase, operation, release) = (
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
        );
        db.account(seller).await?;
        db.credit_purchase(seller, purchase, db.clock().await?, 100, false)
            .await?;
        let app = app(&db, false)?;
        let request = offer(operation, seller);
        let (status, original) = call(
            app.clone(),
            "/internal/v1/coins/market/offers",
            Some(request.clone()),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{original}");
        let replay = original.replacen(r#""result":"ok""#, r#""result":"replay""#, 1);
        assert_ne!(original, replay);
        assert_eq!(
            call(app.clone(), &format!("/internal/v1/coins/operations/{operation}"), None).await?,
            (StatusCode::OK, original)
        );
        assert_eq!(
            call(app.clone(), "/internal/v1/coins/market/offers", Some(request)).await?,
            (StatusCode::OK, replay)
        );

        let (status, body) = call(
            app,
            "/internal/v1/coins/market/cancellations",
            Some(format!(
                r#"{{"operation_id":"{release}","seller_account_id":"{seller}","reservation_id":"{operation}"}}"#
            )),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let after = db.wallet(false).maturity_balance(seller).await?;
        assert_eq!((after.transferable, after.pending, after.reserved), (100, 0, 0));
        let maturity_rows: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM wallet_purchase_lots),
                    (SELECT count(*) FROM wallet_lot_allocations),
                    (SELECT count(*) FROM wallet_maturity_receipts)",
        )
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(maturity_rows, (0, 0, 0));
        Ok(())
    }
    .await;
    let cleanup = db.close().await;
    scenario.and(cleanup)
}
