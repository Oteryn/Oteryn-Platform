use super::{Fixture, Host, TestProvider, TestResult, Uuid};
use crate::{
    account,
    coin::checkout_path,
    coin_http,
    coin_store::CoinPurchases,
    refund_policy::{Dispatch, JOB_KIND, Refund},
};
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    middleware,
    routing::get,
};
use oteryn_db::outbox::{self, Cleanup};
use oteryn_web::{
    csrf::CsrfConfig,
    session::{self, BrowserSession, PrivilegeChange, SessionLayer},
};
use sqlx::PgPool;
use std::sync::Arc;
use tower::ServiceExt;

const ORIGIN: &str = "https://portal.example";

fn sandbox_settings(key: &str) -> Option<String> {
    match key {
        "PORTAL_COIN_PURCHASES_ENABLED" | "OTERYN_REFUNDS_ENABLED" => Some("true".into()),
        "OTERYN_ENV" => Some("testing".into()),
        "OTERYN_PUBLIC_ORIGIN" => Some(ORIGIN.into()),
        _ => None,
    }
}

async fn login(pool: &PgPool, payer: Uuid) -> TestResult<(String, String)> {
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
         VALUES ($1,$2,now(),'unused','active','en') ON CONFLICT (id) DO NOTHING",
    )
    .bind(payer)
    .bind(format!("{payer}@example.invalid"))
    .execute(pool)
    .await?;
    let response = Router::new()
        .route(
            "/login",
            get(
                move |Extension(session): Extension<BrowserSession>| async move {
                    session::rotate(&session, PrivilegeChange::Login(payer))
                        .await
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                    session
                        .csrf_token()
                        .await
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
                },
            ),
        )
        .route_layer(middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            session::middleware,
        ))
        .oneshot(Request::get("/login").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing session cookie")?
        .to_owned();
    let token = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    Ok((cookie, token))
}

async fn page(app: &Router, path: &str, cookie: &str) -> TestResult<String> {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header(header::COOKIE, cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 65536).await?.to_vec(),
    )?)
}

async fn submit(app: &Router, path: &str, cookie: &str, form: &str) -> TestResult<StatusCode> {
    let response = app
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, ORIGIN)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form.to_owned()))?,
        )
        .await?;
    Ok(response.status())
}

