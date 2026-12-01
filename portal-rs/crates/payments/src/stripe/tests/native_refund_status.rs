use std::time::Duration;

use axum::http::Method;
use oteryn_db::outbox::{self, Cleanup};

use super::*;
use crate::refund_policy::{Dispatch, EXHAUSTED_CODE, JOB_KIND, QUEUED_CODE};

const API: &str = "/api/v1/native-account/coin-purchases";

#[derive(Clone, Copy, Debug)]
enum Route {
    Catalogue,
    Status,
    Reconcile,
    Replay,
}

impl Route {
    fn request(self, order: &CoinOrder, bearer: &str) -> TestResult<Request<Body>> {
        let request_id = order.request_id;
        let (method, suffix) = match self {
            Self::Catalogue => (Method::GET, "/catalogue".into()),
            Self::Status => (Method::GET, format!("/requests/{request_id}")),
            Self::Reconcile => (Method::POST, format!("/requests/{request_id}/reconcile")),
            Self::Replay => (Method::POST, "/orders".into()),
        };
        let body = if matches!(self, Self::Replay) {
            Body::from(
                json!({
                    "version": 1,
                    "request_id": request_id,
                    "package_id": order.package_id,
                    "quote_id": order.quote_id,
                    "character_id": order.character_id,
                })
                .to_string(),
            )
        } else {
            Body::empty()
        };
        Ok(Request::builder()
            .method(method)
            .uri(format!("{API}{suffix}"))
            .header("authorization", format!("Bearer {bearer}"))
            .body(body)?)
    }

    async fn assert_order(
        self,
        response: axum::response::Response,
        order: &CoinOrder,
        code: &str,
    ) -> TestResult {
        assert_eq!(response.status(), StatusCode::OK, "{self:?}");
        assert_eq!(response.headers()["cache-control"], "no-store");
        let mut actual: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
        if matches!(self, Self::Catalogue) {
            let recent = actual["recent_orders"]
                .as_array_mut()
                .ok_or("recent orders")?;
            assert_eq!(recent.len(), 1);
            actual = recent.remove(0);
        }
        let mut expected = serde_json::to_value(order)?;
        expected["code"] = json!(code);
        assert_eq!(actual, expected, "{self:?}");
        Ok(())
    }
}

struct BookedRefund {
    h: Harness,
    stripe: StripeProvider,
    remote: Arc<QualifiedRemote>,
    order: CoinOrder,
    worker: PgPool,
    dispatch: Dispatch,
    job: outbox::Job,
}

impl BookedRefund {
    async fn new() -> TestResult<Self> {
        let remote = Arc::new(QualifiedRemote {
            refund_conflict: true,
            ..Default::default()
        });
        let (h, stripe) = Harness::qualified(remote.clone()).await?;
        let order = h.new_order().await?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        h.deliver(
            &charge_capture(
                &order,
                "native_refund_status",
                webhook::now()?,
                authenticated_card(),
            ),
            StatusCode::OK,
        )
        .await?;
        h.coins
            .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
            .await?;
        let order = h.coins.order(h.payer, order.request_id).await?;
        assert_eq!(order.code, QUEUED_CODE);
        let worker = PgPoolOptions::new()
            .connect_with(
                h.pool
                    .connect_options()
                    .as_ref()
                    .clone()
                    .options([("search_path", h.schema.as_str())]),
            )
            .await?;
        sqlx::query("UPDATE outbox SET max_attempts=2 WHERE kind=$1 AND idempotency_key=$2")
            .bind(JOB_KIND)
            .bind(order.order_id.to_string())
            .execute(&worker)
            .await?;
        let worker_stripe = StripeProvider {
            pool: worker.clone(),
            ..stripe.clone()
        };
        let dispatch = Dispatch::for_checkout(
            worker.clone(),
            stripe.environment.clone(),
            Some(worker_stripe),
        );
        let first = Self::claim(&worker, 1).await?;
        assert!(matches!(
            dispatch.deliver(&first).await,
            Err(Error::Unavailable)
        ));
        assert!(
            outbox::finish(
                &worker,
                &first,
                Some("fixture: provider outcome unknown"),
                false
            )
            .await?
        );
        sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
            .bind(first.id)
            .execute(&worker)
            .await?;
        let job = Self::claim(&worker, 2).await?;
        assert_eq!(job.id, first.id);
        assert!(matches!(
            dispatch.deliver(&job).await,
            Err(Error::Unavailable)
        ));
        Ok(Self {
            h,
            stripe,
            remote,
            order,
            worker,
            dispatch,
            job,
        })
    }

