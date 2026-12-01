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
async fn postgres_worker_settles_fitting_overcommitted_checkout() -> TestResult {
    use crate::{
        wallet_topup::{Delivery, Policy},
        worker::{Handler, Registry},
    };
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use oteryn_wallet::{HistoryPage, Ledger, MAX_BALANCE, WalletFlags};
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, admin, schema) = database()
        .await?
        .ok_or("top-up settlement requires PostgreSQL")?;
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,email_verified_at,password_hash,status,locale)
         VALUES('overcommitted@example.invalid',now(),'unused','active','pl') RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
        .bind(account)
        .execute(&pool)
        .await?;
    let adjustment = "WITH op AS (
         INSERT INTO wallet_operations(id,kind,account_id,amount)
         VALUES(uuidv7(),'adjustment',$1,$2) RETURNING id
     )
     INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
     SELECT uuidv7(),id,$1,$2,0 FROM op";
    let max = MAX_BALANCE;
    sqlx::query(adjustment)
        .bind(account)
        .bind(max - 60)
        .execute(&pool)
        .await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(account)
        .fetch_one(&mut *tx)
        .await?;
    oteryn_wallet::reserve_incoming_in(&mut tx, Uuid::now_v7(), account, 9).await?;
    tx.commit().await?;
    let (cookie, csrf) = browser_session(&pool, account).await?;
    let topups = recovery_topups(
        &pool,
        vec![
            Package {
                key: "large".into(),
                coins: 30,
                ..recovery_package()
            },
            Package {
                key: "small".into(),
                coins: 20,
                ..recovery_package()
            },
        ],
    )?;
    let app = |top_ups| {
        oteryn_store::web::router(
            pool.clone(),
            oteryn_store::web::Flags {
                shop: true,
                top_ups,
                ..Default::default()
            },
            oteryn_store::web::configured_backend(pool.clone(), Some(topups.clone())),
            vec!["https://portal.example".into()],
        )
    };
    let get = |path: &str| {
        Request::get(path)
            .header("cookie", &cookie)
            .body(Body::empty())
    };
    let mut intents = Vec::new();
    for (lang, package) in [("en", "large"), ("pl", "small")] {
        let coins_page = format!("/{lang}/shop/coins");
        let disabled = app(false).oneshot(get(&coins_page)?).await?;
        assert_eq!(disabled.status(), StatusCode::OK);
        let body = to_bytes(disabled.into_body(), 65536).await?;
        assert!(!String::from_utf8_lossy(&body).contains(&format!("action=\"{coins_page}\"")));
        let response = app(true)
            .oneshot(browser_post(
                &coins_page,
                &cookie,
                format!(
                    "_csrf={csrf}&operation={}&package={package}",
                    Uuid::now_v7()
                ),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let checkout = response.headers()["location"].to_str()?;
        let intent = Uuid::parse_str(checkout.rsplit('/').next().ok_or("missing intent")?)?;
        assert_eq!(
            app(false).oneshot(get(checkout)?).await?.status(),
            StatusCode::NOT_FOUND
        );
        let payment =
            |token: &str| browser_post(checkout, &cookie, format!("_csrf={token}&action=pay"));
        assert_eq!(
            app(true).oneshot(payment("invalid")?).await?.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app(true).oneshot(payment(&csrf)?).await?.status(),
            StatusCode::SEE_OTHER
        );
        intents.push(intent);
    }
    let [large, small] = intents.try_into().map_err(|_| "expected two checkouts")?;
    // The previous staff adjustment path committed this entry after both checkouts paid.
    sqlx::query(adjustment)
        .bind(account)
        .bind(31_i64)
        .execute(&pool)
        .await?;

    let worker = pool
        .options()
        .clone()
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let (id, kind, payload, attempts) = sqlx::query_as(
        "SELECT id,kind,payload::text,attempts FROM outbox WHERE kind='wallet.top_up' AND idempotency_key=$1",
    ).bind(small.to_string()).fetch_one(&worker).await?;
    let job = oteryn_db::outbox::Job {
        id,
        kind,
        payload,
        attempts,
    };
    let delivery = Delivery {
        pool: worker.clone(),
        payments_enabled: true,
        wallet_enabled: true,
    };
    for (payments_enabled, wallet_enabled) in [(false, true), (true, false)] {
        let off = Delivery {
            payments_enabled,
            wallet_enabled,
            ..delivery.clone()
        };
        assert_eq!(off.run(&job).await, Err("top-up features disabled".into()));
    }
    let mut bad_job = job.clone();
    let mut payload: oteryn_payments::TopUpJob = serde_json::from_str(&bad_job.payload)?;
    payload.amount += 1;
    bad_job.payload = serde_json::to_string(&payload)?;
    assert_eq!(
        delivery.run(&bad_job).await,
        Err("top-up checkout/intent/job mismatch".into())
    );

    let ledger = Ledger::new(
        pool.clone(),
        WalletFlags { enabled: true },
        Policy,
        Policy,
        Policy,
    );
    assert_eq!(ledger.balance(account).await?.available, max - 29);
    let mut registry = Registry::default();
    registry.register("wallet.top_up", Arc::new(delivery))?;
    assert_eq!(registry.batch(&worker).await?, 2);
    let jobs: Vec<(String, i32, Option<String>)> = sqlx::query_as(
        "SELECT state,attempts,last_error FROM outbox WHERE kind='wallet.top_up' ORDER BY idempotency_key=$1",
    ).bind(small.to_string()).fetch_all(&pool).await?;
    assert_eq!(
        jobs,
        [
            (String::from("pending"), 0, None),
            (String::from("done"), 1, None)
        ]
    );
    assert_eq!(ledger.balance(account).await?.available, max - 9);
    assert!(ledger.operation(large).await?.is_none());
    assert_eq!(
        ledger
            .operation(small)
            .await?
            .ok_or("missing credit")?
            .amount,
        20
    );
    assert_eq!(
        ledger.history(account, HistoryPage::default()).await?[0].operation_id,
        small
    );

    for (lang, credited) in [
        ("en", "coins have been credited"),
        ("pl", "coiny zostały zaksięgowane"),
    ] {
        let status = app(true)
            .oneshot(get(&format!("/{lang}/shop/coins?checkout={small}"))?)
            .await?;
        assert_eq!(status.status(), StatusCode::OK);
        let text = to_bytes(status.into_body(), 65536).await?;
        assert!(String::from_utf8_lossy(&text).contains(credited));
    }

    sqlx::query(
        "UPDATE web_sessions SET sudo_until=now()+interval '5 minutes' WHERE account_id=$1",
    )
    .bind(account)
    .execute(&pool)
    .await?;
    let (_, token) = cookie.split_once('=').ok_or("missing session token")?;
    let export = oteryn_identity::export::stream_download(
        &pool,
        &oteryn_identity::export::ExportConfig { enabled: true },
        token,
    )
    .await
    .map_err(|status| status.to_string())?;
    let export: serde_json::Value = serde_json::from_slice(&to_bytes(export, 1024 * 1024).await?)?;
    assert!(
        export["wallet_entries"]
            .as_array()
            .ok_or("missing wallet entries")?
            .iter()
            .any(|row| row["operation_id"] == small.to_string() && row["available_delta"] == 20)
    );
    assert!(
        export["wallet_operations"]
            .as_array()
            .ok_or("missing wallet operations")?
            .iter()
            .any(|row| row["id"] == small.to_string() && row["kind"] == "top_up")
    );

    let mut snapshot = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *snapshot)
        .await?;
    let staff_wallet = oteryn_wallet::admin_view::read_in(&mut snapshot, account, None)
        .await?
        .ok_or("missing staff wallet")?;
    assert_eq!(staff_wallet.balance.available, max - 9);
    snapshot.commit().await?;

    // Re-deliver after a worker restart, as after losing an acknowledgement.
    worker.close().await;
    let restarted = pool
        .options()
        .clone()
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let delivery = Delivery {
        pool: restarted.clone(),
        payments_enabled: true,
        wallet_enabled: true,
    };
    delivery.run(&job).await?;
    assert_eq!(ledger.balance(account).await?.available, max - 9);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='wallet.top_up.credited'",
    )
    .bind(small)
    .fetch_one(&pool)
    .await?;
    assert_eq!(audited, 1);

    // The first debit makes the larger credit fit the raw balance, but the
    // payout already has nine coins of capacity. A later debit frees that room.
    let mut registry = Registry::default();
    registry.register("wallet.top_up", Arc::new(delivery))?;
    for (debit, retries, attempts, state, available) in [
        (-21_i64, 11, 0, "pending", max - 30),
        (-9, 1, 1, "done", max - 9),
    ] {
        sqlx::query(adjustment)
            .bind(account)
            .bind(debit)
            .execute(&pool)
            .await?;
        for _ in 0..retries {
            sqlx::query(
                "UPDATE outbox SET run_after=now() WHERE kind='wallet.top_up' AND idempotency_key=$1",
            )
            .bind(large.to_string())
            .execute(&pool)
            .await?;
            assert_eq!(registry.batch(&restarted).await?, 1);
        }
        let row: (String, i32) = sqlx::query_as(
            "SELECT state,attempts FROM outbox WHERE kind='wallet.top_up' AND idempotency_key=$1",
        )
        .bind(large.to_string())
        .fetch_one(&pool)
        .await?;
        assert_eq!(row, (state.into(), attempts));
        assert_eq!(ledger.balance(account).await?.available, available);
    }
    for (lang, credited) in [
        ("en", "coins have been credited"),
        ("pl", "coiny zostały zaksięgowane"),
    ] {
        let checkout = format!("/{lang}/shop/test-checkout/{large}");
        let replay = app(true)
            .oneshot(browser_post(
                &checkout,
                &cookie,
                format!("_csrf={csrf}&action=pay"),
            )?)
            .await?;
        assert_eq!(replay.status(), StatusCode::SEE_OTHER);
        let location = replay.headers()["location"].to_str()?;
        let status = app(true).oneshot(get(location)?).await?;
        assert_eq!(status.status(), StatusCode::OK);
        let text = to_bytes(status.into_body(), 65536).await?;
        assert!(String::from_utf8_lossy(&text).contains(credited));
        let detail = app(true).oneshot(get(&checkout)?).await?;
        assert_eq!(detail.status(), StatusCode::OK);
        let text = to_bytes(detail.into_body(), 65536).await?;
        let text = String::from_utf8_lossy(&text);
        assert!(text.contains(credited));
        assert!(!text.contains("name=\"action\" value=\"pay\""));
        let history = app(false)
            .oneshot(get(&format!("/{lang}/shop/history"))?)
            .await?;
        assert_eq!(history.status(), StatusCode::OK);
        let text = to_bytes(history.into_body(), 65536).await?;
        assert!(
            String::from_utf8_lossy(&text).contains(&format!("data-wallet-operation=\"{large}\""))
        );
    }
    let effects: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM payment_events WHERE intent_id=$1),
                (SELECT count(*) FROM wallet_entries WHERE operation_id=$1),
                (SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='wallet.top_up.credited')",
    )
    .bind(large)
    .fetch_one(&pool)
    .await?;
    assert_eq!(effects, (1, 1, 1));
    assert_staff_topup_status(&pool, large, &cookie).await?;
    restarted.close().await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    Ok(())
}

