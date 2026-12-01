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
        let app = router_for(pool.clone(), testing, enabled);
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
async fn postgres_signed_replay_after_checkout_retry_recovers_final_expired_lease() -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use base64::{Engine, engine::general_purpose::STANDARD};
    use oteryn_db::outbox;
    use oteryn_payments::{IntentState, PaymentEvent};
    use tower::ServiceExt;

    const CHILD: &str = "TEST_FINAL_EXPIRED_TOP_UP_LEASE";
    const KEY: &str = "fixture-signing-key-for-final-expired-lease";
    if std::env::var_os(CHILD).is_none() {
        // Isolate the production route and worker flags from other tests.
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                concat!(
                    module_path!(),
                    "::postgres_signed_replay_after_checkout_retry_recovers_final_expired_lease"
                )
                .split_once("::")
                .ok_or("missing test module")?
                .1,
                "--exact",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .envs([
                ("OTERYN_ENV", "testing"),
                ("OTERYN_PUBLIC_ORIGIN", "https://portal.example"),
                ("OTERYN_SHOP_ENABLED", "true"),
                ("OTERYN_SHOP_TOP_UPS_ENABLED", "true"),
                ("OTERYN_SHOP_TEST_PAYMENTS_ENABLED", "true"),
                ("OTERYN_PAYMENTS_ENABLED", "true"),
                ("OTERYN_WALLET_ENABLED", "true"),
                ("OTERYN_COIN_MATURITY_ENABLED", "false"),
                ("OTERYN_SHOP_TEST_PAYMENT_KEY", KEY),
                ("OTERYN_ADMIN_PANEL", "true"),
                ("OTERYN_ADMIN_HOST", "staff.test"),
                ("OTERYN_ADMIN_COMMERCE", "true"),
                ("OTERYN_MFA_KEY", &"42".repeat(32)),
                (
                    "OTERYN_SHOP_TOP_UP_PACKAGES",
                    r#"[{"key":"fixture","coins":100,"minor_units":250,"currency":"PLN"}]"#,
                ),
            ])
            .output()?;
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let (pool, admin, schema) = database()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required for lease recovery")?;
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'lease@example.invalid',now(),'unused','active','en')")
        .bind(account).execute(&pool).await?;
    let (cookie, csrf) = browser_session(&pool, account).await?;
    let operation = Uuid::now_v7();
    let provider = TestProvider::new(KEY.as_bytes())?;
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
    let id = intent.id;
    let event = PaymentEvent {
        event_id: "legacy-settlement".into(),
        intent_id: id,
        provider_reference: intent.provider_reference,
        amount: intent.amount,
        state: IntentState::Succeeded,
    };
    let body = serde_json::to_vec(&event)?;
    let signature = provider.sign(&body)?;
    let webhook = |signature: &[u8]| {
        Request::post("/__test/payments/webhook")
            .header("x-test-payment-signature", STANDARD.encode(signature))
            .body(Body::from(body.clone()))
    };
    let app = router(pool.clone());
    assert_eq!(
        app.oneshot(webhook(&signature)?).await?.status(),
        StatusCode::NO_CONTENT
    );
    // Recreate the durable legacy state before the final worker claim.
    sqlx::query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,intended_payment_intent_id) VALUES($1,$2,'fixture',100,250,'PLN',$3)")
        .bind(operation).bind(account).bind(id).execute(&pool).await?;
    sqlx::query("UPDATE outbox SET attempts=max_attempts-1 WHERE idempotency_key=$1")
        .bind(id.to_string())
        .execute(&pool)
        .await?;
    let expired = outbox::claim(&pool, 1, 60)
        .await?
        .pop()
        .ok_or("missing final claim")?;
    sqlx::query("UPDATE outbox SET leased_until=now() WHERE id=$1")
        .bind(expired.id)
        .execute(&pool)
        .await?;
    let mut worker = crate::worker::Registry::default();
    crate::wallet_topup::register(&mut worker, pool.clone())?;
    assert_eq!(worker.batch(&pool).await?, 0);
    let state = || {
        sqlx::query_as::<_, (String, i32, i32, Option<String>)>(
            "SELECT state,attempts,max_attempts,last_error FROM outbox WHERE id=$1",
        )
        .bind(expired.id)
        .fetch_one(&pool)
    };
    let dead = (
        "dead".into(),
        expired.attempts,
        expired.attempts,
        Some("lease expired on final attempt".into()),
    );
    assert_eq!(state().await?, dead);

    let staff = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'staff@example.invalid',now(),'unused','active','en')")
        .bind(staff).execute(&pool).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(staff).execute(&pool).await?;
    let (staff_cookie, _) = browser_session(&pool, staff).await?;
    crate::test_staff::browser(&pool, staff, &staff_cookie).await?;
    let staff_views =
        |lang: &'static str, label: &'static str, value: &'static str, backlog: i64| {
            let pool = pool.clone();
            let staff_cookie = staff_cookie.clone();
            async move {
                let get = |uri: String| {
                    Request::get(uri)
                        .header("host", "staff.test")
                        .header("cookie", &staff_cookie)
                        .header("accept-language", lang)
                        .body(Body::empty())
                };
                let page = oteryn_admin::commerce::configured_router(pool.clone())?
                    .oneshot(get(format!("/admin/commerce?intent={id}"))?)
                    .await?;
                assert_eq!(page.status(), StatusCode::OK);
                let html = to_bytes(page.into_body(), 200_000).await?;
                assert!(
                    std::str::from_utf8(&html)?
                        .contains(&format!("<dt>{label}</dt><dd>{value}</dd>"))
                );
                let response = oteryn_admin::web::configured_router(pool)?
                    .oneshot(get("/admin/system/data".into())?)
                    .await?;
                assert_eq!(response.status(), StatusCode::OK);
                let data: serde_json::Value =
                    serde_json::from_slice(&to_bytes(response.into_body(), 200_000).await?)?;
                assert_eq!(data["outbox"]["value"]["backlog"].as_i64(), Some(backlog));
                Ok::<_, Box<dyn std::error::Error>>(())
            }
        };
    staff_views("en", "Wallet delivery job", "Stopped after retries", 0).await?;

    let get = |uri: &str| {
        Request::get(uri)
            .header("cookie", &cookie)
            .body(Body::empty())
    };
    let retry = format!("_csrf={csrf}&operation={operation}&package=fixture");
    let disabled = router_for(pool.clone(), true, false);
    assert_eq!(
        disabled
            .clone()
            .oneshot(webhook(&signature)?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    for lang in ["en", "pl"] {
        let coins = format!("/{lang}/shop/coins");
        let page = disabled.clone().oneshot(get(&coins)?).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = to_bytes(page.into_body(), 65536).await?;
        let html = std::str::from_utf8(&html)?;
        assert!(!html.contains(&format!("action=\"{coins}\"")));
        assert!(!html.contains("/shop/test-checkout/"));
        assert_eq!(
            disabled
                .clone()
                .oneshot(browser_post(&coins, &cookie, retry.clone())?)
                .await?
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            disabled
                .clone()
                .oneshot(get(&format!("/{lang}/shop/test-checkout/{id}"))?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    let link = || {
        sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT payment_intent_id FROM store_web_topups WHERE operation_id=$1",
        )
        .bind(operation)
        .fetch_one(&pool)
    };
    assert_eq!(link().await?, None);
    assert_eq!(state().await?, dead);

    // A fresh router resumes the owner's existing operation in either locale.
    let app = router(pool.clone());
    let invalid_csrf = browser_post(
        "/en/shop/coins",
        &cookie,
        format!("_csrf=invalid&operation={operation}&package=fixture"),
    )?;
    assert_eq!(
        app.clone().oneshot(invalid_csrf).await?.status(),
        StatusCode::FORBIDDEN
    );
    let (staff_browser, staff_csrf) = browser_session(&pool, staff).await?;
    let foreign = browser_post(
        "/en/shop/coins",
        &staff_browser,
        format!("_csrf={staff_csrf}&operation={operation}&package=fixture"),
    )?;
    assert_eq!(
        app.clone().oneshot(foreign).await?.status(),
        StatusCode::CONFLICT
    );
    for lang in ["en", "pl"] {
        let response = app
            .clone()
            .oneshot(browser_post(
                &format!("/{lang}/shop/coins"),
                &cookie,
                retry.clone(),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()["location"],
            format!("/{lang}/shop/test-checkout/{id}")
        );
    }
    assert_eq!(link().await?, Some(id));
    assert_eq!(
        app.clone().oneshot(webhook(&[0; 32])?).await?.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(state().await?, dead);
    for _ in 0..2 {
        assert_eq!(
            app.clone().oneshot(webhook(&signature)?).await?.status(),
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(
        state().await?,
        (
            "pending".into(),
            expired.attempts,
            2 * expired.attempts,
            None
        )
    );
    assert!(!outbox::finish(&pool, &expired, None, false).await?);
    staff_views("pl", "Zadanie doładowania portfela", "Oczekuje", 1).await?;
    assert_eq!(outbox::counts(&pool).await?.pending, 1);
    assert_eq!(worker.batch(&pool).await?, 1);
    assert_eq!(
        app.clone().oneshot(webhook(&signature)?).await?.status(),
        StatusCode::NO_CONTENT
    );
    staff_views("en", "Wallet delivery job", "Completed", 0).await?;
    assert_eq!(worker.batch(&pool).await?, 0);
    assert_eq!(
        state().await?,
        (
            "done".into(),
            expired.attempts + 1,
            2 * expired.attempts,
            None
        )
    );
    let (entries, balance): (i64, i64) = sqlx::query_as(
        "SELECT count(*), COALESCE(SUM(available_delta),0)::bigint FROM wallet_entries WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(&pool)
    .await?;
    assert_eq!((entries, balance), (1, 100));
    for (lang, credited) in [
        ("en", "Payment accepted; coins have been credited."),
        ("pl", "Płatność przyjęta, coiny zostały zaksięgowane."),
    ] {
        for path in [
            format!("/{lang}/shop/test-checkout/{id}"),
            format!("/{lang}/shop/coins?checkout={id}"),
        ] {
            let page = app.clone().oneshot(get(&path)?).await?;
            assert_eq!(page.status(), StatusCode::OK);
            let html = to_bytes(page.into_body(), 65536).await?;
            assert!(std::str::from_utf8(&html)?.contains(credited));
        }
        let history = app
            .clone()
            .oneshot(get(&format!("/{lang}/shop/history"))?)
            .await?;
        assert_eq!(history.status(), StatusCode::OK);
        let html = to_bytes(history.into_body(), 65536).await?;
        assert!(std::str::from_utf8(&html)?.contains(&format!("data-wallet-operation=\"{id}\"")));
    }

    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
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
