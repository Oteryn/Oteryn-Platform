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

fn app(db: &Database, maturity: bool) -> TestResult<Router> {
    let identities = IdentityMap::new(vec![Binding {
        identity: Identity::san("maturity.test.invalid")?,
        group: "game-coins".into(),
    }])?;
    Ok(wire::router(
        db.wallet(maturity),
        wire::Flags {
            market: true,
            transfers: true,
        },
        identities,
    ))
}

async fn call(app: Router, path: &str, body: Option<String>) -> TestResult<(StatusCode, String)> {
    let mut request = match body {
        Some(body) => Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(body))?,
        None => Request::get(path).body(Body::empty())?,
    };
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(Identity::san(
            "maturity.test.invalid",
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
        let refused = wallet.reserve_offer(operation, seller, 100, 10).await;
        assert!(
            matches!(refused, Err(Error::Refused(Refusal::CoinsPendingMaturity {
                transferable: 0, eligible_at,
            })) if eligible_at == purchased + Duration::days(30)),
            "{refused:?}"
        );
        assert_eq!(wallet.maturity_balance(seller).await?, before);
        let (status, body) = call(
            app(&db, true)?,
            &format!("/internal/v2/coins/operations/{operation}"),
            None,
        )
        .await?;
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
