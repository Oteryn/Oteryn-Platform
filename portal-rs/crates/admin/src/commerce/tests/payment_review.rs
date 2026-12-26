use super::*;
use axum::{Extension, Router, response::Response};
use oteryn_payments::refund_policy::Dispatch;

fn review_app(h: &Harness, path: &str, actor: Uuid, dispatch: Option<&Dispatch>) -> Router {
    let config = crate::web::PanelConfig {
        admin_panel: true,
        host: "staff.test".into(),
    };
    let session = Session(actor, h.pool.clone());
    let authority = Authority(h.pool.clone());
    let app = if path == "/admin/payment-review" {
        crate::web::guarded(
            panels::payments::routes(h.pool.clone()),
            h.pool.clone(),
            config,
            session,
            authority,
            rbac::Permission::ReconcilePayments,
        )
    } else {
        router(
            h.pool.clone(),
            config,
            session,
            authority,
            h.effects(),
            flags(),
        )
    };
    match dispatch {
        Some(dispatch) => app.layer(Extension(dispatch.clone())),
        None => app,
    }
}

async fn get(app: &Router, url: &str) -> Response {
    app.clone()
        .oneshot(
            HttpRequest::get(url)
                .header("host", "staff.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn html(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 100_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

struct Review {
    cookie: String,
    html: String,
}

impl Review {
    async fn open(app: &Router, url: &str, intent: Uuid) -> Self {
        let response = get(app, &format!("{url}&id={intent}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        Self {
            cookie,
            html: html(response).await,
        }
    }

    fn field(&self, key: &str) -> &str {
        self.html
            .split_once(&format!("name=\"{key}\" value=\""))
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
    }

    async fn post(&self, app: &Router, url: &str, token: &str, version: &str) -> StatusCode {
        let body = format!(
            "_csrf={token}&id={}&request_id={}&version={version}&reason=evidence_reviewed",
            self.field("id"),
            self.field("request_id")
        );
        app.clone()
            .oneshot(
                HttpRequest::post(url)
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &self.cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    async fn submit(&self, app: &Router, url: &str) -> StatusCode {
        self.post(app, url, self.field("_csrf"), self.field("version"))
            .await
    }
}

// Start with a captured and credited purchase, the state the payment review
// consumes after provider settlement.
async fn paid_purchase(h: &Harness, provider: &str, environment: &str) -> (Uuid, Uuid) {
    let intent = Uuid::now_v7();
    let order = Uuid::now_v7();
    let mut tx = h.pool.begin().await.unwrap();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES($1,$2,$3,$1::uuid::text,499,'PLN','succeeded')")
        .bind(intent).bind(h.target).bind(provider).execute(&mut *tx).await.unwrap();
    sqlx::query("WITH quote AS (
        INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
        VALUES(uuidv7(),$1,uuidv7(),100,499,'PLN',2,$4,now()) RETURNING id,package_id
    ), receipt AS (
        INSERT INTO invoices(id,intent_id,account_id,amount,currency)
        VALUES(uuidv7(),$3,$1,499,'PLN') RETURNING id
    ) INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,
              minor_units,currency,exponent,environment,payment_intent_id,state,code,receipt_id)
      SELECT $2,$1,uuidv7(),quote.id,package_id,100,499,'PLN',2,$4,$3,'paid','COIN_ORDER_PAID',receipt.id
      FROM quote CROSS JOIN receipt")
        .bind(h.target).bind(order).bind(intent).bind(environment).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(h.target)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'top_up',$2,100)",
    )
    .bind(intent)
    .bind(h.target)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
                 VALUES(uuidv7(),$1,$2,100,0)",
    )
    .bind(intent)
    .bind(h.target)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO wallet_purchase_lots(purchase_id,account_id,credit_operation_id,provider,capture_id,
                       method_code,sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
                 VALUES($1,$2,$3,$4,$3::uuid::text,'fixture',true,now(),now(),0,'fixture',100,100)")
        .bind(order).bind(h.target).bind(intent).bind(provider).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    (intent, order)
}

fn stripe_dispatch(h: &Harness) -> Dispatch {
    let key = std::env::temp_dir().join(format!("stripe-review-fixture-{}", Uuid::now_v7()));
    // These placeholders are parsed by configuration. Review never calls Stripe.
    std::fs::write(&key, "sk_test_payment_review_fixture").unwrap();
    let webhook = key.with_extension("webhook");
    std::fs::write(&webhook, "whsec_payment_review_fixture").unwrap();
    let dispatch = Dispatch::configured(h.pool.clone(), |name| {
        Some(match name {
            "OTERYN_PAYMENTS_ENABLED" | "OTERYN_REFUNDS_ENABLED" | "OTERYN_STRIPE_ENABLED" => "true",
            "OTERYN_ENV" => "testing",
            "OTERYN_STRIPE_MERCHANT_ACCOUNT" => "acct_review",
            "OTERYN_PUBLIC_ORIGIN" => "https://staff.test",
            "OTERYN_STRIPE_SECRET_KEY_FILE" => key.to_str().unwrap(),
            "OTERYN_STRIPE_WEBHOOK_SECRET_FILE" => webhook.to_str().unwrap(),
            "PORTAL_COIN_PACKAGES" => r#"[{"id":"0195aaa9-5e31-7000-a000-000000000001","title":"Fixture","coins":100,"price":{"minor_units":499,"currency":"PLN","exponent":2},"valid_for_seconds":60}]"#,
            _ => return None,
        }.to_owned())
    });
    std::fs::remove_file(key).unwrap();
    std::fs::remove_file(webhook).unwrap();
    dispatch.unwrap()
}

#[tokio::test]
async fn postgres_payment_review_rejects_stale_wallet_eligibility() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let dispatch = stripe_dispatch(&h);
    let (intent, reviewed) = paid_purchase(&h, "stripe", "stripe:testing").await;
    let (_, disputed) = paid_purchase(&h, "stripe", "stripe:testing").await;
    // A Stripe refund needs the verified capture of its own order.
    for (order, payment_intent, capture) in [
        (reviewed, "pi_reviewed", "ch_reviewed"),
        (disputed, "pi_disputed", "ch_disputed"),
    ] {
        sqlx::query("WITH checkout AS (
            INSERT INTO stripe_checkouts(order_id,payment_intent) VALUES($1,$2) RETURNING order_id
        ), request AS (
            INSERT INTO stripe_checkout_requests(order_id,environment,merchant,request_key,minor_units,currency,request_body)
            SELECT order_id,'stripe:testing','acct_review',uuidv7(),499,'PLN','{}' FROM checkout RETURNING order_id
        ) INSERT INTO stripe_capture_evidence(order_id,environment,merchant,capture_id,payment_intent,captured_at,
                                              method,market,authentication,minor_units,currency)
          SELECT order_id,'stripe:testing','acct_review',$3,$2,now(),'card','PL','fixture',499,'PLN'
          FROM request")
            .bind(order).bind(payment_intent).bind(capture).execute(&h.pool).await.unwrap();
    }
    let mut forms = Vec::new();
    for (path, lang, eligible, blocked) in [
        (
            "/admin/payment-review",
            "en",
            "Eligible for review by two staff members",
            "Unavailable for the current payment state",
        ),
        (
            "/admin/commerce/reconcile",
            "pl",
            "Zwrot wymaga weryfikacji przez dwie osoby",
            "Zwrot niedostępny w obecnym stanie płatności",
        ),
    ] {
        let url = format!("{path}?lang={lang}");
        let app = review_app(&h, path, h.actor, Some(&dispatch));
        let old = Review::open(&app, &url, intent).await;
        assert!(old.html.contains(eligible));
        let disabled = Review::open(&review_app(&h, path, h.actor, None), &url, intent).await;
        assert!(!disabled.html.contains("href=\"/admin/commerce\""));
        forms.push((app, url, old, blocked));
    }

    // Publish the authenticated inbox shape under the Wallet lock, as Stripe
    // ingest does. The disputed intent differs from the intent being reviewed.
    let mut tx = h.pool.begin().await.unwrap();
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(h.target)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO stripe_verified_events(environment,merchant,event_id,kind,body_sha256,effect)
        VALUES('stripe:testing','acct_review','evt_disputed','charge.dispute.closed',sha256('fixture'),
        '{\"payment_intent\":\"pi_disputed\",\"amount\":{\"currency\":\"PLN\",\"minor_units\":499},
          \"action\":{\"Dispute\":{\"capture\":\"ch_disputed\",\"status\":\"lost\"}}}')")
        .execute(&mut *tx).await.unwrap();
    {
        let (app, url, old, _) = &forms[0];
        let competing = old.submit(app, url);
        tokio::pin!(competing);
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        let wait_for_wallet = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                ).bind(holder).fetch_one(&h.pool).await.unwrap();
                if waiting {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        tokio::select! {
            status = &mut competing => panic!("review completed before Wallet released its lock: {status}"),
            waiting = wait_for_wallet => waiting.expect("review reached the Wallet lock"),
        }
        tx.commit().await.unwrap();
        assert_eq!(competing.await, StatusCode::CONFLICT);
    }

    for (app, url, old, blocked) in forms {
        assert_eq!(old.submit(&app, &url).await, StatusCode::CONFLICT);
        let path = url.split_once('?').unwrap().0;
        assert_eq!(
            old.submit(&review_app(&h, path, h.actor, None), &url).await,
            StatusCode::CONFLICT
        );
        let fresh = Review::open(&app, &url, intent).await;
        assert!(fresh.html.contains(blocked));
        let version = fresh.field("version");
        assert_ne!(version, old.field("version"));
        assert_eq!(
            fresh.post(&app, &url, "bad", version).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            fresh.post(&app, &url, fresh.field("_csrf"), "bad").await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        for _ in 0..2 {
            assert_eq!(fresh.submit(&app, &url).await, StatusCode::SEE_OTHER);
        }
        assert_eq!(
            fresh
                .submit(&review_app(&h, path, h.target, Some(&dispatch)), &url)
                .await,
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(h.count("commerce_operations").await, 2);
    let (audits, unchanged): (i64, bool) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM audit_log WHERE action='commerce.payment.reviewed' AND target=$1::uuid::text),
                p.state='succeeded' AND l.remaining=100
         FROM payment_intents p JOIN wallet_purchase_lots l ON l.credit_operation_id=p.id WHERE p.id=$1")
        .bind(intent).fetch_one(&h.pool).await.unwrap();
    assert_eq!((audits, unchanged), (2, true));
    h.close().await;
}

fn sandbox_dispatch(h: &Harness) -> Dispatch {
    Dispatch::configured(h.pool.clone(), |name| {
        Some(
            match name {
                "OTERYN_PAYMENTS_ENABLED"
                | "OTERYN_REFUNDS_ENABLED"
                | "PORTAL_COIN_PURCHASES_ENABLED" => "true",
                "OTERYN_ENV" => "testing",
                "OTERYN_PUBLIC_ORIGIN" => "https://staff.test",
                _ => return None,
            }
            .to_owned(),
        )
    })
    .unwrap()
}

async fn book_partial(h: &Harness, dispatch: &Dispatch, intent: Uuid) -> Uuid {
    let request = Uuid::now_v7();
    let mut tx = h.pool.begin().await.unwrap();
    dispatch
        .queue_in(&mut tx, intent, request, Some(40), h.actor, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    request
}

// Chargeback state left by qualified payment reversal. The original order
// code has been replaced, but the worker's refund evidence is still present.
async fn record_chargeback(h: &Harness, intent: Uuid, order: Uuid) {
    let mut tx = h.pool.begin().await.unwrap();
    sqlx::query("UPDATE payment_intents SET state='chargeback',updated_at=now() WHERE id=$1")
        .bind(intent)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE coin_purchase_orders SET state='chargeback',code='COIN_ORDER_CHARGEBACK',
                        review_required=true,revision=revision+1 WHERE id=$1",
    )
    .bind(order)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO coin_purchase_reversals(id,order_id,payer_account_id,kind,provider,
                    provider_event_id,coins,debited,outcome)
                 VALUES(uuidv7(),$1,$2,'chargeback','test',$1::uuid::text,60,60,'debited')",
    )
    .bind(order)
    .bind(h.target)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn postgres_payment_review_keeps_verified_partial_refund_after_chargeback() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let (intent, order) = paid_purchase(&h, "test", "testing").await;
    let request = book_partial(&h, &sandbox_dispatch(&h), intent).await;
    let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await.unwrap();
    let [job] = jobs.as_slice() else {
        panic!("expected one refund job")
    };
    for _ in 0..2 {
        // Worker configuration is independent of the staff review process.
        sandbox_dispatch(&h).deliver(job).await.unwrap();
    }
    oteryn_db::outbox::finish(&h.pool, job, None, false)
        .await
        .unwrap();
    record_chargeback(&h, intent, order).await;

    for (path, lang, chargeback, settled) in [
        (
            "/admin/payment-review",
            "en",
            "Chargeback",
            "Refund settlement verified",
        ),
        (
            "/admin/commerce/reconcile",
            "pl",
            "Obciążenie zwrotne",
            "Rozliczenie zwrotu zweryfikowane",
        ),
    ] {
        let url = format!("{path}?lang={lang}");
        let app = review_app(&h, path, h.actor, None);
        let list = html(get(&app, &url).await).await;
        assert!(list.contains(chargeback));
        assert!(list.contains(&format!("&amp;id={intent}")));
        let review = Review::open(&app, &url, intent).await;
        assert!(review.html.contains(chargeback));
        assert!(review.html.contains(settled));
        assert!(!review.html.contains("href=\"/admin/commerce\""));
    }
    let path = "/admin/payment-review";
    let url = format!("{path}?lang=en");
    let app = review_app(&h, path, h.actor, Some(&sandbox_dispatch(&h)));
    let queue = format!("{url}&queue=true");
    assert!(
        html(get(&app, &queue).await)
            .await
            .contains(&intent.to_string())
    );
    let review = Review::open(&app, &url, intent).await;
    assert!(review.html.contains("Refund settlement verified"));
    assert_eq!(review.submit(&app, &url).await, StatusCode::SEE_OTHER);
    assert!(
        !html(get(&app, &queue).await)
            .await
            .contains(&intent.to_string())
    );
    let paid: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='coin_purchase.refund_dispatched'",
    ).bind(request).fetch_one(&h.pool).await.unwrap();
    assert_eq!(paid, 1);
    // The durable result for a ledger-derived status keeps the old shape,
    // so the queue can consume both existing and new reviews.
    let mut result: Value =
        sqlx::query_scalar("SELECT result FROM commerce_operations WHERE target_id=$1")
            .bind(intent)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    // The acknowledged intent revision is recorded beside the review version.
    let revision = result
        .as_object_mut()
        .unwrap()
        .remove("intent_updated_at")
        .unwrap();
    assert!(revision.is_string());
    assert_eq!(
        result,
        serde_json::json!({
            "resolution_code": "reviewed_no_payment_state_change",
            "state": "chargeback",
            "intent": intent,
            "review_version": review.field("version")
        })
    );
    h.close().await;
}

#[tokio::test]
async fn postgres_payment_review_keeps_verified_refund_refusal_after_chargeback() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let (intent, order) = paid_purchase(&h, "test", "testing").await;
    let request = book_partial(&h, &sandbox_dispatch(&h), intent).await;
    let mut tx = h.pool.begin().await.unwrap();
    // Restore the allocation and record a terminal refusal as the worker does
    // when Stripe declines a booked payout.
    wallet::finish_purchase_refund_in(&mut tx, h.target, request, 40, true)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO audit_log(action,target,before,after,request_id)
                 VALUES('coin_purchase.refund_refused',$1::uuid::text,'null','{}',$2)",
    )
    .bind(order)
    .bind(request)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    record_chargeback(&h, intent, order).await;
    let path = "/admin/commerce/reconcile";
    let app = review_app(&h, path, h.actor, None);
    let review = Review::open(&app, &format!("{path}?lang=en"), intent).await;
    assert!(review.html.contains("Chargeback"));
    assert!(review.html.contains("Refund refused by provider"));
    assert!(!review.html.contains("Refund settlement verified"));
    h.close().await;
}