#[tokio::test]
async fn postgres_sandbox_checkout_recovers_the_original_refund_after_final_lease_expiry()
-> TestResult {
    let mut db = Fixture::open().await?;
    db.service.coin_maturity = true;
    let order = db
        .service
        .create_order(db.payer, &db.request().await?)
        .await?;
    let paid = db
        .service
        .sandbox_complete(db.payer, order.order_id, true)
        .await?;
    let receipt = paid.receipt_id.ok_or("paid order lacks receipt")?;
    let checkout = checkout_path(order.order_id);

    let provider = TestProvider::new(&[9; 32])?;
    let service = || {
        CoinPurchases::new(
            db.pool.clone(),
            db.service.settings.clone(),
            provider.clone(),
            Arc::new(Host(db.pool.clone())),
        )
    };
    let mut disabled = service();
    disabled.refunds = None;
    let (cookie, csrf) = login(&db.pool, db.payer).await?;
    let post_path = format!("{checkout}?lang=en");
    let request = Uuid::now_v7();
    let action = format!("action=refund&refund_request={request}&coins=100");
    let form = format!("{action}&_csrf={csrf}");
    let csrf_config = CsrfConfig {
        trusted_origins: vec![ORIGIN.into()],
        ..Default::default()
    };
    let off = coin_http::router(db.pool.clone(), Some(Arc::new(disabled)))
        .layer(Extension(csrf_config.clone()));
    assert!(
        !page(&off, &post_path, &cookie)
            .await?
            .contains("value=\"refund\"")
    );
    assert_eq!(
        submit(&off, &post_path, &cookie, &form).await?,
        StatusCode::NOT_FOUND
    );

    let service = service().with_test_refunds("testing");
    let app = coin_http::router(db.pool.clone(), Some(Arc::new(service)))
        .merge(account::router(
            db.pool.clone(),
            account::Flags {
                panel_premium_payments: true,
            },
        ))
        .layer(Extension(csrf_config));
    for lang in ["pl", "en"] {
        assert!(
            page(&app, &format!("{checkout}?lang={lang}"), &cookie)
                .await?
                .contains("value=\"refund\"")
        );
        let history = page(&app, &format!("/{lang}/panel/payments"), &cookie).await?;
        assert_eq!(
            history.contains(&checkout),
            std::env::var("OTERYN_REFUNDS_ENABLED").as_deref() == Ok("true")
        );
    }
    assert_eq!(
        submit(&app, &post_path, &cookie, &action).await?,
        StatusCode::FORBIDDEN
    );
    let (foreign_cookie, foreign_csrf) = login(&db.pool, Uuid::now_v7()).await?;
    assert_eq!(
        submit(
            &app,
            &post_path,
            &foreign_cookie,
            &format!("{action}&_csrf={foreign_csrf}")
        )
        .await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        submit(
            &app,
            &post_path,
            &cookie,
            &form.replace("coins=100", "coins=0")
        )
        .await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        submit(&app, &post_path, &cookie, &form).await?,
        StatusCode::SEE_OTHER
    );

    // A different worker takes the last attempt, then loses its lease before settling.
    sqlx::query("UPDATE outbox SET attempts=max_attempts-1 WHERE kind=$1")
        .bind(JOB_KIND)
        .execute(&db.pool)
        .await?;
    let jobs = outbox::claim(&db.pool, 10, 60).await?;
    let [job] = jobs.as_slice() else {
        return Err("expected one job".into());
    };
    assert_eq!(job.kind, JOB_KIND);
    let booking: Refund = serde_json::from_str(&job.payload)?;
    assert_eq!(booking.request_id, request);
    sqlx::query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE id=$1")
        .bind(job.id)
        .execute(&db.pool)
        .await?;
    assert!(outbox::claim(&db.pool, 10, 60).await?.is_empty());

    let off_lookup = |key: &str| match key {
        "OTERYN_REFUNDS_ENABLED" => None,
        _ => sandbox_settings(key),
    };
    assert!(Dispatch::configured(db.pool.clone(), off_lookup).is_none());
    assert!(Dispatch::configured_recovery(db.pool.clone(), off_lookup).is_none());
    let before: (String, i64, i64) = sqlx::query_as(
        "SELECT state, (SELECT amount FROM wallet_incoming_capacity WHERE id=$2),
                (SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$3)
         FROM outbox WHERE id=$1",
    )
    .bind(job.id)
    .bind(request)
    .bind(order.order_id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(before, ("dead".into(), 100, 0));

    let recovery = Dispatch::configured_recovery(db.pool.clone(), sandbox_settings)
        .ok_or("sandbox worker has no refund recovery consumer")?;
    sqlx::query(
        "UPDATE outbox SET payload=jsonb_set(payload, '{amount,minor_units}', '1') WHERE id=$1",
    )
    .bind(job.id)
    .execute(&db.pool)
    .await?;
    assert_eq!(
        recovery.clean().await,
        Err(crate::Error::InvalidInput.to_string())
    );
    let reserved: i64 =
        sqlx::query_scalar("SELECT amount FROM wallet_incoming_capacity WHERE id=$1")
            .bind(request)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(reserved, 100);
    recovery.clean().await?; // The malformed job is backed off.
    sqlx::query("UPDATE outbox SET payload=$2,run_after=clock_timestamp() WHERE id=$1")
        .bind(job.id)
        .bind(serde_json::to_value(&booking)?)
        .execute(&db.pool)
        .await?;

    let restarted = Dispatch::configured_recovery(db.pool.clone(), sandbox_settings)
        .ok_or("restarted sandbox worker has no refund recovery consumer")?;
    let (first, second) = tokio::join!(restarted.clean(), recovery.clean());
    first?;
    second?;
    let settled: bool = sqlx::query_scalar(
        "SELECT state='done' AND NOT EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$2)
         FROM outbox WHERE id=$1",
    )
    .bind(job.id)
    .bind(request)
    .fetch_one(&db.pool)
    .await?;
    assert!(settled);
    Dispatch::configured(db.pool.clone(), sandbox_settings)
        .ok_or("sandbox worker has no refund delivery consumer")?
        .deliver(job)
        .await?;
    assert_eq!(
        submit(&app, &post_path, &cookie, &form).await?,
        StatusCode::SEE_OTHER
    );
    // Exercise the state a worker sees if settlement commits but ack is lost.
    assert_eq!(
        sqlx::query("UPDATE outbox SET state='dead',run_after=clock_timestamp() WHERE id=$1 AND state='done'")
            .bind(job.id).execute(&db.pool).await?.rows_affected(),
        1
    );
    restarted.clean().await?;

    let after: (String, bool, bool, i64, i64, String) = sqlx::query_as(
        "SELECT state,attempts=max_attempts,NOT EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$2),
                (SELECT count(*) FROM wallet_operations WHERE reference_id=$3 AND reason='coin-purchase-refund'),
                (SELECT count(*) FROM audit_log WHERE request_id=$2 AND action='coin_purchase.refund_dispatched'
                   AND after->>'provider_reference'='refund:'||$4::uuid::text),
                (SELECT state FROM payment_intents WHERE id=$4)
         FROM outbox WHERE id=$1 AND payload=$5 AND idempotency_key=$3::uuid::text",
    ).bind(job.id).bind(request).bind(order.order_id).bind(booking.intent)
        .bind(serde_json::to_value(&booking)?).fetch_one(&db.pool).await?;
    assert_eq!(after, ("done".into(), true, true, 1, 1, "refunded".into()));
    let reversal: (String, i64) = sqlx::query_as(
        "SELECT outcome,debited FROM coin_purchase_reversals WHERE id=$1 AND order_id=$2",
    )
    .bind(request)
    .bind(order.order_id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(reversal, ("debited".into(), 100));
    assert_eq!(db.service.balance(db.payer).await?.total_coins, 0);
    let refunded = db.service.order(db.payer, order.request_id).await?;
    assert_eq!(refunded.code, "COIN_ORDER_REFUNDED");
    assert_eq!(
        db.service.catalogue(db.payer, None).await?.recent_orders,
        [refunded]
    );
    for (lang, label) in [("pl", "Zwrócona"), ("en", "Refunded")] {
        let checkout_html = page(&app, &format!("{checkout}?lang={lang}"), &cookie).await?;
        assert!(checkout_html.contains(label));
        assert!(!checkout_html.contains("value=\"refund\""));
        let orders = page(
            &app,
            &format!("/{lang}/panel/payments/coin-checkout"),
            &cookie,
        )
        .await?;
        assert!(orders.contains(label));
        assert!(orders.contains(&format!("{checkout}?lang={lang}")));
        let history = page(&app, &format!("/{lang}/panel/payments"), &cookie).await?;
        assert!(history.contains(label));
        assert!(!history.contains(&checkout));
        assert!(
            page(
                &app,
                &format!("/{lang}/panel/payments/receipts/{receipt}"),
                &cookie
            )
            .await?
            .contains(label)
        );
    }
    db.close().await
}
