use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use sha2::{Digest, Sha256};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::sync::Notify;
use tower::ServiceExt;

const NATIVE_PATH: &str = "/api/v1/native-account/coin-purchases";

fn app(fixture: &Fixture, pool: PgPool) -> TestResult<Router> {
    let service = crate::coin_store::CoinPurchases::new(
        pool.clone(),
        fixture.service.settings.clone(),
        TestProvider::new(&[9; 32])?,
        Arc::new(Host(pool)),
    );
    Ok(crate::coin_http::router(
        fixture.pool.clone(),
        Some(Arc::new(service)),
    ))
}

async fn overlap_create(
    fixture: &Fixture,
    request: Request<Body>,
    commit_winner: impl AsyncFnOnce() -> TestResult,
) -> TestResult<Response> {
    let missed = Arc::new(Notify::new());
    let committed = Arc::new(Notify::new());
    let first_release = AtomicBool::new(true);
    let pool = fixture
        .pool
        .options()
        .clone()
        .max_connections(1)
        .after_release({
            let (missed, committed) = (missed.clone(), committed.clone());
            move |_, _| {
                let (missed, committed) = (missed.clone(), committed.clone());
                let first = first_release.swap(false, Ordering::Relaxed);
                Box::pin(async move {
                    // Hold the only service connection after the initial lookup.
                    // Session middleware and the winning handler use another pool.
                    if first {
                        missed.notify_one();
                        committed.notified().await;
                    }
                    Ok(true)
                })
            }
        })
        .connect_lazy_with((*fixture.pool.connect_options()).clone());
    let replay = app(fixture, pool.clone())?.oneshot(request);
    let winner = async {
        missed.notified().await;
        let result = commit_winner().await;
        committed.notify_one();
        result
    };
    let (response, winner) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(replay, winner)
    })
    .await?;
    pool.close().await;
    winner?;
    Ok(response?)
}

fn native_post(payer: Uuid, request: CoinOrderRequest) -> TestResult<Request<Body>> {
    Ok(Request::post(format!("{NATIVE_PATH}/orders"))
        .header(header::AUTHORIZATION, format!("Bearer {payer}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "version": VERSION,
                "request_id": request.request_id,
                "quote_id": request.quote_id,
                "package_id": request.package_id,
                "character_id": request.character_id,
            })
            .to_string(),
        ))?)
}

async fn assert_one_binding(fixture: &Fixture, request: CoinOrderRequest) -> TestResult {
    let (orders, consumed): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM coin_purchase_orders),
                (SELECT count(*) FROM coin_purchase_quotes WHERE id=$1 AND consumed_at IS NOT NULL)",
    )
    .bind(request.quote_id)
    .fetch_one(&fixture.pool)
    .await?;
    assert_eq!((orders, consumed), (1, 1));
    Ok(())
}