#[tokio::test]
async fn postgres_exception_queue_filters_and_links_sandbox_events() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let h = Harness::new().await.expect("PostgreSQL required");
    let path = "/admin/commerce/reconcile";
    let app = review_app(&h, path, h.actor, None);
    let url = format!("{path}?lang=en&queue=true");
    sqlx::query("INSERT INTO payment_provider_webhook_events(event_id,body_sha256,event_type,order_reference,outcome)
        SELECT 'evt-'||n,sha256('body'::bytea),'refund','private-order',
        CASE WHEN n=27 THEN 'applied' ELSE 'unknown_order' END FROM generate_series(1,27)n")
        .execute(&h.pool).await.unwrap();
    let result = html(get(&app, &format!("{url}&provider=test&state=unknown_order")).await).await;
    assert_eq!(result.matches("name=\"event\"").count(), 25);
    assert!(
        result.contains("/admin/commerce#payment-qualification")
            && result.contains("name=\"before_event\"")
    );
    assert!(!result.contains("private-order") && !result.contains("evt-27"));
    for filter in [
        "provider=stripe",
        "state=refunded",
        "since=9999-01-01",
        &format!("account={}", h.target),
    ] {
        assert!(
            !html(get(&app, &format!("{url}&{filter}")).await)
                .await
                .contains("evt-")
        );
    }
    assert_eq!(
        get(&app, &format!("{url}&since=bad")).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        get(
            &review_app(&h, "/admin/payment-review", h.target, None),
            "/admin/payment-review?queue=true"
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    h.close().await;
}