    async fn claim(worker: &PgPool, attempt: i32) -> TestResult<outbox::Job> {
        let mut jobs = outbox::claim(worker, 5, 60).await?;
        assert_eq!(jobs.len(), 1);
        let job = jobs.remove(0);
        assert_eq!(job.attempts, attempt);
        Ok(job)
    }

    fn app(&self, refunds_enabled: bool) -> TestResult<Router> {
        let mut service = CoinPurchases::with_stripe(
            self.h.pool.clone(),
            settings(&self.stripe)?,
            self.stripe.clone(),
            Arc::new(TestCoinHost(self.h.pool.clone())),
        )
        .with_test_maturity();
        if refunds_enabled {
            service = service.with_test_refunds(&self.stripe.environment);
        }
        Ok(crate::coin_http::router(
            self.h.pool.clone(),
            Some(Arc::new(service)),
        ))
    }

    fn request(&self, route: Route) -> TestResult<Request<Body>> {
        route.request(
            &self.order,
            &format!("test-account-services:{}", self.h.payer),
        )
    }

    async fn assert_route(&self, route: Route, app: &Router, code: &str) -> TestResult {
        route
            .assert_order(
                app.clone().oneshot(self.request(route)?).await?,
                &self.order,
                code,
            )
            .await
    }

    async fn close(self) -> TestResult {
        self.worker.close().await;
        self.h.close().await
    }
}

async fn projection(route: Route) -> TestResult {
    let f = BookedRefund::new().await?;
    let app = f.app(true)?;
    f.assert_route(route, &app, QUEUED_CODE).await?;
    let unauthenticated = route.request(&f.order, &format!("test-game-ticket:{}", f.h.payer))?;
    assert_eq!(
        app.clone().oneshot(unauthenticated).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    let off = crate::coin_http::router(f.h.pool.clone(), None);
    assert_eq!(
        off.oneshot(f.request(route)?).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );

    // A rolled-back lease update leaves the running job visible as queued.
    let mut tx = f.worker.begin().await?;
    sqlx::query("UPDATE outbox SET leased_until=now() WHERE id=$1")
        .bind(f.job.id)
        .execute(&mut *tx)
        .await?;
    f.assert_route(route, &app, QUEUED_CODE).await?;
    tx.rollback().await?;
    f.assert_route(route, &app, QUEUED_CODE).await?;
    sqlx::query("UPDATE outbox SET leased_until=now() WHERE id=$1")
        .bind(f.job.id)
        .execute(&f.worker)
        .await?;
    f.assert_route(route, &app, EXHAUSTED_CODE).await?;
    assert!(outbox::claim(&f.worker, 5, 60).await?.is_empty());
    drop(app);

    // Recreate the HTTP service with refund writes disabled against the old row.
    let restarted = f.app(false)?;
    f.assert_route(route, &restarted, EXHAUSTED_CODE).await?;
    let stranger = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
         VALUES ($1,$2,now(),'unused','active','en')",
    )
    .bind(stranger)
    .bind(format!("{stranger}@example.invalid"))
    .execute(&f.h.pool)
    .await?;
    let stranger = route.request(&f.order, &format!("test-account-services:{stranger}"))?;
    let response = restarted.clone().oneshot(stranger).await?;
    match route {
        Route::Catalogue => {
            assert_eq!(response.status(), StatusCode::OK);
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
            assert_eq!(body["recent_orders"], json!([]));
        }
        Route::Status | Route::Reconcile => assert_eq!(response.status(), StatusCode::NOT_FOUND),
        Route::Replay => {
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let mut changed = f.order.clone();
            changed.package_id = Uuid::now_v7();
            let request =
                route.request(&changed, &format!("test-account-services:{}", f.h.payer))?;
            assert_eq!(
                restarted.clone().oneshot(request).await?.status(),
                StatusCode::CONFLICT
            );
            let refusals: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM audit_log WHERE actor=$1 AND request_id=$2
                 AND action='coin_purchase.request_replay_refused'",
            )
            .bind(f.h.payer)
            .bind(f.order.request_id)
            .fetch_one(&f.h.pool)
            .await?;
            assert_eq!(refusals, 1);
        }
    }
    let durable: (String, String, i64) = sqlx::query_as(
        "SELECT j.state,o.code,o.revision FROM coin_purchase_orders o CROSS JOIN outbox j
         WHERE o.id=$1 AND j.id=$2",
    )
    .bind(f.order.order_id)
    .bind(f.job.id)
    .fetch_one(&f.h.pool)
    .await?;
    assert_eq!(
        durable,
        ("dead".into(), QUEUED_CODE.into(), f.order.revision)
    );
    f.h.assert_state(&f.order, OrderState::Paid, 60).await?;

    f.remote.external_refunded.store(true, Ordering::SeqCst);
    f.dispatch.clean().await?;
    f.dispatch.clean().await?;
    f.h.assert_state(&f.order, OrderState::Refunded, 0).await?;
    let settled = restarted.oneshot(f.request(route)?).await?;
    if matches!(route, Route::Reconcile) {
        assert_eq!(settled.status(), StatusCode::CONFLICT);
    } else {
        let order = f.h.coins.order(f.h.payer, f.order.request_id).await?;
        route
            .assert_order(settled, &order, "COIN_ORDER_REFUNDED")
            .await?;
    }
    f.close().await
}

