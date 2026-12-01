use super::*;
type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn package_configuration_fails_closed() {
    assert!(!valid_packages(&[]));
    for raw in [None, Some("[]"), Some("invalid")] {
        assert!(packages_for_creation(raw).is_empty());
    }
    let p = Package {
        key: "fixture".into(),
        coins: 100,
        minor_units: 250,
        currency: "PLN".into(),
    };
    assert!(valid_packages(std::slice::from_ref(&p)));
    assert!(!valid_packages(&[p.clone(), p.clone()]));
    assert!(!valid_packages(&[Package {
        coins: 0,
        ..p.clone()
    }]));
    assert!(!valid_packages(&[Package {
        currency: "pln".into(),
        ..p
    }]));
}
#[tokio::test]
async fn postgres_payment_intent_replay_conflict_and_interrupted_claim() -> TestResult {
    let Some((pool, admin, schema)) = database().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'fixture@example.invalid',now(),'unused-test-hash','active','en')").bind(account).execute(&pool).await?;
    let topups = PaymentTopUps {
        signer: TestProvider::new(&[5; 32])?,
        pool: pool.clone(),
        payments: Payments::new(
            pool.clone(),
            TestProvider::new(&[5; 32])?,
            Accounts(pool.clone()),
            PaymentFlags { enabled: true },
        ),
        packages: vec![
            Package {
                key: "fixture".into(),
                coins: 100,
                minor_units: 250,
                currency: "PLN".into(),
            },
            Package {
                key: "other".into(),
                coins: 200,
                minor_units: 500,
                currency: "PLN".into(),
            },
        ],
    };
    let topups = Arc::new(topups);
    let app = oteryn_store::web::router(
        pool.clone(),
        oteryn_store::web::Flags {
            shop: true,
            top_ups: true,
            transfers: true,
            ..Default::default()
        },
        oteryn_store::web::configured_backend(pool.clone(), Some(topups.clone())),
        vec!["https://portal.example".into()],
    );
    let (cookie, csrf) = browser_session(&pool, account).await?;
    let other = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'other@example.invalid',now(),'unused-test-hash','active','en')").bind(other).execute(&pool).await?;
    let (other_cookie, other_csrf) = browser_session(&pool, other).await?;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    for action in ["pay", "reject", "cancel"] {
        // Each decision is an independent scenario with its own limiter window.
        sqlx::query("DELETE FROM store_wire_limits WHERE scope='purchase'")
            .execute(&pool)
            .await?;
        let operation = Uuid::now_v7();
        let form = format!("_csrf={csrf}&operation={operation}&package=fixture");
        let response = app
            .clone()
            .oneshot(browser_post("/en/shop/coins", &cookie, form)?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let location = response.headers()["location"].to_str()?.to_owned();
        let id = Uuid::parse_str(location.rsplit('/').next().ok_or("missing intent")?)?;
        if action == "pay" {
            let transfer = app
                .clone()
                .oneshot(browser_post(
                    "/en/shop/transfer",
                    &cookie,
                    format!("_csrf={csrf}&operation={id}&recipient={other}&amount=1"),
                )?)
                .await?;
            assert_eq!(transfer.status(), StatusCode::UNPROCESSABLE_ENTITY);
        }
        let page = app
            .clone()
            .oneshot(
                Request::get(&location)
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        assert_eq!(page.headers()["cache-control"], "no-store");
        let html = String::from_utf8(
            axum::body::to_bytes(page.into_body(), 65536)
                .await?
                .to_vec(),
        )?;
        assert!(html.contains("TEST MODE – no real money is charged"));
        assert!(html.contains("Pay (test)"));
        assert!(html.contains("PLN 2.50"));
        let foreign = app
            .clone()
            .oneshot(
                Request::get(&location)
                    .header("cookie", &other_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(foreign.status(), StatusCode::NOT_FOUND);
        let foreign = app
            .clone()
            .oneshot(browser_post(
                &location,
                &other_cookie,
                format!("_csrf={other_csrf}&action=pay"),
            )?)
            .await?;
        assert_eq!(foreign.status(), StatusCode::NOT_FOUND);
        let foreign_post = app
            .clone()
            .oneshot(browser_post(
                &location,
                &other_cookie,
                "_csrf=invalid&action=pay".into(),
            )?)
            .await?;
        assert_eq!(foreign_post.status(), StatusCode::FORBIDDEN);
        let invalid = app
            .clone()
            .oneshot(browser_post(
                &location,
                &cookie,
                format!("_csrf={csrf}&action=unknown"),
            )?)
            .await?;
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        for _ in 0..2 {
            let result = app
                .clone()
                .oneshot(browser_post(
                    &location,
                    &cookie,
                    format!("_csrf={csrf}&action={action}"),
                )?)
                .await?;
            assert_eq!(result.status(), StatusCode::SEE_OTHER);
        }
        let status = topups
            .checkout(account, id, None)
            .await
            .map_err(|e| format!("{e:?}"))?
            .ok_or("missing checkout")?;
        assert!(!status.pending);
        assert_eq!(
            status.status,
            if action == "pay" {
                "checkout-succeeded"
            } else {
                "checkout-failed"
            }
        );
        let jobs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM outbox WHERE kind='wallet.top_up' AND idempotency_key=$1",
        )
        .bind(id.to_string())
        .fetch_one(&pool)
        .await?;
        assert_eq!(jobs, i64::from(action == "pay"));
        let events: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM payment_events WHERE intent_id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(events, 1);
        if action == "pay" {
            use crate::worker::Handler;
            let (job_id, payload): (Uuid, String) = sqlx::query_as("SELECT id,payload::text FROM outbox WHERE kind='wallet.top_up' AND idempotency_key=$1").bind(id.to_string()).fetch_one(&pool).await?;
            let job = oteryn_db::outbox::Job {
                id: job_id,
                kind: "wallet.top_up".into(),
                payload,
                attempts: 1,
            };
            let delivery = crate::wallet_topup::Delivery {
                pool: pool.clone(),
                payments_enabled: true,
                wallet_enabled: true,
            };
            delivery.run(&job).await?;
            delivery.run(&job).await?;
            let balance: i64 = sqlx::query_scalar(
                "SELECT SUM(available_delta)::bigint FROM wallet_entries WHERE account_id=$1",
            )
            .bind(account)
            .fetch_one(&pool)
            .await?;
            assert_eq!(balance, 100);
            assert_eq!(
                topups
                    .checkout(account, id, None)
                    .await
                    .map_err(|e| format!("{e:?}"))?
                    .ok_or("missing checkout")?
                    .status,
                "checkout-credited"
            );
            sqlx::query("UPDATE payment_intents SET state='chargeback' WHERE id=$1")
                .bind(id)
                .execute(&pool)
                .await?;
            let reversed = topups
                .checkout(account, id, None)
                .await
                .map_err(|e| format!("{e:?}"))?
                .ok_or("missing charged-back checkout")?;
            assert!(!reversed.pending);
            assert_eq!(reversed.status, "checkout-refunded");
        }
    }
    // Keep the three checkout intents and their append-only payment records.
    let operation = Uuid::now_v7();
    let first = topups.create(account, operation, "fixture".into()).await;
    assert!(first.is_ok());
    assert_eq!(
        first,
        topups.create(account, operation, "fixture".into()).await
    );
    assert_eq!(
        topups.create(account, operation, "other".into()).await,
        Err(Error::Conflict)
    );
    assert_eq!(
        topups.create(account, Uuid::nil(), "fixture".into()).await,
        Err(Error::Invalid)
    );
    assert_eq!(
        topups
            .create(account, Uuid::now_v7(), "unknown".into())
            .await,
        Err(Error::Invalid)
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM payment_intents")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 4);
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wallet_entries")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);
    let interrupted = Uuid::now_v7();
    sqlx::query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency) VALUES($1,$2,'fixture',100,250,'PLN')").bind(interrupted).bind(account).execute(&pool).await?;
    // A legacy writer could have committed this intent before losing the link.
    let orphan = topups
        .payments
        .create_intent(
            account,
            Amount {
                minor_units: 250,
                currency: "PLN".into(),
            },
        )
        .await?;
    assert_eq!(
        topups.create(account, interrupted, "fixture".into()).await,
        Err(Error::Unavailable)
    );
    let keys: (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT payment_intent_id,intended_payment_intent_id FROM store_web_topups WHERE operation_id=$1",
    )
    .bind(interrupted)
    .fetch_one(&pool)
    .await?;
    assert_eq!(keys, (None, None));
    assert_eq!(topups.payments.intent(orphan.id).await?.state, orphan.state);
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(account)
        .execute(&pool)
        .await?;
    assert_eq!(
        topups
            .create(account, Uuid::now_v7(), "fixture".into())
            .await,
        Err(Error::Unavailable)
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM payment_intents")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 5);
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    Ok(())
}

async fn browser_session(pool: &PgPool, account: Uuid) -> Result<(String, String), sqlx::Error> {
    use sha2::{Digest, Sha256};
    let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    let csrf = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    sqlx::query("INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES($1,$2,$3,'test',now()+interval '30 minutes',now()+interval '1 day')")
        .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(&csrf).bind(account).execute(pool).await?;
    Ok((
        format!("{}={token}", oteryn_web::session::COOKIE_NAME),
        csrf,
    ))
}
fn browser_post(
    uri: &str,
    cookie: &str,
    body: String,
) -> Result<axum::http::Request<axum::body::Body>, axum::http::Error> {
    axum::http::Request::post(uri)
        .header("cookie", cookie)
        .header("origin", "https://portal.example")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(axum::body::Body::from(body))
}

#[tokio::test]
async fn checkout_and_webhook_routes_absent_outside_testing_gate() -> TestResult {
    use tower::ServiceExt;
    let pool = oteryn_db::lazy_pool("postgres://unused:unused@127.0.0.1:1/unused")?;
    for (testing, enabled) in [(false, false), (false, true), (true, false)] {
        let app = router_for(pool.clone(), |name| match name {
            "OTERYN_ENV" => Some(if testing { "testing" } else { "production" }.into()),
            "OTERYN_SHOP_TEST_PAYMENTS_ENABLED" => Some(enabled.to_string()),
            "OTERYN_SHOP_TEST_PAYMENT_KEY" => Some("checkout-route-gate-test-fixture".into()),
            _ => None,
        });
        for method in [axum::http::Method::GET, axum::http::Method::POST] {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri(format!("/en/shop/test-checkout/{}", Uuid::now_v7()))
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
        }
        let response = app
            .oneshot(
                axum::http::Request::post("/__test/payments/webhook")
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
    }
    Ok(())
}

/// The test-payment webhook answers 503 when storage fails after a valid
/// signed event, so the sender redelivers, and 400 for signature or input
/// refusals, which no redelivery can fix.
#[tokio::test]
async fn test_webhook_answers_unavailable_for_storage_failure_and_bad_request_for_refusals()
-> TestResult {
    use base64::Engine;
    // Nothing listens on port 1: every acquire fails with a storage error.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(500))
        .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")?;
    let provider = TestProvider::new(&[5; 32])?;
    let payments = Arc::new(Payments::new(
        pool.clone(),
        provider.clone(),
        Accounts(pool),
        PaymentFlags { enabled: true },
    ));
    let event = oteryn_payments::PaymentEvent {
        event_id: "storage-down".into(),
        intent_id: Uuid::now_v7(),
        provider_reference: "test:storage-down".into(),
        amount: Amount {
            minor_units: 250,
            currency: "PLN".into(),
        },
        state: oteryn_payments::IntentState::Succeeded,
    };
    let body = serde_json::to_vec(&event)?;
    let header = |signature: Vec<u8>| {
        axum::http::HeaderValue::from_str(
            &base64::engine::general_purpose::STANDARD.encode(signature),
        )
    };
    let call = |signature: Option<axum::http::HeaderValue>, body: Vec<u8>| {
        let payments = payments.clone();
        async move {
            let mut headers = axum::http::HeaderMap::new();
            if let Some(signature) = signature {
                headers.insert("x-test-payment-signature", signature);
            }
            test_webhook(axum::extract::State(payments), headers, body.into()).await
        }
    };
    assert_eq!(
        call(Some(header(provider.sign(&body)?)?), body.clone()).await,
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    let forged = TestProvider::new(&[6; 32])?.sign(&body)?;
    assert_eq!(
        call(Some(header(forged)?), body.clone()).await,
        axum::http::StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(None, body.clone()).await,
        axum::http::StatusCode::BAD_REQUEST
    );
    let malformed = b"{}".to_vec();
    assert_eq!(
        call(Some(header(provider.sign(&malformed)?)?), malformed).await,
        axum::http::StatusCode::BAD_REQUEST
    );
    Ok(())
}

const SANDBOX_KEY: &str = "signed-sandbox-webhook-test-fixture";
const SANDBOX_WORKER_SCHEMA: &str = "OTERYN_TEST_SIGNED_SANDBOX_WORKER_SCHEMA";

fn sandbox_app(pool: &PgPool, wallet: bool) -> axum::Router {
    router_for(pool.clone(), |name| match name {
        "OTERYN_ENV" => Some("testing".into()),
        "OTERYN_SHOP_ENABLED"
        | "OTERYN_SHOP_TOP_UPS_ENABLED"
        | "OTERYN_SHOP_TEST_PAYMENTS_ENABLED"
        | "OTERYN_PAYMENTS_ENABLED" => Some("true".into()),
        "OTERYN_WALLET_ENABLED" => Some(if wallet { "true" } else { "false" }.into()),
        "OTERYN_SHOP_TEST_PAYMENT_KEY" => Some(SANDBOX_KEY.into()),
        "OTERYN_SHOP_TOP_UP_PACKAGES" => {
            Some(r#"[{"key":"fixture","coins":100,"minor_units":250,"currency":"PLN"}]"#.into())
        }
        "OTERYN_PUBLIC_ORIGIN" => Some("https://portal.example".into()),
        _ => None,
    })
    .merge(oteryn_payments::account::router(
        pool.clone(),
        oteryn_payments::account::Flags {
            panel_premium_payments: true,
        },
    ))
}

fn run_sandbox_worker(schema: &str, wallet: bool, expected_batch: usize) -> TestResult {
    let status = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "shop_web::tests::postgres_signed_sandbox_success_defers_until_wallet_delivery_returns",
            "--nocapture",
        ])
        .env_clear()
        .env(SANDBOX_WORKER_SCHEMA, schema)
        .env(
            "PORTAL_TEST_DATABASE_URL",
            std::env::var("PORTAL_TEST_DATABASE_URL")?,
        )
        .env("OTERYN_ENV", "testing")
        .env("OTERYN_PAYMENTS_ENABLED", "true")
        .env(
            "OTERYN_WALLET_ENABLED",
            if wallet { "true" } else { "false" },
        )
        .env(
            "OTERYN_TEST_SIGNED_SANDBOX_EXPECTED_BATCH",
            expected_batch.to_string(),
        )
        .status()?;
    assert!(status.success());
    Ok(())
}

#[tokio::test]
async fn postgres_signed_sandbox_success_defers_until_wallet_delivery_returns() -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use base64::{Engine, engine::general_purpose::STANDARD};
    use oteryn_payments::{IntentState, PaymentEvent};
    use tower::ServiceExt;

    if let Ok(schema) = std::env::var(SANDBOX_WORKER_SCHEMA) {
        let options = std::env::var("PORTAL_TEST_DATABASE_URL")?
            .parse::<sqlx::postgres::PgConnectOptions>()?
            .options([("search_path", schema)]);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_with(options)
            .await?;
        let worker = crate::worker::configured(pool.clone()).await?;
        let expected: usize =
            std::env::var("OTERYN_TEST_SIGNED_SANDBOX_EXPECTED_BATCH")?.parse()?;
        assert_eq!(worker.batch(&pool).await?, expected);
        return Ok(());
    }

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, admin, schema) = database().await?.ok_or("test database required")?;
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'webhook-gate@example.invalid',now(),'unused-test-hash','active','en')")
        .bind(account).execute(&pool).await?;
    let (cookie, csrf) = browser_session(&pool, account).await?;
    let provider = TestProvider::new(SANDBOX_KEY.as_bytes())?;
    let app = |wallet| sandbox_app(&pool, wallet);
    let get = |uri: &str| {
        Request::get(uri)
            .header("cookie", &cookie)
            .body(Body::empty())
    };
    let checkout_form = || format!("_csrf={csrf}&operation={}&package=fixture", Uuid::now_v7());
    let start = app(true)
        .oneshot(browser_post("/en/shop/coins", &cookie, checkout_form())?)
        .await?;
    assert_eq!(start.status(), StatusCode::SEE_OTHER);
    let id = Uuid::parse_str(
        start.headers()["location"]
            .to_str()?
            .rsplit('/')
            .next()
            .ok_or("missing intent")?,
    )?;
    assert_eq!(
        start.headers()["location"],
        format!("/en/shop/test-checkout/{id}")
    );
    // Exercise a pending checkout still linked via the original column.
    sqlx::query(
        "UPDATE store_web_topups SET intended_payment_intent_id=NULL WHERE payment_intent_id=$1",
    )
    .bind(id)
    .execute(&pool)
    .await?;
    let reference =
        sqlx::query_scalar("SELECT provider_reference FROM payment_intents WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    let event = PaymentEvent {
        event_id: "wallet-gate-success".into(),
        intent_id: id,
        provider_reference: reference,
        amount: Amount {
            minor_units: 250,
            currency: "PLN".into(),
        },
        state: IntentState::Succeeded,
    };
    let body = serde_json::to_vec(&event)?;
    let signature = provider.sign(&body)?;
    let webhook = |body: &[u8], signature: &[u8]| {
        Request::post("/__test/payments/webhook")
            .header("x-test-payment-signature", STANDARD.encode(signature))
            .body(Body::from(body.to_vec()))
    };
    let snapshot = || async {
        sqlx::query_as::<_, (String, i64, i64, i64, i64)>(
            "SELECT state,
             (SELECT count(*) FROM payment_events WHERE intent_id=$1),
             (SELECT count(*) FROM invoices WHERE intent_id=$1),
             (SELECT count(*) FROM outbox WHERE kind='wallet.top_up' AND idempotency_key=$1::uuid::text),
             (SELECT count(*) FROM wallet_entries WHERE operation_id=$1)
             FROM payment_intents WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
    };
    let off = app(false);
    let mut mismatch = event.clone();
    mismatch.amount.minor_units += 1;
    let mismatch = serde_json::to_vec(&mismatch)?;
    for request in [
        webhook(&body, &[0; 32])?,
        webhook(&mismatch, &provider.sign(&mismatch)?)?,
    ] {
        assert_eq!(
            off.clone().oneshot(request).await?.status(),
            StatusCode::BAD_REQUEST
        );
    }
    for _ in 0..2 {
        let response = off.clone().oneshot(webhook(&body, &signature)?).await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(snapshot().await?, ("pending".into(), 0, 0, 0, 0));
    }
    for (lang, pending_payment) in [("en", "Pending"), ("pl", "Oczekująca")] {
        let checkout = format!("/{lang}/shop/test-checkout/{id}");
        let coins = format!("/{lang}/shop/coins");
        for request in [
            get(&checkout)?,
            browser_post(&checkout, &cookie, format!("_csrf={csrf}&action=pay"))?,
        ] {
            assert_eq!(
                off.clone().oneshot(request).await?.status(),
                StatusCode::NOT_FOUND
            );
        }
        assert_eq!(
            off.clone()
                .oneshot(browser_post(&coins, &cookie, checkout_form())?)
                .await?
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let status = off
            .clone()
            .oneshot(get(&format!("{coins}?checkout={id}"))?)
            .await?;
        assert_eq!(status.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(status.into_body(), 65536).await?.to_vec())?;
        let pending = if lang == "en" {
            "Choose a test payment result."
        } else {
            "Wybierz wynik płatności testowej."
        };
        assert!(html.contains(pending));
        assert!(!html.contains(&format!("action=\"{coins}\"")));
        assert!(!html.contains(&checkout));

        let payments = off
            .clone()
            .oneshot(get(&format!("/{lang}/panel/payments"))?)
            .await?;
        assert_eq!(payments.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(payments.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(pending_payment));
        assert!(html.contains(&id.to_string()));
        assert!(!html.contains("/panel/payments/receipts/"));
    }
    drop(off);
    let intents: i64 =
        sqlx::query_scalar("SELECT count(*) FROM payment_intents WHERE account_id=$1")
            .bind(account)
            .fetch_one(&pool)
            .await?;
    assert_eq!(intents, 1);

    let on = app(true);
    for lang in ["en", "pl"] {
        let checkout = on
            .clone()
            .oneshot(get(&format!("/{lang}/shop/test-checkout/{id}"))?)
            .await?;
        assert_eq!(checkout.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(checkout.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains("value=\"pay\""));
    }
    for _ in 0..2 {
        let response = on.clone().oneshot(webhook(&body, &signature)?).await?;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(snapshot().await?, ("succeeded".into(), 1, 1, 1, 0));
    }
    let receipt: Uuid = sqlx::query_scalar("SELECT id FROM invoices WHERE intent_id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    for retry in [false, true] {
        // Run delivery in a separate process, including outbox acknowledgement.
        if retry {
            sqlx::query("UPDATE outbox SET state='pending',run_after=now(),leased_until=NULL WHERE kind='wallet.top_up' AND idempotency_key=$1")
                .bind(id.to_string()).execute(&pool).await?;
        }
        run_sandbox_worker(&schema, true, 1)?;
        let job_state: String = sqlx::query_scalar(
            "SELECT state FROM outbox WHERE kind='wallet.top_up' AND idempotency_key=$1",
        )
        .bind(id.to_string())
        .fetch_one(&pool)
        .await?;
        assert_eq!(job_state, "done");
        assert_eq!(snapshot().await?, ("succeeded".into(), 1, 1, 1, 1));
    }
    let credited: i64 = sqlx::query_scalar(
        "SELECT available_delta FROM wallet_entries WHERE account_id=$1 AND operation_id=$2",
    )
    .bind(account)
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(credited, 100);
    for (lang, credited) in [
        ("en", "Payment accepted; coins have been credited."),
        ("pl", "Płatność przyjęta, coiny zostały zaksięgowane."),
    ] {
        for (path, expected) in [
            (
                format!("/{lang}/shop/coins?checkout={id}"),
                credited.to_owned(),
            ),
            (
                format!("/{lang}/shop/history"),
                format!("data-wallet-operation=\"{id}\""),
            ),
            (
                format!("/{lang}/panel/payments"),
                format!("/{lang}/panel/payments/receipts/{receipt}"),
            ),
            (
                format!("/{lang}/panel/payments/receipts/{receipt}"),
                id.to_string(),
            ),
        ] {
            let response = on.clone().oneshot(get(&path)?).await?;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            assert!(html.contains(&expected), "{path} should contain {expected}");
        }
    }
    let replay = app(false).oneshot(webhook(&body, &signature)?).await?;
    assert_eq!(replay.status(), StatusCode::NO_CONTENT);
    assert_eq!(snapshot().await?, ("succeeded".into(), 1, 1, 1, 1));

    drop(on);
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    admin.close().await;
    Ok(())
}

fn sandbox_webhook_request(
    body: &[u8],
    signature: &[u8],
) -> Result<axum::http::Request<axum::body::Body>, axum::http::Error> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    axum::http::Request::post("/__test/payments/webhook")
        .header("x-test-payment-signature", STANDARD.encode(signature))
        .body(axum::body::Body::from(body.to_vec()))
}

#[tokio::test]
async fn postgres_signed_success_links_interrupted_checkout_before_worker_delivery() -> TestResult {
    use axum::http::StatusCode;
    use oteryn_payments::{IntentState, PaymentEvent};
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, admin, schema) = database().await?.ok_or("test database required")?;
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'binding@example.invalid',now(),'unused','active','pl')")
        .bind(account).execute(&pool).await?;
    let (cookie, csrf) = browser_session(&pool, account).await?;
    let operation = Uuid::now_v7();
    let form = format!("_csrf={csrf}&operation={operation}&package=fixture");
    sqlx::raw_sql(
        "CREATE FUNCTION interrupt_final_link() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'test link failure'; END $$;
         CREATE TRIGGER interrupt_final_link BEFORE UPDATE ON store_web_topups
         FOR EACH ROW EXECUTE FUNCTION interrupt_final_link()",
    )
    .execute(&pool)
    .await?;
    let app = sandbox_app(&pool, true);
    let start = app
        .clone()
        .oneshot(browser_post("/pl/shop/coins", &cookie, form.clone())?)
        .await?;
    assert_eq!(start.status(), StatusCode::SERVICE_UNAVAILABLE);
    let (id, reference): (Uuid, String) = sqlx::query_as(
        "SELECT p.id,p.provider_reference FROM payment_intents p JOIN store_web_topups t
         ON p.id=t.intended_payment_intent_id WHERE t.operation_id=$1 AND t.payment_intent_id IS NULL",
    )
    .bind(operation)
    .fetch_one(&pool)
    .await?;
    let provider = TestProvider::new(SANDBOX_KEY.as_bytes())?;
    let body = serde_json::to_vec(&PaymentEvent {
        event_id: "interrupted-checkout-paid".into(),
        intent_id: id,
        provider_reference: reference,
        amount: recovery_amount(),
        state: IntentState::Succeeded,
    })?;
    let signature = provider.sign(&body)?;
    let snapshot = || async {
        sqlx::query_as::<_, (String, Option<Uuid>, i64, i64, i64)>(
            "SELECT p.state,t.payment_intent_id,
             (SELECT count(*) FROM payment_events WHERE intent_id=p.id),
             (SELECT count(*) FROM invoices WHERE intent_id=p.id),
             (SELECT count(*) FROM outbox WHERE kind='wallet.top_up' AND idempotency_key=p.id::text)
             FROM payment_intents p JOIN store_web_topups t ON p.id=t.intended_payment_intent_id
             WHERE p.id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
    };
    let rejected = app
        .clone()
        .oneshot(sandbox_webhook_request(&body, &[0; 32])?)
        .await?;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let unavailable = app
        .clone()
        .oneshot(sandbox_webhook_request(&body, &signature)?)
        .await?;
    assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(snapshot().await?, ("pending".into(), None, 0, 0, 0));
    sqlx::raw_sql("DROP TRIGGER interrupt_final_link ON store_web_topups; DROP FUNCTION interrupt_final_link()")
        .execute(&pool).await?;

    // Concurrent provider deliveries resume the same checkout without a browser retry.
    let (left, right) = tokio::join!(
        app.clone()
            .oneshot(sandbox_webhook_request(&body, &signature)?),
        app.clone()
            .oneshot(sandbox_webhook_request(&body, &signature)?),
    );
    assert_eq!(left?.status(), StatusCode::NO_CONTENT);
    assert_eq!(right?.status(), StatusCode::NO_CONTENT);
    assert_eq!(snapshot().await?, ("succeeded".into(), Some(id), 1, 1, 1));
    run_sandbox_worker(&schema, true, 1)?;
    let delivered: (String, i64) = sqlx::query_as(
        "SELECT state,(SELECT COALESCE(sum(available_delta),0)::bigint FROM wallet_entries WHERE operation_id=$1)
         FROM outbox WHERE kind='wallet.top_up' AND idempotency_key=$1::uuid::text",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(delivered, ("done".into(), 100));
    let resumed = app
        .oneshot(browser_post("/pl/shop/coins", &cookie, form)?)
        .await?;
    assert_eq!(resumed.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        resumed.headers()["location"],
        format!("/pl/shop/test-checkout/{id}")
    );
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn postgres_worker_recovers_dead_link_failure_once_after_wallet_returns() -> TestResult {
    use axum::http::StatusCode;
    use oteryn_payments::{IntentState, PaymentEvent};
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    for (old_state, old_error, lease_seconds) in [
        ("dead", "top-up checkout missing", 0),
        ("dead", "lease expired on final attempt", 0),
        ("running", "top-up checkout missing", -1),
        ("running", "top-up checkout missing", 60),
    ] {
        let (pool, admin, schema) = database().await?.ok_or("test database required")?;
        let account = Uuid::now_v7();
        sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'dead-link@example.invalid',now(),'unused','active','en')")
        .bind(account).execute(&pool).await?;
        let (cookie, csrf) = browser_session(&pool, account).await?;
        let operation = Uuid::now_v7();
        let form = format!("_csrf={csrf}&operation={operation}&package=fixture");
        let app = sandbox_app(&pool, true);
        let start = app
            .clone()
            .oneshot(browser_post("/en/shop/coins", &cookie, form)?)
            .await?;
        assert_eq!(start.status(), StatusCode::SEE_OTHER);
        let (id, reference): (Uuid, String) = sqlx::query_as(
            "SELECT p.id,p.provider_reference FROM payment_intents p JOIN store_web_topups t
         ON p.id=t.intended_payment_intent_id WHERE t.operation_id=$1",
        )
        .bind(operation)
        .fetch_one(&pool)
        .await?;
        let provider = TestProvider::new(SANDBOX_KEY.as_bytes())?;
        let body = serde_json::to_vec(&PaymentEvent {
            event_id: "legacy-link-paid".into(),
            intent_id: id,
            provider_reference: reference,
            amount: recovery_amount(),
            state: IntentState::Succeeded,
        })?;
        let paid = app
            .oneshot(sandbox_webhook_request(&body, &provider.sign(&body)?)?)
            .await?;
        assert_eq!(paid.status(), StatusCode::NO_CONTENT);

        // Restore the state produced by the old worker after exhausting link retries.
        sqlx::query("UPDATE store_web_topups SET payment_intent_id=NULL WHERE operation_id=$1")
            .bind(operation)
            .execute(&pool)
            .await?;
        let job: Uuid = sqlx::query_scalar(
            "UPDATE outbox SET state=$2, attempts=10, last_error=$3,
             leased_until=CASE WHEN $2='running' THEN now()+make_interval(secs=>$4) END
         WHERE kind='wallet.top_up' AND idempotency_key=$1 RETURNING id",
        )
        .bind(id.to_string())
        .bind(old_state)
        .bind(old_error)
        .bind(f64::from(lease_seconds))
        .fetch_one(&pool)
        .await?;
        let unrelated: Uuid = sqlx::query_scalar(
        "INSERT INTO outbox(kind,payload,idempotency_key,state,attempts,max_attempts,last_error)
         VALUES('wallet.top_up','{}',$1,'dead',10,10,'top-up checkout missing') RETURNING id",
    )
    .bind(Uuid::now_v7().to_string())
    .fetch_one(&pool)
    .await?;
        let state = async |job| {
            sqlx::query_as::<_, (String, i32, i32)>(
                "SELECT state,attempts,max_attempts FROM outbox WHERE id=$1",
            )
            .bind(job)
            .fetch_one(&pool)
            .await
        };
        run_sandbox_worker(&schema, false, 0)?;
        assert_eq!(state(job).await?, (old_state.into(), 10, 10));
        if lease_seconds > 0 {
            run_sandbox_worker(&schema, true, 0)?;
            assert_eq!(state(job).await?, ("running".into(), 10, 20));
            sqlx::query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE id=$1")
                .bind(job)
                .execute(&pool)
                .await?;
        }
        run_sandbox_worker(&schema, true, 1)?;
        assert_eq!(state(job).await?, ("done".into(), 11, 20));
        assert_eq!(state(unrelated).await?, ("dead".into(), 10, 10));
        run_sandbox_worker(&schema, true, 0)?;
        let credit: (Option<Uuid>, i64, i64) = sqlx::query_as(
        "SELECT t.payment_intent_id,
         (SELECT COALESCE(sum(available_delta),0)::bigint FROM wallet_entries WHERE operation_id=$2),
         (SELECT count(*) FROM audit_log WHERE action='wallet.top_up.credited' AND target=$2::uuid::text)
         FROM store_web_topups t WHERE t.operation_id=$1",
    )
    .bind(operation).bind(id).fetch_one(&pool).await?;
        assert_eq!(credit, (Some(id), 100, 1));
        pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    }
    Ok(())
}

fn recovery_amount() -> Amount {
    let package = recovery_package();
    Amount {
        minor_units: package.minor_units,
        currency: package.currency,
    }
}

#[tokio::test]
async fn postgres_signed_success_refuses_orphan_and_mismatched_checkout() -> TestResult {
    use axum::http::StatusCode;
    use oteryn_payments::{IntentState, PaymentEvent};
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, admin, schema) = database().await?.ok_or("test database required")?;
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'orphan@example.invalid',now(),'unused','active','en')")
        .bind(account).execute(&pool).await?;
    let provider = TestProvider::new(SANDBOX_KEY.as_bytes())?;
    let payments = Payments::new(
        pool.clone(),
        provider.clone(),
        Accounts(pool.clone()),
        PaymentFlags { enabled: true },
    );
    let intent = payments.create_intent(account, recovery_amount()).await?;
    let operation = Uuid::now_v7();
    sqlx::query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency) VALUES($1,$2,'fixture',100,250,'PLN')")
        .bind(operation).bind(account).execute(&pool).await?;
    let body = serde_json::to_vec(&PaymentEvent {
        event_id: "orphan-paid".into(),
        intent_id: intent.id,
        provider_reference: intent.provider_reference,
        amount: intent.amount,
        state: IntentState::Succeeded,
    })?;
    let signature = provider.sign(&body)?;
    for bind_mismatched_terms in [false, true] {
        if bind_mismatched_terms {
            sqlx::query("UPDATE store_web_topups SET intended_payment_intent_id=$2,minor_units=251 WHERE operation_id=$1")
                .bind(operation).bind(intent.id).execute(&pool).await?;
        }
        let response = sandbox_app(&pool, true)
            .oneshot(sandbox_webhook_request(&body, &signature)?)
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let state: (String, bool) = sqlx::query_as(
            "SELECT p.state, NOT (
                EXISTS (SELECT 1 FROM payment_events WHERE intent_id=p.id)
                OR EXISTS (SELECT 1 FROM invoices WHERE intent_id=p.id)
                OR EXISTS (SELECT 1 FROM outbox WHERE kind='wallet.top_up' AND idempotency_key=p.id::text)
                OR EXISTS (SELECT 1 FROM store_web_topups WHERE payment_intent_id=p.id)
             ) FROM payment_intents p WHERE p.id=$1",
        )
        .bind(intent.id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(state, ("pending".into(), true));
    }
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn postgres_signed_sandbox_reversals_retry_after_wallet_pause() -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use oteryn_payments::{IntentState, PaymentEvent};
    use tower::ServiceExt;

    const CHILD: &str = "OTERYN_TEST_BROWSER_REVERSAL_PAUSE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "shop_web::tests::postgres_signed_sandbox_reversals_retry_after_wallet_pause",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ENV", "testing")
            .env("OTERYN_COIN_MATURITY_ENABLED", "true")
            .env("OTERYN_SHOP_TEST_PAYMENTS_ENABLED", "true")
            .env("OTERYN_WALLET_ENABLED", "false")
            .status()?;
        assert!(status.success());
        return Ok(());
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, admin, schema) = database().await?.ok_or("test database required")?;
    let provider = TestProvider::new(SANDBOX_KEY.as_bytes())?;
    for (lang, reversal, state, label, checkout_label) in [
        (
            "en",
            IntentState::Refunded,
            "refunded",
            "Refunded",
            "Payment refunded.",
        ),
        (
            "pl",
            IntentState::Chargeback,
            "chargeback",
            "Obciążenie zwrotne",
            "Płatność zwrócona.",
        ),
    ] {
        let account = Uuid::now_v7();
        sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,$2,now(),'unused','active',$3)")
            .bind(account).bind(format!("{lang}-reversal@example.invalid")).bind(lang).execute(&pool).await?;
        let (cookie, csrf) = browser_session(&pool, account).await?;
        let coins_url = format!("/{lang}/shop/coins");
        let start = sandbox_app(&pool, true)
            .oneshot(browser_post(
                &coins_url,
                &cookie,
                format!("_csrf={csrf}&operation={}&package=fixture", Uuid::now_v7()),
            )?)
            .await?;
        assert_eq!(start.status(), StatusCode::SEE_OTHER);
        let checkout_url = start.headers()["location"].to_str()?.to_owned();
        let id = Uuid::parse_str(checkout_url.rsplit('/').next().ok_or("missing intent")?)?;
        let reference =
            sqlx::query_scalar("SELECT provider_reference FROM payment_intents WHERE id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await?;
        let mut event = PaymentEvent {
            event_id: format!("{id}:paid"),
            intent_id: id,
            provider_reference: reference,
            amount: recovery_amount(),
            state: IntentState::Succeeded,
        };
        let paid = serde_json::to_vec(&event)?;
        let response = sandbox_app(&pool, true)
            .oneshot(sandbox_webhook_request(&paid, &provider.sign(&paid)?)?)
            .await?;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        run_sandbox_worker(&schema, true, 1)?;
        let receipt: Uuid = sqlx::query_scalar("SELECT id FROM invoices WHERE intent_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
        let snapshot = || async {
            sqlx::query_as::<_, (String, i64, i64, i64, i64)>(
                "SELECT p.state,
                 (SELECT COALESCE(sum(available_delta),0)::bigint FROM wallet_entries WHERE account_id=p.account_id),
                 (SELECT count(*) FROM payment_events WHERE intent_id=p.id),
                 (SELECT count(*) FROM browser_topup_reversals WHERE intent_id=p.id AND receipt_id=$2 AND debited=100),
                 (SELECT count(*) FROM audit_log WHERE action='wallet.top_up.reversed' AND target=p.id::text)
                 FROM payment_intents p WHERE p.id=$1",
            )
            .bind(id).bind(receipt).fetch_one(&pool).await
        };
        let page = |path: &str| {
            Request::get(path)
                .header("cookie", &cookie)
                .body(Body::empty())
        };
        event.event_id = format!("{id}:reverse");
        event.state = reversal;
        let body = serde_json::to_vec(&event)?;
        let signature = provider.sign(&body)?;
        let off = sandbox_app(&pool, false);
        let mismatch = serde_json::to_vec(&PaymentEvent {
            amount: Amount {
                minor_units: 251,
                currency: "PLN".into(),
            },
            ..event.clone()
        })?;
        for request in [
            sandbox_webhook_request(&body, &[0; 32])?,
            sandbox_webhook_request(&mismatch, &provider.sign(&mismatch)?)?,
        ] {
            assert_eq!(
                off.clone().oneshot(request).await?.status(),
                StatusCode::BAD_REQUEST
            );
        }
        for _ in 0..2 {
            let response = off
                .clone()
                .oneshot(sandbox_webhook_request(&body, &signature)?)
                .await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(snapshot().await?, ("succeeded".into(), 100, 1, 0, 0));
        }
        assert_eq!(
            off.clone().oneshot(page(&checkout_url)?).await?.status(),
            StatusCode::NOT_FOUND
        );
        let receipt_url = format!("/{lang}/panel/payments/receipts/{receipt}");
        let before = off.oneshot(page(&receipt_url)?).await?;
        assert_eq!(before.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(before.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(if lang == "en" { "Paid" } else { "Opłacona" }));

        let on = sandbox_app(&pool, true);
        let (left, right) = tokio::join!(
            on.clone()
                .oneshot(sandbox_webhook_request(&body, &signature)?),
            on.clone()
                .oneshot(sandbox_webhook_request(&body, &signature)?),
        );
        assert_eq!(left?.status(), StatusCode::NO_CONTENT);
        assert_eq!(right?.status(), StatusCode::NO_CONTENT);
        assert_eq!(snapshot().await?, (state.into(), 0, 2, 1, 1));
        let paused_again = sandbox_app(&pool, false)
            .oneshot(sandbox_webhook_request(&body, &signature)?)
            .await?;
        assert_eq!(paused_again.status(), StatusCode::NO_CONTENT);
        assert_eq!(snapshot().await?, (state.into(), 0, 2, 1, 1));

        let reversal_id: Uuid =
            sqlx::query_scalar("SELECT id FROM browser_topup_reversals WHERE intent_id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await?;
        for (path, expected) in [
            (
                format!("{coins_url}?checkout={id}"),
                checkout_label.to_owned(),
            ),
            (format!("/{lang}/panel/payments"), label.to_owned()),
            (receipt_url, label.to_owned()),
            (
                format!("/{lang}/shop/history"),
                format!("data-wallet-operation=\"{reversal_id}\""),
            ),
        ] {
            let response = on.clone().oneshot(page(&path)?).await?;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            assert!(html.contains(&expected), "{path} should contain {expected}");
        }
        use oteryn_identity::export::{ExportConfig, stream_download};
        let token = cookie.split_once('=').ok_or("missing session token")?.1;
        let config = ExportConfig { enabled: true };
        assert!(matches!(
            stream_download(&pool, &config, token).await,
            Err(StatusCode::FORBIDDEN)
        ));
        sqlx::query(
            "UPDATE web_sessions SET sudo_until=now()+interval '5 minutes' WHERE account_id=$1",
        )
        .bind(account)
        .execute(&pool)
        .await?;
        let download = stream_download(&pool, &config, token)
            .await
            .map_err(|status| status.to_string())?;
        let exported: serde_json::Value =
            serde_json::from_slice(&to_bytes(download, 1024 * 1024).await?)?;
        assert_eq!(exported["payment_intents"][0]["id"], id.to_string());
        assert_eq!(exported["payment_intents"][0]["state"], state);
        assert_eq!(
            exported["store_web_topups"][0]["payment_intent_id"],
            id.to_string()
        );
        if reversal == IntentState::Refunded {
            // The same receipt can advance to chargeback during a later pause.
            // Its existing reversal satisfies the debit requirement.
            event.event_id = format!("{id}:chargeback");
            event.state = IntentState::Chargeback;
            let chargeback = serde_json::to_vec(&event)?;
            let response = sandbox_app(&pool, false)
                .oneshot(sandbox_webhook_request(
                    &chargeback,
                    &provider.sign(&chargeback)?,
                )?)
                .await?;
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            assert_eq!(snapshot().await?, ("chargeback".into(), 0, 3, 1, 1));
        }
    }
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    Ok(())
}

async fn database() -> Result<Option<(PgPool, PgPool, String)>, Box<dyn std::error::Error>> {
    database_with_connections(8).await
}

async fn database_with_connections(
    max: u32,
) -> Result<Option<(PgPool, PgPool, String)>, Box<dyn std::error::Error>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED shop payment PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(None);
    };
    let admin = oteryn_db::lazy_pool(&url)?;
    let schema = format!("shop_payments_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(max)
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(c)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    Ok(Some((pool, admin, schema)))
}

#[tokio::test]
#[ignore = "requires Chromium and browser modules"]
async fn postgres_dummy_checkout_browser_360px() -> TestResult {
    use crate::worker::Handler;
    let Some((pool, admin, schema)) = database().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    let recipient = Uuid::now_v7();
    for (id, email) in [
        (account, "browser@example.invalid"),
        (recipient, "recipient@example.invalid"),
    ] {
        sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,$2,now(),'unused-test-hash','active','en')").bind(id).bind(email).execute(&pool).await?;
    }
    let topups = Arc::new(PaymentTopUps {
        signer: TestProvider::new(&[5; 32])?,
        pool: pool.clone(),
        payments: Payments::new(
            pool.clone(),
            TestProvider::new(&[5; 32])?,
            Accounts(pool.clone()),
            PaymentFlags { enabled: true },
        ),
        packages: vec![Package {
            key: "fixture".into(),
            coins: 100,
            minor_units: 250,
            currency: "PLN".into(),
        }],
    });
    let (cookie, _) = browser_session(&pool, account).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let app = oteryn_store::web::router(
        pool.clone(),
        oteryn_store::web::Flags {
            shop: true,
            top_ups: true,
            transfers: true,
            purchases: false,
        },
        oteryn_store::web::configured_backend(pool.clone(), Some(topups)),
        vec![format!("http://{address}")],
    )
    .route(
        "/static/css/tokens.css",
        axum::routing::get(|| async {
            (
                [("content-type", "text/css")],
                include_str!("../../../static/css/tokens.css"),
            )
        }),
    )
    .route(
        "/static/css/components.css",
        axum::routing::get(|| async {
            (
                [("content-type", "text/css")],
                include_str!("../../../static/css/components.css"),
            )
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let worker_pool = pool.clone();
    let worker = tokio::spawn(async move {
        let delivery = crate::wallet_topup::Delivery {
            pool: worker_pool.clone(),
            payments_enabled: true,
            wallet_enabled: true,
        };
        loop {
            let jobs = match oteryn_db::outbox::claim(&worker_pool, 10, 30).await {
                Ok(jobs) => jobs,
                Err(error) => return Err::<(), sqlx::Error>(error),
            };
            for job in jobs {
                let error = delivery.run(&job).await.err();
                oteryn_db::outbox::finish(&worker_pool, &job, error.as_deref(), false).await?;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    });
    let result = tokio::task::spawn_blocking(move || {
        std::process::Command::new(
            std::env::var("PORTAL_BROWSER_NODE").unwrap_or_else(|_| "node".into()),
        )
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../crates/store/src/web_checkout_browser.cjs"
        ))
        .env("PORTAL_BROWSER_URL", format!("http://{address}"))
        .env("PORTAL_BROWSER_COOKIE", cookie)
        .env("PORTAL_BROWSER_RECIPIENT", recipient.to_string())
        .status()
    })
    .await?;
    server.abort();
    worker.abort();
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    assert!(result?.success());
    Ok(())
}

fn recovery_topups(
    pool: &PgPool,
    packages: Vec<Package>,
) -> Result<Arc<PaymentTopUps>, oteryn_payments::Error> {
    Ok(Arc::new(PaymentTopUps {
        signer: TestProvider::new(&[5; 32])?,
        pool: pool.clone(),
        payments: Payments::new(
            pool.clone(),
            TestProvider::new(&[5; 32])?,
            Accounts(pool.clone()),
            PaymentFlags { enabled: true },
        ),
        packages,
    }))
}
fn recovery_package() -> Package {
    Package {
        key: "fixture".into(),
        coins: 100,
        minor_units: 250,
        currency: "PLN".into(),
    }
}

#[tokio::test]
async fn postgres_concurrent_legacy_checkout_retries_keep_original_binding() -> TestResult {
    let Some((pool, admin, schema)) = database().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    let other = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'legacy@example.invalid',now(),'test','active','en'),($2,'other@example.invalid',now(),'test','active','en')")
        .bind(account).bind(other).execute(&pool).await?;
    let package = recovery_package();
    let topups = recovery_topups(&pool, vec![package.clone()])?;
    // The claim cannot have created an otherwise matching intent from before it.
    topups
        .payments
        .create_intent(
            account,
            Amount {
                minor_units: package.minor_units,
                currency: package.currency.clone(),
            },
        )
        .await?;
    let operation = Uuid::now_v7();
    sqlx::query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency) VALUES($1,$2,$3,$4,$5,$6)")
        .bind(operation).bind(account).bind(&package.key).bind(package.coins)
        .bind(package.minor_units).bind(&package.currency).execute(&pool).await?;

    // A later payment with the same terms already belongs to another operation.
    let bound = topups
        .create(account, Uuid::now_v7(), package.key.clone())
        .await
        .map_err(|e| format!("{e:?}"))?;
    let topups = recovery_topups(&pool, vec![])?;
    assert_eq!(
        topups.create(other, operation, package.key.clone()).await,
        Err(Error::Conflict)
    );
    assert_eq!(
        topups.create(account, operation, "other".into()).await,
        Err(Error::Conflict)
    );
    let reserved: Option<Uuid> = sqlx::query_scalar(
        "SELECT intended_payment_intent_id FROM store_web_topups WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(reserved, None);

    let (left, right) = tokio::join!(
        topups.create(account, operation, package.key.clone()),
        topups.create(account, operation, package.key.clone())
    );
    let recovered = left.map_err(|e| format!("legacy claim recovery: {e:?}"))?;
    assert_eq!(right, Ok(recovered));
    assert_ne!(bound, recovered);
    let keys: (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT payment_intent_id,intended_payment_intent_id FROM store_web_topups WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(keys, (Some(recovered), Some(recovered)));
    let intent = topups.payments.intent(recovered).await?;
    assert_eq!(intent.account_id, account);
    assert_eq!(intent.amount.minor_units, package.minor_units);
    assert_eq!(intent.amount.currency, package.currency);
    let checkout = topups
        .checkout(account, recovered, None)
        .await
        .map_err(|e| format!("{e:?}"))?
        .ok_or("missing checkout")?;
    assert!(checkout.pending);
    assert_eq!(checkout.package.key, package.key);
    assert_eq!(checkout.package.coins, package.coins);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM payment_intents")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 3);
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_checkout_resumes_after_claim_and_after_intent_commit() -> TestResult {
    let started = std::time::Instant::now();
    let Some((pool, admin, schema)) = database().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'resume@example.invalid',now(),'test','active','en')").bind(account).execute(&pool).await?;
    let topups = recovery_topups(&pool, vec![recovery_package()])?;
    let (cookie, csrf) = browser_session(&pool, account).await?;
    let app = oteryn_store::web::router(
        pool.clone(),
        oteryn_store::web::Flags {
            shop: true,
            top_ups: true,
            ..Default::default()
        },
        oteryn_store::web::configured_backend(pool.clone(), Some(topups.clone())),
        vec!["https://portal.example".into()],
    );
    use tower::ServiceExt;
    for table in ["payment_intents", "store_web_topups"] {
        let operation = Uuid::now_v7();
        // Fail before intent commit, then independently after intent commit at
        // the link writer. The claim survives either transaction's rollback.
        sqlx::raw_sql("CREATE FUNCTION interrupt_checkout() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected checkout interruption'; END $$").execute(&pool).await?;
        let trigger = if table == "payment_intents" {
            "CREATE TRIGGER interrupt_checkout BEFORE INSERT ON payment_intents FOR EACH ROW EXECUTE FUNCTION interrupt_checkout()"
        } else {
            "CREATE TRIGGER interrupt_checkout BEFORE UPDATE ON store_web_topups FOR EACH ROW EXECUTE FUNCTION interrupt_checkout()"
        };
        sqlx::raw_sql(trigger).execute(&pool).await?;
        let form = format!("_csrf={csrf}&operation={operation}&package=fixture");
        let failed = app
            .clone()
            .oneshot(browser_post("/en/shop/coins", &cookie, form.clone())?)
            .await?;
        assert_eq!(failed.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        let reserved: Option<Uuid> = sqlx::query_scalar(
            "SELECT intended_payment_intent_id FROM store_web_topups WHERE operation_id=$1",
        )
        .bind(operation)
        .fetch_one(&pool)
        .await?;
        let reserved = reserved.ok_or("missing reserved provider key")?;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM payment_intents WHERE id=$1")
            .bind(reserved)
            .fetch_one(&pool)
            .await?;
        assert_eq!(count, i64::from(table == "store_web_topups"));
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP TRIGGER interrupt_checkout ON {table}; DROP FUNCTION interrupt_checkout()"
        )))
        .execute(&pool)
        .await?;
        for _ in 0..2 {
            let response = app
                .clone()
                .oneshot(browser_post("/en/shop/coins", &cookie, form.clone())?)
                .await?;
            assert_eq!(response.status(), axum::http::StatusCode::SEE_OTHER);
            assert_eq!(
                response.headers()["location"],
                format!("/en/shop/test-checkout/{reserved}")
            );
        }
        let (left, right) = tokio::join!(
            topups.create(account, operation, "fixture".into()),
            topups.create(account, operation, "fixture".into())
        );
        assert_eq!(left, Ok(reserved));
        assert_eq!(right, Ok(reserved));
        let checkout = topups
            .checkout(account, reserved, None)
            .await
            .map_err(|e| format!("{e:?}"))?;
        assert!(checkout.is_some_and(|c| c.pending && c.package.coins == 100));
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM payment_intents")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 2);
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    eprintln!(
        "PG postgres_checkout_resumes_after_claim_and_after_intent_commit {:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_checkout_replays_after_package_change_and_removal() -> TestResult {
    let started = std::time::Instant::now();
    let Some((pool, admin, schema)) = database().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    let operation = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'replay@example.invalid',now(),'test','active','en')").bind(account).execute(&pool).await?;
    let original = recovery_topups(&pool, vec![recovery_package()])?;
    let intent = original
        .create(account, operation, "fixture".into())
        .await
        .map_err(|e| format!("{e:?}"))?;
    let (cookie, csrf) = browser_session(&pool, account).await?;
    use tower::ServiceExt;
    for packages in [
        vec![Package {
            coins: 900,
            minor_units: 1200,
            ..recovery_package()
        }],
        packages_for_creation(Some("[]")),
        packages_for_creation(None),
    ] {
        let topups = recovery_topups(&pool, packages)?;
        let app = oteryn_store::web::router(
            pool.clone(),
            oteryn_store::web::Flags {
                shop: true,
                top_ups: true,
                ..Default::default()
            },
            oteryn_store::web::configured_backend(pool.clone(), Some(topups.clone())),
            vec!["https://portal.example".into()],
        );
        let response = app
            .oneshot(browser_post(
                "/en/shop/coins",
                &cookie,
                format!("_csrf={csrf}&operation={operation}&package=fixture"),
            )?)
            .await?;
        assert_eq!(response.status(), axum::http::StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()["location"],
            format!("/en/shop/test-checkout/{intent}")
        );
        let checkout = topups
            .checkout(account, intent, None)
            .await
            .map_err(|e| format!("{e:?}"))?
            .ok_or("missing checkout")?;
        assert_eq!(
            (checkout.package.coins, checkout.package.minor_units),
            (100, 250)
        );
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM payment_intents")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    eprintln!(
        "PG postgres_checkout_replays_after_package_change_and_removal {:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_non_rfc_v7_checkout_keys_never_claim_payments() -> TestResult {
    let started = std::time::Instant::now();
    let (pool, admin, schema) = database()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let topups = PaymentTopUps {
        signer: TestProvider::new(&[5; 32])?,
        pool: pool.clone(),
        payments: Payments::new(
            pool.clone(),
            TestProvider::new(&[5; 32])?,
            Accounts(pool.clone()),
            PaymentFlags { enabled: true },
        ),
        packages: vec![Package {
            key: "regression".into(),
            coins: 100,
            minor_units: 250,
            currency: "PLN".into(),
        }],
    };
    for variant in ["0000", "c000", "e000"] {
        let key = format!("019a65f0-0000-7000-{variant}-000000000003").parse()?;
        assert!(matches!(
            topups
                .create(Uuid::now_v7(), key, "regression".into())
                .await,
            Err(Error::Invalid)
        ));
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM store_web_topups")
            .fetch_one(&pool)
            .await?,
        0
    );
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    eprintln!(
        "PG postgres_non_rfc_v7_checkout_keys_never_claim_payments duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_single_connection_and_saturated_settlement() -> TestResult {
    for connections in [1, 3] {
        let Some((pool, admin, schema)) = database_with_connections(connections).await? else {
            return Ok(());
        };
        let account = Uuid::now_v7();
        sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'pool@example.invalid',now(),'unused','active','en')").bind(account).execute(&pool).await?;
        let provider = TestProvider::new(&[5; 32])?;
        let payments = Payments::new(
            pool.clone(),
            provider.clone(),
            Accounts(pool.clone()),
            PaymentFlags { enabled: true },
        );
        let intent = payments
            .create_intent(
                account,
                Amount {
                    minor_units: 250,
                    currency: "PLN".into(),
                },
            )
            .await?;
        let body = serde_json::to_vec(&oteryn_payments::PaymentEvent {
            event_id: "pool-settlement".into(),
            intent_id: intent.id,
            provider_reference: intent.provider_reference,
            amount: intent.amount,
            state: oteryn_payments::IntentState::Succeeded,
        })?;
        let signature = provider.sign(&body)?;
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let (a, b, c) = tokio::join!(
                payments.webhook(&body, &signature),
                payments.webhook(&body, &signature),
                payments.webhook(&body, &signature)
            );
            Ok::<_, oteryn_payments::Error>([a?, b?, c?])
        })
        .await??;
        assert_eq!(
            result
                .iter()
                .filter(|r| **r == oteryn_payments::WebhookOutcome::Applied)
                .count(),
            1
        );
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn l6_01_refund_retains_identity_rules_while_acquisition_is_restricted() -> TestResult {
    use oteryn_payments::{IntentState, PaymentEvent};
    let started = std::time::Instant::now();
    let Some((pool, admin, schema)) = database().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,'refund@example.invalid','test','active',now(),'en')").bind(account).execute(&pool).await?;
    let provider = TestProvider::new(&[5; 32])?;
    let payments = Payments::new(
        pool.clone(),
        provider.clone(),
        Accounts(pool.clone()),
        PaymentFlags { enabled: true },
    );
    let amount = Amount {
        minor_units: 250,
        currency: "PLN".into(),
    };
    let intent = payments.create_intent(account, amount.clone()).await?;
    sqlx::query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id) VALUES($1,$2,'refund-package',100,250,'PLN',$1)").bind(intent.id).bind(account).execute(&pool).await?;
    let mut event = PaymentEvent {
        event_id: "paid".into(),
        intent_id: intent.id,
        provider_reference: intent.provider_reference,
        amount: amount.clone(),
        state: IntentState::Succeeded,
    };
    let body = serde_json::to_vec(&event)?;
    payments.webhook(&body, &provider.sign(&body)?).await?;
    sqlx::query("INSERT INTO account_terminations(account_id,scheduled_for) VALUES($1,now()+interval '14 days')").bind(account).execute(&pool).await?;
    assert!(matches!(
        payments.create_intent(account, amount).await,
        Err(oteryn_payments::Error::AccountDenied)
    ));
    event.event_id = "refund".into();
    event.state = IntentState::Refunded;
    let body = serde_json::to_vec(&event)?;
    payments.webhook(&body, &provider.sign(&body)?).await?;
    let state: String = sqlx::query_scalar("SELECT state FROM payment_intents WHERE id=$1")
        .bind(intent.id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "refunded");
    assert!(matches!(
        payments.intent(intent.id).await,
        Err(oteryn_payments::Error::AccountDenied)
    ));
    let entries: i64 = sqlx::query_scalar("SELECT count(*) FROM wallet_entries")
        .fetch_one(&pool)
        .await?;
    assert_eq!(entries, 0);
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    eprintln!(
        "PG l6_01_refund_retains_identity_rules_while_acquisition_is_restricted {:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_payment_account_state_held_lock_sheds_within_read_budget() -> TestResult {
    use sqlx::Connection;
    use std::time::{Duration, Instant};
    let Some((pool, admin, schema)) = database().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'held@example.invalid',now(),'unused-test-hash','active','en')").bind(account).execute(&pool).await?;
    let mut blocker =
        sqlx::PgConnection::connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?).await?;
    sqlx::query("BEGIN").execute(&mut blocker).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT id FROM {schema}.accounts WHERE id=$1 FOR UPDATE"
    )))
    .bind(account)
    .execute(&mut blocker)
    .await?;

    let accounts = Accounts(pool.clone());
    let started = Instant::now();
    let observed = tokio::time::timeout(Duration::from_secs(10), accounts.state(account)).await;
    let elapsed = started.elapsed();
    sqlx::query("ROLLBACK").execute(&mut blocker).await?;
    blocker.close().await?;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;

    let observed = observed.map_err(|_| "account state still waiting at 10 s on a held lock")?;
    assert!(observed.is_err(), "{observed:?}");
    assert!(
        elapsed < Duration::from_secs(4),
        "budget exceeded: {elapsed:?}"
    );
    Ok(())
}