#[tokio::test]
async fn postgres_native_concurrent_replay_after_character_transfer() -> TestResult {
    let fixture = Fixture::open().await?;
    let payer = fixture.payer;
    let character = Uuid::now_v7();
    let buyer = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
         VALUES ($1,$2,now(),'unused','active','en')",
    )
    .bind(buyer)
    .bind(format!("{buyer}@example.invalid"))
    .execute(&fixture.pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
         VALUES ($1,$2,uuidv7(),'Replay character','AVAILABLE')",
    )
    .bind(payer)
    .bind(character)
    .execute(&fixture.pool)
    .await?;
    let mut packages = fixture
        .service
        .catalogue(payer, Some(character))
        .await?
        .packages;
    let quote = packages.pop().ok_or("missing package")?;
    let request = CoinOrderRequest {
        request_id: Uuid::now_v7(),
        package_id: quote.id,
        quote_id: quote.quote_id,
        character_id: Some(character),
    };
    let other_quote = fixture
        .service
        .catalogue(payer, Some(character))
        .await?
        .packages
        .pop()
        .ok_or("missing second quote")?;
    let winner = app(&fixture, fixture.pool.clone())?;
    let response = overlap_create(&fixture, native_post(payer, request)?, async || {
        let response = winner.clone().oneshot(native_post(payer, request)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let mut tx = fixture.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE account_characters SET account_id=$2 WHERE character_id=$1")
            .bind(character)
            .bind(buyer)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    })
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let replay: Value = serde_json::from_slice(&to_bytes(response.into_body(), 8192).await?)?;
    let order = fixture.service.order(payer, request.request_id).await?;
    assert_eq!(replay, serde_json::to_value(order)?);

    // A new router and pool resolve the same persisted binding.
    let restarted_pool = fixture
        .pool
        .options()
        .clone()
        .connect_with((*fixture.pool.connect_options()).clone())
        .await?;
    let restarted = app(&fixture, restarted_pool.clone())?;
    let status = restarted
        .clone()
        .oneshot(
            Request::get(format!("{NATIVE_PATH}/requests/{}", request.request_id))
                .header(header::AUTHORIZATION, format!("Bearer {payer}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(status.status(), StatusCode::OK);
    assert_eq!(
        replay,
        serde_json::from_slice::<Value>(&to_bytes(status.into_body(), 8192).await?)?
    );
    let catalogue = restarted
        .clone()
        .oneshot(
            Request::get(format!("{NATIVE_PATH}/catalogue"))
                .header(header::AUTHORIZATION, format!("Bearer {payer}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(catalogue.status(), StatusCode::OK);
    let catalogue: Value = serde_json::from_slice(&to_bytes(catalogue.into_body(), 8192).await?)?;
    assert_eq!(catalogue["recent_orders"], json!([replay]));
    let retry = restarted
        .clone()
        .oneshot(native_post(payer, request)?)
        .await?;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(
        replay,
        serde_json::from_slice::<Value>(&to_bytes(retry.into_body(), 8192).await?)?
    );

    for (account, request, expected) in [
        (
            payer,
            CoinOrderRequest {
                quote_id: other_quote.quote_id,
                ..request
            },
            StatusCode::CONFLICT,
        ),
        (
            payer,
            CoinOrderRequest {
                request_id: Uuid::now_v7(),
                quote_id: other_quote.quote_id,
                ..request
            },
            StatusCode::FORBIDDEN,
        ),
        (buyer, request, StatusCode::CONFLICT),
    ] {
        let response = restarted
            .clone()
            .oneshot(native_post(account, request)?)
            .await?;
        assert_eq!(response.status(), expected);
    }
    let buyer_status = restarted
        .clone()
        .oneshot(
            Request::get(format!("{NATIVE_PATH}/requests/{}", request.request_id))
                .header(header::AUTHORIZATION, format!("Bearer {buyer}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(buyer_status.status(), StatusCode::NOT_FOUND);
    let disabled = crate::coin_http::router(fixture.pool.clone(), None);
    assert_eq!(
        disabled
            .oneshot(native_post(payer, request)?)
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_one_binding(&fixture, request).await?;
    drop(restarted);
    restarted_pool.close().await;
    fixture.close().await
}

#[tokio::test]
async fn postgres_browser_concurrent_replay_after_purchase_hold() -> TestResult {
    for lang in ["en", "pl"] {
        let fixture = Fixture::open().await?;
        let payer = fixture.payer;
        let request = fixture.request().await?;
        let fresh = fixture.request().await?;
        let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        let csrf = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,idle_expires_at,absolute_expires_at)
             VALUES ($1,$2,$3,'test',now()+interval '30 minutes',now()+interval '1 day')",
        )
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(&csrf)
        .bind(payer)
        .execute(&fixture.pool)
        .await?;
        let cookie = format!("{}={token}", oteryn_web::session::COOKIE_NAME);
        let panel = format!("/{lang}/panel/payments/coin-checkout");
        let post = |request: CoinOrderRequest, csrf: &str| {
            Request::post(&panel)
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "action=order&package={}&quote={}&request={}&_csrf={csrf}",
                    request.package_id, request.quote_id, request.request_id
                )))
        };

        let winner = app(&fixture, fixture.pool.clone())?;
        let response = overlap_create(&fixture, post(request, &csrf)?, async || {
            let response = winner.clone().oneshot(post(request, &csrf)?).await?;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            let order = fixture.service.order(payer, request.request_id).await?;
            sqlx::query(
                "INSERT INTO coin_purchase_holds(account_id,order_id,reason)
                 VALUES ($1,$2,'reversal_insufficient_balance')",
            )
            .bind(payer)
            .bind(order.order_id)
            .execute(&fixture.pool)
            .await?;
            Ok(())
        })
        .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{lang}");
        let order = fixture.service.order(payer, request.request_id).await?;
        let detail = format!("{}?lang={lang}", crate::coin::checkout_path(order.order_id));
        assert_eq!(response.headers()[header::LOCATION], detail);

        for (path, content) in [
            (panel.as_str(), format!("href=\"{detail}\"")),
            (detail.as_str(), "data-payment-state".to_owned()),
        ] {
            let response = winner
                .clone()
                .oneshot(
                    Request::get(path)
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 16384).await?.to_vec())?;
            assert!(html.contains(&format!("<html lang=\"{lang}\">")));
            assert!(html.contains(&content));
        }

        for (request, csrf, expected) in [
            (request, "invalid", StatusCode::FORBIDDEN),
            (
                CoinOrderRequest {
                    quote_id: fresh.quote_id,
                    ..request
                },
                csrf.as_str(),
                StatusCode::CONFLICT,
            ),
            (fresh, csrf.as_str(), StatusCode::CONFLICT),
        ] {
            let response = winner.clone().oneshot(post(request, csrf)?).await?;
            assert_eq!(response.status(), expected);
            assert!(response.headers().get(header::LOCATION).is_none());
        }
        let audits: (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE action='coin_purchase.request_replay_refused'),
                    count(*) FILTER (WHERE action='coin_purchase.payment_refused')
             FROM audit_log",
        )
        .fetch_one(&fixture.pool)
        .await?;
        assert_eq!(audits, (1, 1));
        assert_one_binding(&fixture, request).await?;
        fixture.close().await?;
    }
    Ok(())
}