#[tokio::test]
async fn postgres_native_refund_catalogue() -> TestResult {
    projection(Route::Catalogue).await
}

#[tokio::test]
async fn postgres_native_refund_status() -> TestResult {
    projection(Route::Status).await
}

#[tokio::test]
async fn postgres_native_refund_reconcile() -> TestResult {
    projection(Route::Reconcile).await
}

#[tokio::test]
async fn postgres_native_refund_create_replay() -> TestResult {
    projection(Route::Replay).await
}

async fn wait_for_blocker(worker: &PgPool, blocker: i32, wait_event_type: &str) -> TestResult {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_stat_activity
                 WHERE wait_event_type=$2 AND $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .bind(wait_event_type)
            .fetch_one(worker)
            .await?;
            if waiting {
                return TestResult::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?
}

#[tokio::test]
async fn postgres_native_refund_reconcile_after_order_lock() -> TestResult {
    let f = BookedRefund::new().await?;
    let mut tx = f.worker.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("SELECT id FROM coin_purchase_orders WHERE id=$1 FOR UPDATE")
        .bind(f.order.order_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE outbox SET leased_until=now() WHERE id=$1")
        .bind(f.job.id)
        .execute(&mut *tx)
        .await?;
    let reconcile = tokio::spawn(f.app(true)?.oneshot(f.request(Route::Reconcile)?));
    wait_for_blocker(&f.worker, blocker, "Lock").await?;
    tx.commit().await?;
    Route::Reconcile
        .assert_order(reconcile.await??, &f.order, EXHAUSTED_CODE)
        .await?;
    f.h.assert_state(&f.order, OrderState::Paid, 60).await?;
    f.close().await
}

#[tokio::test]
async fn postgres_native_refund_create_replay_after_payer_lock() -> TestResult {
    let f = BookedRefund::new().await?;
    let original_request = f.order.request_id;
    // Hide the order from the first lookup and publish it while create waits
    // on the payer lock, as when another create wins and money settles first.
    sqlx::query("UPDATE coin_purchase_orders SET request_id=$2 WHERE id=$1")
        .bind(f.order.order_id)
        .bind(Uuid::now_v7())
        .execute(&f.worker)
        .await?;
    let mut tx = f.worker.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 90105))")
        .bind(f.h.payer)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE coin_purchase_orders SET request_id=$2 WHERE id=$1")
        .bind(f.order.order_id)
        .bind(original_request)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE outbox SET leased_until=now() WHERE id=$1")
        .bind(f.job.id)
        .execute(&mut *tx)
        .await?;

    let replay = tokio::spawn(f.app(true)?.oneshot(f.request(Route::Replay)?));
    wait_for_blocker(&f.worker, blocker, "Lock").await?;
    tx.commit().await?;
    Route::Replay
        .assert_order(replay.await??, &f.order, EXHAUSTED_CODE)
        .await?;
    f.h.assert_state(&f.order, OrderState::Paid, 60).await?;
    f.close().await
}