#[test]
fn r8_package_wallet_ceiling() {
    let mut package = Package {
        key: "boundary".into(),
        minor_units: 500,
        currency: "JPY".into(),
        coins: oteryn_wallet::MAX_BALANCE,
    };
    assert!(valid_packages(std::slice::from_ref(&package)));
    package.coins += 1;
    assert!(!valid_packages(&[package]));
}

#[tokio::test]
async fn checkout_observes_wallet_capacity() -> TestResult {
    let Some((pool, admin, schema)) = database().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'capacity@example.invalid',now(),'test','active','en')").bind(account).execute(&pool).await?;
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
        .bind(account)
        .execute(&pool)
        .await?;
    let funding = Uuid::now_v7();
    let balance = oteryn_wallet::MAX_BALANCE - 1;
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'adjustment',$2,$3)",
    )
    .bind(funding)
    .bind(account)
    .bind(balance)
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta) VALUES($1,$2,$3,$4,0)").bind(Uuid::now_v7()).bind(funding).bind(account).bind(balance).execute(&pool).await?;
    for coins in [2, 1] {
        let topups = recovery_topups(
            &pool,
            vec![Package {
                coins,
                ..recovery_package()
            }],
        )?;
        let intent = topups
            .create(account, Uuid::now_v7(), "fixture".into())
            .await
            .map_err(|e| format!("{e:?}"))?;
        let paid = topups.checkout(account, intent, Some("pay".into())).await;
        assert_eq!(paid.is_ok(), coins == 1, "checkout with {coins} coins");
        let (state, invoices): (String,i64) = sqlx::query_as("SELECT state,(SELECT count(*) FROM invoices WHERE intent_id=$1) FROM payment_intents WHERE id=$1").bind(intent).fetch_one(&pool).await?;
        assert_eq!(
            (state.as_str(), invoices),
            if coins == 1 {
                ("succeeded", 1)
            } else {
                ("pending", 0)
            }
        );
    }
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_competing_checkout_decisions_conflict_and_winner_replays() -> TestResult {
    let Some((pool, admin, schema)) = database().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'decision@example.invalid',now(),'unused-test-hash','active','en')")
        .bind(account).execute(&pool).await?;
    let topups = recovery_topups(&pool, vec![recovery_package()])?;
    let intent = topups
        .create(account, Uuid::now_v7(), "fixture".into())
        .await
        .map_err(|e| format!("{e:?}"))?;

    let mut lock = pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await?;
    sqlx::query("SELECT id FROM payment_intents WHERE id=$1 FOR UPDATE")
        .bind(intent)
        .execute(&mut *lock)
        .await?;
    let pay = {
        let topups = topups.clone();
        tokio::spawn(async move { topups.checkout(account, intent, Some("pay".into())).await })
    };
    let reject = {
        let topups = topups.clone();
        tokio::spawn(async move {
            topups
                .checkout(account, intent, Some("reject".into()))
                .await
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "WITH RECURSIVE blocked(pid) AS (
                    SELECT $1::int
                    UNION
                    SELECT a.pid FROM pg_stat_activity a
                    JOIN blocked b ON b.pid = ANY(pg_blocking_pids(a.pid))
                    WHERE a.datname = current_database() AND a.wait_event_type = 'Lock'
                      AND a.query LIKE '%FROM payment_intents%FOR UPDATE%'
                ) SELECT count(*) - 1 FROM blocked",
            )
            .bind(blocker)
            .fetch_one(&pool)
            .await?;
            if waiting == 2 {
                return Ok::<_, sqlx::Error>(());
            }
            assert!(!pay.is_finished() && !reject.is_finished());
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| "both checkout decisions must wait for the held intent")??;
    lock.commit().await?;
    let (paid, rejected) = (pay.await?, reject.await?);
    let (winning_action, losing_action, terminal_status) = match (paid, rejected) {
        (Ok(Some(checkout)), Err(Error::Conflict)) => {
            assert_eq!(checkout.status, "checkout-succeeded");
            ("pay", "reject", "checkout-succeeded")
        }
        (Err(Error::Conflict), Ok(Some(checkout))) => {
            assert_eq!(checkout.status, "checkout-failed");
            ("reject", "pay", "checkout-failed")
        }
        other => {
            return Err(
                format!("expected one checkout decision and one conflict, got {other:?}").into(),
            );
        }
    };
    let replay = topups
        .checkout(account, intent, Some(winning_action.into()))
        .await
        .map_err(|e| format!("{e:?}"))?
        .ok_or("missing checkout on replay")?;
    assert_eq!(replay.status, terminal_status);
    assert!(matches!(
        topups
            .checkout(account, intent, Some(losing_action.into()))
            .await,
        Err(Error::Conflict)
    ));
    let decisions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM payment_events WHERE intent_id=$1")
            .bind(intent)
            .fetch_one(&pool)
            .await?;
    assert_eq!(decisions, 1);

    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    Ok(())
}