async fn assert_staff_topup_status(pool: &PgPool, intent: Uuid, player_cookie: &str) -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use oteryn_admin::{
        commerce,
        web::{PanelConfig, PortalIdentity, StaffIdentity, StaffSession},
    };
    use oteryn_web::session::BrowserSession;
    use tower::ServiceExt;

    #[derive(Clone)]
    struct StaffMfaFixture;
    impl StaffSession for StaffMfaFixture {
        async fn resolve(&self, session: &BrowserSession) -> Option<StaffIdentity> {
            Some(StaffIdentity {
                account: session.account_id().await?,
                mfa_satisfied: true,
            })
        }
    }

    let staff: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,email_verified_at,password_hash,status,locale)
         VALUES('recovery-staff@example.invalid',now(),'unused','active','en') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('test_recovery_reader') RETURNING id")
            .fetch_one(pool)
            .await?;
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.access'),($1,'payments.reconcile')")
        .bind(role).execute(pool).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(staff)
        .bind(role)
        .execute(pool)
        .await?;
    let (staff_cookie, _) = browser_session(pool, staff).await?;
    let flags = commerce::Flags {
        enabled: true,
        payments: true,
        wallet: true,
        ..Default::default()
    };
    let app = commerce::router(
        pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        StaffMfaFixture,
        PortalIdentity::configured(pool.clone()),
        commerce::domain_effects(pool.clone(), flags, None),
        flags,
    );
    for (lang, job, done) in [
        ("en", "Wallet delivery job", "Completed"),
        ("pl", "Zadanie doładowania portfela", "Zakończono"),
    ] {
        for (cookie, expected) in [
            (staff_cookie.as_str(), StatusCode::OK),
            (player_cookie, StatusCode::FORBIDDEN),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(format!("/admin/commerce?intent={intent}"))
                        .header("host", "staff.test")
                        .header("accept-language", lang)
                        .header("cookie", cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), expected);
            if expected == StatusCode::OK {
                let html = to_bytes(response.into_body(), 200_000).await?;
                assert!(
                    String::from_utf8_lossy(&html)
                        .contains(&format!("<dt>{job}</dt><dd>{done}</dd>"))
                );
            }
        }
    }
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
