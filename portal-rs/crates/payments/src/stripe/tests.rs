use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use tower::ServiceExt;

use crate::{
    coin::{CoinOrder, CoinOrderRequest, OrderState},
    coin_store::{CoinError, CoinPurchases, TestCoinHost},
    provider_webhook::{PATH, sign, stripe_router},
};

use super::{transport::Reply, *};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const SECRET: &str = "whsec_checkout_signature_fixture";
const KEY: &str = "sk_live_checkout_transport_fixture";
const ORIGIN: &str = "https://oteryn.example";
const PACKAGE: &str = r#"[{"id":"01934f10-7c02-7001-805b-3b1122334402","title":"100 coins","coins":100,"price":{"minor_units":499,"currency":"PLN","exponent":2},"valid_for_seconds":120}]"#;

fn signature(secret: &str, timestamp: i64, body: &[u8]) -> TestResult<String> {
    Ok(format!(
        "t={timestamp},{}",
        sign(secret.as_bytes(), timestamp, body).ok_or("signature fixture")?
    ))
}

#[test]
fn stripe_signature_checks_raw_body_timestamp_and_header() -> TestResult {
    let timestamp = 1_800_000_000;
    let body = br#"{"sample":"body"}"#;
    let signed = signature(SECRET, timestamp, body)?;
    let test =
        |signature: &str, now| webhook::verify(SECRET.as_bytes(), body, signature.as_bytes(), now);
    test(&signed, timestamp)?;
    test(&signed, timestamp + 300)?;
    test(
        &format!(
            "t={timestamp},v1={},{}",
            "00".repeat(32),
            sign(SECRET.as_bytes(), timestamp, body).ok_or("signature")?
        ),
        timestamp,
    )?;
    assert!(matches!(
        test(&signed, timestamp + 301),
        Err(Error::BadSignature)
    ));
    assert!(matches!(
        test(&signed, timestamp - 301),
        Err(Error::BadSignature)
    ));
    assert!(test(&signature("whsec_wrong", timestamp, body)?, timestamp).is_err());
    assert!(webhook::verify(SECRET.as_bytes(), b"altered", signed.as_bytes(), timestamp).is_err());
    for invalid in [
        "".to_owned(),
        "t=0,v1=abc".to_owned(),
        format!("t={timestamp}"),
        format!("t={timestamp},{signed}"),
        format!("{signed},broken"),
        format!("{signed},v1=bad"),
    ] {
        assert!(
            matches!(test(&invalid, timestamp), Err(Error::BadSignature)),
            "{invalid}"
        );
    }
    Ok(())
}

#[derive(Default)]
struct Mock {
    requests: Mutex<Vec<Request<String>>>,
    timeouts: usize,
    refuse_refund: AtomicBool,
    sandbox: bool,
}

impl Transport for Mock {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            if request.uri().path().starts_with("/v1/refunds") {
                let readback = request.method() == "GET";
                let mut calls = self.requests.lock().map_err(|_| Error::Unavailable)?;
                calls.push(request);
                let submitted = calls
                    .iter()
                    .find(|call| call.uri().path() == "/v1/refunds")
                    .ok_or(Error::InvalidInput)?;
                let fields: BTreeMap<_, _> =
                    form_urlencoded::parse(submitted.body().as_bytes()).collect();
                let amount: i64 = fields
                    .get("amount")
                    .ok_or(Error::InvalidInput)?
                    .parse()
                    .map_err(|_| Error::InvalidInput)?;
                return serde_json::to_vec(&json!({
                    "id": "re_fixture", "status": if !readback {"pending"} else if self.refuse_refund.load(Ordering::Relaxed) {"failed"} else {"succeeded"},
                    "amount": amount, "currency":"pln", "payment_intent":fields.get("payment_intent"),
                })).map_err(|_| Error::Unavailable);
            }
            let operation = request
                .headers()
                .get("idempotency-key")
                .and_then(|header| header.to_str().ok())
                .ok_or(Error::InvalidInput)?
                .replace('-', "");
            let call = {
                let mut requests = self.requests.lock().map_err(|_| Error::Unavailable)?;
                requests.push(request);
                requests.len()
            };
            if call <= self.timeouts {
                return std::future::pending().await;
            }
            serde_json::to_vec(&json!({
                "id": format!("cs_{operation}"),
                "url": format!("https://checkout.stripe.com/c/pay/{operation}"),
                "livemode": !self.sandbox,
            }))
            .map_err(|_| Error::Unavailable)
        })
    }
}

fn provider(pool: PgPool, transport: Arc<dyn Transport>, sandbox: bool) -> StripeProvider {
    StripeProvider {
        pool,
        environment: if sandbox {
            "stripe:testing"
        } else {
            "stripe:production"
        }
        .into(),
        origin: ORIGIN.into(),
        live: !sandbox,
        merchant: None,
        key: KEY.into(),
        webhook_secret: SECRET.into(),
        transport,
    }
}

fn assert_checkout(request: &Request<String>, operation: Uuid, order: Uuid) {
    assert_eq!(request.method(), "POST");
    assert_eq!(request.uri(), "https://api.stripe.com/v1/checkout/sessions");
    assert_eq!(request.headers()["idempotency-key"], operation.to_string());
    assert_eq!(
        request.headers()["content-type"],
        "application/x-www-form-urlencoded"
    );
    assert_eq!(request.headers()["authorization"], format!("Bearer {KEY}"));
    assert!(request.headers()["authorization"].is_sensitive());
    let reference = order.to_string();
    let path = checkout_path(order);
    let fields = form_urlencoded::parse(request.body().as_bytes())
        .into_owned()
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        fields,
        BTreeMap::from([
            ("mode".into(), "payment".into()),
            ("payment_method_types[0]".into(), "card".into()),
            ("payment_method_types[1]".into(), "blik".into()),
            ("payment_method_types[2]".into(), "p24".into()),
            (
                "success_url".into(),
                format!("{ORIGIN}{path}?stripe_return=success")
            ),
            (
                "cancel_url".into(),
                format!("{ORIGIN}{path}?stripe_return=cancel")
            ),
            ("client_reference_id".into(), reference.clone()),
            ("metadata[purchase_id]".into(), reference.clone()),
            (
                "payment_intent_data[metadata][purchase_id]".into(),
                reference
            ),
            ("line_items[0][quantity]".into(), "1".into()),
            ("line_items[0][price_data][currency]".into(), "pln".into()),
            (
                "line_items[0][price_data][unit_amount]".into(),
                "499".into()
            ),
            (
                "line_items[0][price_data][product_data][name]".into(),
                "100 Oteryn coins".into()
            ),
        ])
    );
}

#[tokio::test]
async fn checkout_posts_only_the_expected_form_fields() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let mock = Arc::new(Mock::default());
    let provider = provider(pool, mock.clone(), false);
    let operation = Uuid::now_v7();
    let order = Uuid::now_v7();
    let amount = Amount {
        currency: "PLN".into(),
        minor_units: 499,
    };
    let session = provider
        .create_session(operation, order, &amount, 100)
        .await?;
    assert_eq!(session.id, format!("cs_{}", operation.simple()));
    let requests = mock.requests.lock().map_err(|_| "mock poisoned")?;
    assert_eq!(requests.len(), 1);
    assert_checkout(&requests[0], operation, order);
    Ok(())
}

#[tokio::test]
async fn stripe_configuration_is_off_until_every_input_is_valid() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let dir = std::env::temp_dir().join(format!("stripe-config-{}", Uuid::now_v7()));
    std::fs::create_dir(&dir)?;
    let key = dir.join("key");
    let webhook = dir.join("webhook");
    let mut vars = BTreeMap::from([
        ("OTERYN_ENV", "production".to_owned()),
        ("OTERYN_PUBLIC_ORIGIN", ORIGIN.to_owned()),
        ("PORTAL_COIN_PACKAGES", PACKAGE.to_owned()),
        ("OTERYN_STRIPE_SECRET_KEY_FILE", key.display().to_string()),
        (
            "OTERYN_STRIPE_WEBHOOK_SECRET_FILE",
            webhook.display().to_string(),
        ),
    ]);
    std::fs::write(&key, format!("{KEY}\n"))?;
    std::fs::write(&webhook, format!("{SECRET}\n"))?;
    for value in [None, Some("TRUE"), Some("false")] {
        if let Some(value) = value {
            vars.insert("OTERYN_STRIPE_ENABLED", value.into());
        }
        assert!(StripeProvider::configured(pool.clone(), |name| vars.get(name).cloned()).is_none());
    }
    vars.insert("OTERYN_STRIPE_ENABLED", "true".into());
    assert!(StripeProvider::configured(pool.clone(), |name| vars.get(name).cloned()).is_none());
    vars.insert(
        "OTERYN_STRIPE_MERCHANT_ACCOUNT",
        "acct_qualification".into(),
    );
    for flag in ["OTERYN_PAYMENTS_ENABLED", "OTERYN_COIN_MATURITY_ENABLED"] {
        for value in [None, Some("false"), Some("TRUE")] {
            if let Some(value) = value {
                vars.insert(flag, value.into());
            }
            let lookup = |name: &str| vars.get(name).cloned();
            assert!(
                StripeProvider::configured(pool.clone(), lookup).is_none(),
                "{flag}={value:?}"
            );
            assert!(crate::order_expiry::OrderExpiry::configured(pool.clone(), lookup).is_none());
            assert!(Reconciliation::configured(pool.clone(), lookup).is_none());
            let app = crate::coin_http::router(pool.clone(), None)
                .merge(crate::provider_webhook::router(None));
            let checkout = checkout_path(Uuid::now_v7());
            for (method, path) in [
                (
                    "GET",
                    "/api/v1/native-account/coin-purchases/catalogue".to_owned(),
                ),
                (
                    "POST",
                    "/api/v1/native-account/coin-purchases/orders".to_owned(),
                ),
                ("GET", format!("{checkout}?lang=en")),
                ("GET", format!("{checkout}?lang=pl")),
                ("POST", PATH.to_owned()),
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(path)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert!(!response.headers().contains_key("location"));
            }
        }
        vars.insert(flag, "true".into());
    }
    assert!(vars.remove("OTERYN_STRIPE_MERCHANT_ACCOUNT").is_some());
    assert!(StripeProvider::configured(pool.clone(), |name| vars.get(name).cloned()).is_none());
    vars.insert("OTERYN_STRIPE_MERCHANT_ACCOUNT", "acct_invalid/id".into());
    assert!(StripeProvider::configured(pool.clone(), |name| vars.get(name).cloned()).is_none());
    vars.insert("OTERYN_STRIPE_MERCHANT_ACCOUNT", MERCHANT.into());
    let (settings, stripe) =
        StripeProvider::configured(pool.clone(), |name| vars.get(name).cloned())
            .ok_or("valid Stripe settings")?;
    assert!(settings.enabled && stripe.live);
    assert_eq!(settings.environment, "stripe:production");
    assert!(!format!("{stripe:?}").contains(SECRET));
    assert!(!format!("{stripe:?}").contains(KEY));
    assert!(Reconciliation::configured(pool.clone(), |name| vars.get(name).cloned()).is_some());
    assert!(
        crate::order_expiry::OrderExpiry::configured(pool.clone(), |name| vars.get(name).cloned())
            .is_some()
    );
    vars.insert("OTERYN_STRIPE_ENABLED", "false".into());
    assert!(Reconciliation::configured(pool.clone(), |name| vars.get(name).cloned()).is_none());
    vars.insert("OTERYN_STRIPE_ENABLED", "true".into());
    std::fs::write(&key, "sk_test_wrong_mode_for_production_123")?;
    assert!(StripeProvider::configured(pool.clone(), |name| vars.get(name).cloned()).is_none());
    std::fs::write(&key, KEY)?;
    std::fs::remove_file(webhook)?;
    assert!(StripeProvider::configured(pool, |name| vars.get(name).cloned()).is_none());
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

struct Harness {
    admin: PgPool,
    schema: String,
    pool: PgPool,
    payer: Uuid,
    coins: Arc<CoinPurchases>,
    app: Router,
    mock: Arc<Mock>,
}

impl Harness {
    async fn new(timeouts: usize) -> TestResult<Self> {
        Self::in_mode(timeouts, false).await
    }

    async fn in_mode(timeouts: usize, sandbox: bool) -> TestResult<Self> {
        Self::in_mode_at(timeouts, sandbox, None).await
    }

    async fn in_mode_at(timeouts: usize, sandbox: bool, version: Option<i64>) -> TestResult<Self> {
        // Missing PostgreSQL is a test failure. These cases must execute.
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let admin = PgPool::connect(&url).await?;
        let schema = format!("stripe_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let search_path = schema.clone();
        let pool = PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(search_path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        if let Some(version) = version {
            oteryn_db::MIGRATOR.run_to(version, &pool).await?;
        } else {
            oteryn_db::migrate(&pool).await?;
        }
        let payer = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
                     VALUES ($1,$2,now(),'unused','active','en')",
        )
        .bind(payer)
        .bind(format!("{payer}@example.invalid"))
        .execute(&pool)
        .await?;
        let mock = Arc::new(Mock {
            timeouts,
            sandbox,
            ..Mock::default()
        });
        let provider = provider(pool.clone(), mock.clone(), sandbox);
        let coins = Arc::new(
            CoinPurchases::with_stripe(
                pool.clone(),
                CoinSettings {
                    enabled: true,
                    origin: ORIGIN.into(),
                    environment: provider.environment.clone(),
                    packages: parse_packages(PACKAGE).ok_or("package fixture")?,
                },
                provider.clone(),
                Arc::new(TestCoinHost(pool.clone())),
            )
            .with_test_maturity()
            .with_test_refunds("stripe:production"),
        );
        let app = stripe_router(coins.clone(), provider);
        Ok(Self {
            admin,
            schema,
            pool,
            payer,
            coins,
            app,
            mock,
        })
    }

    async fn close(self) -> TestResult {
        self.pool.close().await;
        sqlx::query(AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
        Ok(())
    }

    async fn new_order(&self) -> TestResult<CoinOrder> {
        let catalogue = self.coins.catalogue(self.payer, None).await?;
        assert_eq!(catalogue.sandbox, self.mock.sandbox);
        let package = catalogue.packages.first().ok_or("no package")?;
        let order = self
            .coins
            .create_order(
                self.payer,
                &CoinOrderRequest {
                    request_id: Uuid::now_v7(),
                    package_id: package.id,
                    quote_id: package.quote_id,
                    character_id: None,
                },
            )
            .await?;
        assert_eq!(order.sandbox, self.mock.sandbox);
        assert_eq!(
            order.checkout_url,
            Some(format!("{ORIGIN}{}", checkout_path(order.order_id)))
        );
        Ok(order)
    }

    async fn start(&self, order: &CoinOrder) -> TestResult {
        let checked = self.coins.checkout(self.payer, order.order_id).await?;
        assert_eq!(
            checked.checkout_url,
            Some(format!(
                "https://checkout.stripe.com/c/pay/{}",
                order.order_id.simple()
            ))
        );
        Ok(())
    }

    async fn deliver(&self, event: &Value, status: StatusCode) -> TestResult<Value> {
        let body = serde_json::to_vec(event)?;
        let response = self
            .app
            .clone()
            .oneshot(
                Request::post(PATH)
                    .header(
                        "stripe-signature",
                        signature(SECRET, webhook::now()?, &body)?,
                    )
                    .body(Body::from(body))?,
            )
            .await?;
        assert_eq!(response.status(), status, "{}", event["id"]);
        let body = to_bytes(response.into_body(), 8192).await?;
        Ok(if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body)?
        })
    }

    async fn assert_state(&self, order: &CoinOrder, state: OrderState, balance: i64) -> TestResult {
        let current = self.coins.order(self.payer, order.request_id).await?;
        assert_eq!(current.state, state);
        assert_eq!(self.coins.balance(self.payer).await?.total_coins, balance);
        Ok(())
    }
}

#[tokio::test]
async fn stripe_order_expiry_reads_back_already_expired_session() -> TestResult {
    #[derive(Default)]
    struct ExpiryMock(Mutex<Vec<Request<String>>>);

    impl Transport for ExpiryMock {
        fn send(&self, request: Request<String>) -> Reply<'_> {
            Box::pin(async move {
                let path = request.uri().path().to_owned();
                let method = request.method().clone();
                self.0.lock().map_err(|_| Error::Unavailable)?.push(request);
                if method == "POST" {
                    return Err(Error::Unavailable);
                }
                let id = path.rsplit('/').next().ok_or(Error::InvalidInput)?;
                serde_json::to_vec(&json!({
                    "id": id, "livemode": true, "status": "expired", "payment_status": "unpaid"
                }))
                .map_err(|_| Error::Unavailable)
            })
        }
    }

    let h = Harness::new(0).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    sqlx::query("UPDATE coin_purchase_orders SET created_at=now()-interval '25 hours' WHERE id=$1")
        .bind(order.order_id)
        .execute(&h.pool)
        .await?;
    let mock = Arc::new(ExpiryMock::default());
    let stripe = provider(h.pool.clone(), mock.clone(), false);
    let expiry = crate::order_expiry::OrderExpiry::with_stripe(
        h.pool.clone(),
        stripe.environment.clone(),
        stripe,
    );
    assert_eq!(expiry.run().await?, 1);
    let current = h.coins.order(h.payer, order.request_id).await?;
    assert_eq!(current.display_state(), "cancelled");
    assert_eq!(current.checkout_url, None);
    assert_eq!(expiry.run().await?, 0);
    {
        let calls = mock.0.lock().map_err(|_| "mock poisoned")?;
        let session = format!("cs_{}", order.order_id.simple());
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].method(), "POST");
        assert_eq!(
            calls[0].uri().path(),
            format!("/v1/checkout/sessions/{session}/expire")
        );
        assert_eq!(
            calls[0].headers()["idempotency-key"],
            format!("expire:{session}")
        );
        assert_eq!(calls[1].method(), "GET");
        assert_eq!(
            calls[1].uri().path(),
            format!("/v1/checkout/sessions/{session}")
        );
    }
    h.assert_state(&order, OrderState::Failed, 0).await?;
    h.close().await
}

fn event(id: &str, kind: &str, object: Value) -> Value {
    json!({"id": format!("evt_{id}"), "type": kind, "livemode": true, "data": {"object": object}})
}

fn pi(order: &CoinOrder) -> String {
    format!("pi_{}", order.order_id.simple())
}

fn session(order: &CoinOrder, id: &str, kind: &str, status: &str) -> Value {
    event(
        id,
        &format!("checkout.session.{kind}"),
        json!({
            "id": format!("cs_{}", order.order_id.simple()), "client_reference_id": order.order_id,
            "metadata": {"purchase_id": order.order_id},
        "amount_total": 499, "currency": "pln", "payment_status": status,
            "payment_intent": if kind == "expired" { None } else { Some(pi(order)) }
        }),
    )
}

fn dispute(order: &CoinOrder, id: &str, kind: &str, status: &str) -> Value {
    event(
        id,
        &format!("charge.dispute.{kind}"),
        json!({
            "id": format!("dp_{}", order.order_id.simple()), "payment_intent": pi(order),
            "amount": 499, "currency": "pln", "status": status
        }),
    )
}

#[tokio::test]
async fn postgres_checkout_webhooks_credit_mature_and_refuse_mismatches_and_replays() -> TestResult
{
    let h = Harness::new(0).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    assert!(matches!(
        h.coins
            .sandbox_complete(h.payer, order.order_id, true)
            .await,
        Err(CoinError::Forbidden)
    ));
    let completed = session(&order, "completed", "completed", "paid");
    for (id, field, value) in [
        ("amount_mismatch", "amount_total", json!(500)),
        ("currency_mismatch", "currency", json!("usd")),
    ] {
        let mut wrong = completed.clone();
        wrong["id"] = json!(format!("evt_{id}"));
        wrong["data"]["object"][field] = value;
        h.deliver(&wrong, StatusCode::UNPROCESSABLE_ENTITY).await?;
        h.assert_state(&order, OrderState::AwaitingPayment, 0)
            .await?;
        let audit: String =
            sqlx::query_scalar("SELECT after->>'reason' FROM audit_log WHERE target=$1")
                .bind(format!("evt_{id}"))
                .fetch_one(&h.pool)
                .await?;
        assert_eq!(audit, "binding_or_amount_mismatch");
    }
    let (first, second) = tokio::join!(
        h.deliver(&completed, StatusCode::OK),
        h.deliver(&completed, StatusCode::OK)
    );
    let (first, second) = (first?, second?);
    assert_eq!(first["outcome"], "applied");
    assert_eq!(second["outcome"], "applied");
    assert_ne!(first["replay"], second["replay"]);
    let mut collision = completed.clone();
    collision["data"]["object"]["amount_total"] = json!(500);
    h.deliver(&collision, StatusCode::CONFLICT).await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;
    let lot: (i64, String, bool, String) = sqlx::query_as(
        "SELECT remaining,method_code,sandbox,provider FROM wallet_purchase_lots WHERE purchase_id=$1"
    ).bind(order.order_id).fetch_one(&h.pool).await?;
    assert_eq!(lot, (100, "stripe:checkout".into(), false, "stripe".into()));
    let unsupported = event("unknown", "customer.updated", json!({"nested": true}));
    assert_eq!(
        h.deliver(&unsupported, StatusCode::OK).await?["outcome"],
        "ignored"
    );
    assert_eq!(
        h.deliver(&unsupported, StatusCode::OK).await?["replay"],
        true
    );
    h.close().await
}

#[tokio::test]
async fn postgres_async_checkout_failures_expiry_and_refunds() -> TestResult {
    let h = Harness::new(0).await?;
    for kind in ["async_payment_failed", "expired"] {
        let order = h.new_order().await?;
        h.start(&order).await?;
        let failed = session(&order, kind, kind, "unpaid");
        assert_eq!(
            h.deliver(&failed, StatusCode::OK).await?["outcome"],
            "applied"
        );
        h.assert_state(&order, OrderState::Failed, 0).await?;
    }
    let order = h.new_order().await?;
    h.start(&order).await?;
    let mut refund = event(
        "refund",
        "charge.refunded",
        json!({
            "payment_intent": pi(&order), "amount": 499, "amount_refunded": 499, "currency": "pln",
        }),
    );
    h.deliver(&refund, StatusCode::SERVICE_UNAVAILABLE).await?;
    let pending = session(&order, "unpaid", "completed", "unpaid");
    assert_eq!(
        h.deliver(&pending, StatusCode::OK).await?["outcome"],
        "ignored"
    );
    h.assert_state(&order, OrderState::AwaitingPayment, 0)
        .await?;
    let paid = session(&order, "async_paid", "async_payment_succeeded", "paid");
    assert_eq!(
        h.deliver(&paid, StatusCode::OK).await?["outcome"],
        "applied"
    );
    h.assert_state(&order, OrderState::Paid, 100).await?;
    let mut partial = refund.clone();
    partial["id"] = json!("evt_partial_refund");
    partial["data"]["object"]["amount_refunded"] = json!(250);
    h.deliver(&partial, StatusCode::UNPROCESSABLE_ENTITY)
        .await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;
    assert_eq!(
        h.deliver(&refund, StatusCode::OK).await?["outcome"],
        "applied"
    );
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    refund["id"] = json!("evt_second_full_refund");
    assert_eq!(
        h.deliver(&refund, StatusCode::OK).await?["outcome"],
        "ignored"
    );
    let outcome: (String, i64) =
        sqlx::query_as("SELECT kind,debited FROM coin_purchase_reversals WHERE order_id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(outcome, ("refund".into(), 100));
    h.close().await
}

#[tokio::test]
async fn player_checkout_dispatches_only_unspent_stripe_coins_once() -> TestResult {
    use axum::{Extension, middleware, routing::get};
    use oteryn_web::session::{BrowserSession, PrivilegeChange, SessionLayer};

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::new(0).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    h.deliver(
        &session(&order, "paid_refund_fixture", "completed", "paid"),
        StatusCode::OK,
    )
    .await?;
    let ledger = TestCoinHost(h.pool.clone()).ledger();
    ledger
        .adjust(Uuid::now_v7(), h.payer, -60, h.payer, "spent fixture coins")
        .await?;
    ledger
        .adjust(
            Uuid::now_v7(),
            h.payer,
            500,
            h.payer,
            "unrelated fixture coins",
        )
        .await?;

    let payer = h.payer;
    let session_fixture = Router::new()
        .route(
            "/fixture-session",
            get(
                move |Extension(session): Extension<BrowserSession>| async move {
                    oteryn_web::session::rotate(&session, PrivilegeChange::Login(payer))
                        .await
                        .map(|_| StatusCode::OK)
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
                },
            ),
        )
        .route_layer(middleware::from_fn_with_state(
            SessionLayer::new(h.pool.clone()),
            oteryn_web::session::middleware,
        ));
    let app = crate::coin_http::router(h.pool.clone(), Some(h.coins.clone()))
        .merge(session_fixture)
        .layer(Extension(oteryn_web::csrf::CsrfConfig {
            trusted_origins: vec![ORIGIN.into()],
            ..Default::default()
        }));
    let login = app
        .clone()
        .oneshot(Request::get("/fixture-session").body(Body::empty())?)
        .await?;
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = login.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("session cookie")?;
    let path = checkout_path(order.order_id);
    let page = app
        .clone()
        .oneshot(
            Request::get(&path)
                .header("cookie", cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(page.into_body(), 65536).await?.to_vec())?;
    let hidden = |key: &str| -> TestResult<&str> {
        let field = format!("name=\"{key}\" value=\"");
        Ok(html
            .split(&field)
            .nth(1)
            .and_then(|text| text.split('"').next())
            .ok_or("hidden checkout field")?)
    };
    let csrf = hidden("_csrf")?;
    let request_id = hidden("refund_request")?;
    let post = |coins, token: &str| {
        Request::post(&path)
            .header("host", "oteryn.example")
            .header("origin", ORIGIN)
            .header("cookie", cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={token}&action=refund&coins={coins}&refund_request={request_id}"
            )))
    };
    assert_eq!(
        app.clone().oneshot(post(40, "wrong")?).await?.status(),
        StatusCode::FORBIDDEN
    );
    let refused = app.clone().oneshot(post(41, csrf)?).await?;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let refusal = String::from_utf8(to_bytes(refused.into_body(), 4096).await?.to_vec())?;
    assert!(refusal.contains("exceeds the unspent coins from this purchase"));
    for _ in 0..2 {
        assert_eq!(
            app.clone().oneshot(post(40, csrf)?).await?.status(),
            StatusCode::SEE_OTHER
        );
    }
    let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(jobs.len(), 1);

    let stripe = provider(h.pool.clone(), h.mock.clone(), false);
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        stripe.environment.clone(),
        Some(stripe),
    );
    let notification = event(
        "voluntary",
        "charge.refunded",
        json!({
            "payment_intent":pi(&order), "amount":499, "amount_refunded":199, "currency":"pln"
        }),
    );
    h.deliver(&notification, StatusCode::SERVICE_UNAVAILABLE)
        .await?;
    dispatch.deliver(&jobs[0]).await?;
    dispatch.deliver(&jobs[0]).await?;
    assert_eq!(
        h.deliver(&notification, StatusCode::OK).await?["outcome"],
        "ignored"
    );
    assert_eq!(
        h.deliver(&notification, StatusCode::OK).await?["outcome"],
        "ignored"
    );

    let current = h.coins.order(h.payer, order.request_id).await?;
    assert_eq!(current.display_state(), "coin-refund-partial");
    h.assert_state(&order, OrderState::Paid, 500).await?;
    let debit: (Uuid, i64) = sqlx::query_as(
        "SELECT purchase_id,coins FROM wallet_lot_allocations WHERE operation_id=$1",
    )
    .bind(Uuid::parse_str(request_id)?)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(debit, (order.order_id, 40));
    {
        let calls = h.mock.requests.lock().map_err(|_| "mock poisoned")?;
        let refunds: Vec<_> = calls
            .iter()
            .filter(|call| call.uri().path() == "/v1/refunds")
            .collect();
        assert_eq!(refunds.len(), 1);
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.uri().path() == "/v1/refunds/re_fixture")
                .count(),
            1
        );
        assert_eq!(
            refunds[0].headers()["idempotency-key"],
            format!("refund:{}", order.order_id)
        );
        let form: BTreeMap<_, _> = form_urlencoded::parse(refunds[0].body().as_bytes())
            .into_owned()
            .collect();
        assert_eq!(form.get("amount").map(String::as_str), Some("199"));
        assert_eq!(form.get("payment_intent"), Some(&pi(&order)));
    }
    let dispute = event(
        "voluntary_dispute",
        "charge.dispute.created",
        json!({
            "id":"dp_voluntary", "payment_intent":pi(&order), "amount":300, "currency":"pln", "status":"needs_response"
        }),
    );
    assert_eq!(
        h.deliver(&dispute, StatusCode::OK).await?["outcome"],
        "applied"
    );
    h.assert_state(&order, OrderState::Chargeback, 440).await?;
    h.close().await
}

#[tokio::test]
async fn stripe_refusal_restores_the_refund_lot_once() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let h = Harness::new(0).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    h.deliver(
        &session(&order, "paid_decline_fixture", "completed", "paid"),
        StatusCode::OK,
    )
    .await?;
    let request = Uuid::now_v7();
    h.coins
        .refund_order(h.payer, order.order_id, request, 40)
        .await?;
    h.assert_state(&order, OrderState::Paid, 60).await?;
    let reserved: i64 =
        sqlx::query_scalar("SELECT amount FROM wallet_incoming_capacity WHERE id=$1")
            .bind(request)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(reserved, 40);
    h.mock.refuse_refund.store(true, Ordering::Relaxed);
    let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(jobs.len(), 1);
    let stripe = provider(h.pool.clone(), h.mock.clone(), false);
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        stripe.environment.clone(),
        Some(stripe),
    );
    dispatch.deliver(&jobs[0]).await?;
    dispatch.deliver(&jobs[0]).await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;
    let current = h.coins.order(h.payer, order.request_id).await?;
    assert_eq!(current.display_state(), "coin-refund-refused");
    let (remaining, reserved, audit): (i64, bool, i64) = sqlx::query_as(
        "SELECT remaining, EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$2),
                (SELECT count(*) FROM audit_log WHERE request_id=$2 AND action='coin_purchase.refund_refused')
         FROM wallet_purchase_lots WHERE purchase_id=$1",
    ).bind(order.order_id).bind(request).fetch_one(&h.pool).await?;
    assert_eq!((remaining, reserved, audit), (100, false, 1));
    h.close().await
}

#[tokio::test]
async fn postgres_dispute_creation_and_lost_closure_reverse_once_and_wins_are_audited() -> TestResult
{
    let h = Harness::new(0).await?;
    for (index, initial_kind, initial_status, final_status) in [
        (1, "created", "needs_response", Some("lost")),
        (2, "closed", "lost", None),
        (3, "created", "needs_response", Some("won")),
    ] {
        let order = h.new_order().await?;
        h.start(&order).await?;
        let paid = session(&order, &format!("paid{index}"), "completed", "paid");
        h.deliver(&paid, StatusCode::OK).await?;
        h.assert_state(&order, OrderState::Paid, 100).await?;
        let opened = dispute(
            &order,
            &format!("first{index}"),
            initial_kind,
            initial_status,
        );
        assert_eq!(
            h.deliver(&opened, StatusCode::OK).await?["outcome"],
            "applied"
        );
        h.assert_state(&order, OrderState::Chargeback, 0).await?;
        if let Some(status) = final_status {
            let closed = dispute(&order, &format!("close{index}"), "closed", status);
            assert_eq!(
                h.deliver(&closed, StatusCode::OK).await?["outcome"],
                "ignored"
            );
        }
        let reversal: (String, i64) =
            sqlx::query_as("SELECT kind,debited FROM coin_purchase_reversals WHERE order_id=$1")
                .bind(order.order_id)
                .fetch_one(&h.pool)
                .await?;
        assert_eq!(reversal, ("chargeback".into(), 100));
    }
    let reason: String =
        sqlx::query_scalar("SELECT after->>'reason' FROM audit_log WHERE target='evt_close3'")
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(reason, "dispute_won");
    let order = h.new_order().await?;
    h.start(&order).await?;
    h.deliver(
        &session(&order, "paid4", "completed", "paid"),
        StatusCode::OK,
    )
    .await?;
    h.deliver(
        &dispute(&order, "won_first", "closed", "won"),
        StatusCode::OK,
    )
    .await?;
    assert_eq!(
        h.deliver(
            &dispute(&order, "late_created", "created", "needs_response"),
            StatusCode::OK
        )
        .await?["outcome"],
        "ignored"
    );
    h.assert_state(&order, OrderState::Paid, 100).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_checkout_timeout_preserves_unknown_attempt_and_reuses_operation_key() -> TestResult
{
    let h = Harness::new(1).await?;
    let order = h.new_order().await?;
    assert!(matches!(
        h.coins.checkout(h.payer, order.order_id).await,
        Err(CoinError::Unavailable)
    ));
    h.assert_state(&order, OrderState::AwaitingPayment, 0)
        .await?;
    let unknown: (bool, bool) = sqlx::query_as(
        "SELECT s.session_id IS NULL,o.stripe_checkout_started_at IS NOT NULL FROM stripe_checkouts s
         JOIN coin_purchase_orders o ON o.id=s.order_id WHERE o.id=$1"
    ).bind(order.order_id).fetch_one(&h.pool).await?;
    assert_eq!(unknown, (true, true));
    h.start(&order).await?;
    h.start(&order).await?;
    {
        let requests = h.mock.requests.lock().map_err(|_| "mock poisoned")?;
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert_checkout(request, order.order_id, order.order_id);
        }
        assert_eq!(requests[0].body(), requests[1].body());
    }
    h.close().await
}

#[tokio::test]
async fn postgres_signed_expiry_reconciles_checkout_after_a_lost_response() -> TestResult {
    let h = Harness::new(1).await?;
    let order = h.new_order().await?;
    assert!(matches!(
        h.coins.checkout(h.payer, order.order_id).await,
        Err(CoinError::Unavailable)
    ));
    let expired = session(&order, "expired_unknown", "expired", "unpaid");
    assert_eq!(
        h.deliver(&expired, StatusCode::OK).await?["outcome"],
        "applied"
    );
    h.assert_state(&order, OrderState::Failed, 0).await?;
    let requests = h.mock.requests.lock().map_err(|_| "mock poisoned")?.len();
    assert_eq!(requests, 1);
    h.close().await
}

const MERCHANT: &str = "acct_qualification";

#[derive(Default)]
struct QualifiedRemote {
    sandbox: bool,
    merchant: Option<&'static str>,
    fail_first: Option<Timeout>,
    refund_conflict: bool,
    lose_refund_response: bool,
    refund_readback: bool,
    external_refunded: AtomicBool,
    external_refund_amount: Option<i64>,
    state: Mutex<RemoteState>,
}

#[derive(Clone, Copy)]
enum Timeout {
    BeforeCommit,
    AfterCommit,
}

#[derive(Default)]
struct RemoteState {
    refunds: Vec<(String, i64)>,
    successful_refund: Option<Value>,
    requests: Vec<(String, String)>,
    sessions: BTreeMap<String, Value>,
}

impl Transport for QualifiedRemote {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            let reply = match request.uri().path() {
                "/v1/account" => json!({"id": self.merchant.unwrap_or(MERCHANT)}),
                "/v1/refunds" if request.method() == "POST" => {
                    let form: BTreeMap<_, _> =
                        form_urlencoded::parse(request.body().as_bytes()).collect();
                    let amount: i64 = form
                        .get("amount")
                        .ok_or(Error::InvalidInput)?
                        .parse()
                        .map_err(|_| Error::InvalidInput)?;
                    let key = request
                        .headers()
                        .get("idempotency-key")
                        .and_then(|value| value.to_str().ok())
                        .ok_or(Error::InvalidInput)?
                        .to_owned();
                    let mut state = self.state.lock().map_err(|_| Error::Unavailable)?;
                    state.refunds.push((key, amount));
                    if self.refund_conflict {
                        return Err(Error::Unavailable);
                    }
                    let refund = json!({"id":"re_qualified","status":"succeeded","amount":amount,
                                       "currency":"pln","payment_intent":form.get("payment_intent")});
                    if self.lose_refund_response {
                        let mut refund = refund.clone();
                        refund["metadata"] =
                            json!({"oteryn_refund":form.get("metadata[oteryn_refund]")});
                        state.successful_refund = Some(refund);
                        return Err(Error::Unavailable);
                    }
                    refund
                }
                "/v1/refunds"
                    if request.method() == "GET"
                        && (self.refund_conflict
                            || self.lose_refund_response
                            || self.refund_readback) =>
                {
                    let query: BTreeMap<_, _> = form_urlencoded::parse(
                        request.uri().query().ok_or(Error::InvalidInput)?.as_bytes(),
                    )
                    .collect();
                    let charge = query.get("charge").ok_or(Error::InvalidInput)?;
                    let token = charge.strip_prefix("ch_").ok_or(Error::InvalidInput)?;
                    let mut rows = if self.external_refunded.load(Ordering::SeqCst) {
                        vec![json!({
                            "id":"re_external","status":"succeeded","amount":self.external_refund_amount.unwrap_or(499),
                            "currency":"pln",
                            "charge":charge,"payment_intent":format!("pi_{token}"),"metadata":{},
                        })]
                    } else {
                        Vec::new()
                    };
                    if self.external_refunded.load(Ordering::SeqCst)
                        && let Some(mut refund) = self
                            .state
                            .lock()
                            .map_err(|_| Error::Unavailable)?
                            .successful_refund
                            .clone()
                    {
                        refund["charge"] = json!(charge);
                        rows.push(refund);
                    }
                    json!({"data":rows,"has_more":false})
                }
                "/v1/checkout/sessions" if request.method() == "POST" => {
                    let key = request
                        .headers()
                        .get("idempotency-key")
                        .and_then(|value| value.to_str().ok())
                        .ok_or(Error::InvalidInput)?
                        .to_owned();
                    let order = Uuid::parse_str(&key).map_err(|_| Error::InvalidInput)?;
                    let mut state = self.state.lock().map_err(|_| Error::Unavailable)?;
                    state
                        .requests
                        .push((key.clone(), request.body().to_owned()));
                    let first = state.requests.len() == 1;
                    if first && matches!(self.fail_first, Some(Timeout::BeforeCommit)) {
                        return Err(Error::Unavailable);
                    }
                    let session = state.sessions.entry(key).or_insert_with(|| {
                        json!({
                            "id": format!("cs_{}", order.simple()),
                            "url": format!("https://checkout.stripe.com/c/pay/{}", order.simple()),
                            "livemode": !self.sandbox, "client_reference_id": order,
                            "payment_intent": format!("pi_{}", order.simple()),
                            "amount_total": 499, "currency": "pln",
                        })
                    });
                    if first && matches!(self.fail_first, Some(Timeout::AfterCommit)) {
                        return Err(Error::Unavailable);
                    }
                    session.clone()
                }
                "/v1/checkout/sessions" if request.method() == "GET" => {
                    let payment_intent = request.uri().query().ok_or(Error::InvalidInput)?;
                    let state = self.state.lock().map_err(|_| Error::Unavailable)?;
                    let sessions: Vec<_> = state
                        .sessions
                        .values()
                        .filter(|session| {
                            session["payment_intent"].as_str().is_some_and(|id| {
                                payment_intent == format!("payment_intent={id}&limit=2")
                            })
                        })
                        .collect();
                    json!({"data": sessions,"has_more":false})
                }
                _ => return Err(Error::InvalidInput),
            };
            serde_json::to_vec(&reply).map_err(|_| Error::Unavailable)
        })
    }
}

fn settings(provider: &StripeProvider) -> TestResult<CoinSettings> {
    Ok(CoinSettings {
        enabled: true,
        origin: ORIGIN.into(),
        environment: provider.environment.clone(),
        packages: parse_packages(PACKAGE).ok_or("package fixture")?,
    })
}

impl Harness {
    async fn qualified(remote: Arc<QualifiedRemote>) -> TestResult<(Self, StripeProvider)> {
        Self::qualified_at(remote, None).await
    }

    async fn qualified_at(
        remote: Arc<QualifiedRemote>,
        version: Option<i64>,
    ) -> TestResult<(Self, StripeProvider)> {
        let mut harness = Self::in_mode_at(0, remote.sandbox, version).await?;
        let mut provider = provider(harness.pool.clone(), harness.mock.clone(), remote.sandbox);
        provider.merchant = Some(MERCHANT.into());
        provider.transport = remote;
        harness.coins = harness.service(&provider)?;
        harness.app = stripe_router(harness.coins.clone(), provider.clone());
        Ok((harness, provider))
    }

    fn service(&self, provider: &StripeProvider) -> TestResult<Arc<CoinPurchases>> {
        Ok(Arc::new(
            CoinPurchases::with_stripe(
                self.pool.clone(),
                settings(provider)?,
                provider.clone(),
                Arc::new(settlement::Host(self.pool.clone())),
            )
            .with_test_maturity()
            .with_test_refunds(&provider.environment),
        ))
    }

    async fn run_recovery(&self, provider: &StripeProvider) -> TestResult {
        use oteryn_db::outbox::Cleanup;
        Recovery(webhook::Service {
            provider: provider.clone(),
            coins: self.service(provider)?,
        })
        .clean()
        .await?;
        Ok(())
    }

    async fn browser_cookie(&self) -> TestResult<String> {
        use sha2::{Digest, Sha256};

        let id = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        sqlx::query(
            "INSERT INTO web_sessions(id_hash, csrf_token, account_id, user_agent_summary, idle_expires_at, absolute_expires_at)
             VALUES($1, $2, $3, 'Stripe integration test', now()+interval '1 hour', now()+interval '1 hour')",
        )
        .bind(Sha256::digest(id.as_bytes()).to_vec())
        .bind(&id)
        .bind(self.payer)
        .execute(&self.pool)
        .await?;
        Ok(format!("{}={id}", oteryn_web::session::COOKIE_NAME))
    }

    async fn journal_status(&self, event_id: &str) -> TestResult<String> {
        Ok(sqlx::query_scalar(
            "SELECT outcome FROM stripe_verified_events WHERE merchant=$1 AND event_id=$2",
        )
        .bind(MERCHANT)
        .bind(event_id)
        .fetch_one(&self.pool)
        .await?)
    }
}

fn qualified_event(mut event: Value, timestamp: i64) -> Value {
    event["account"] = json!(MERCHANT);
    event["created"] = json!(timestamp);
    event
}

fn charge_capture(order: &CoinOrder, id: &str, timestamp: i64, method: Value) -> Value {
    qualified_event(
        event(
            id,
            "charge.succeeded",
            json!({
                "id": format!("ch_{}", order.order_id.simple()), "payment_intent": pi(order),
                "amount": 499, "amount_captured": 499, "currency": "pln",
                "captured": true, "status": "succeeded", "payment_method_details": method,
            }),
        ),
        timestamp,
    )
}

fn authenticated_card() -> Value {
    json!({"type":"card","card":{"country":"PL","three_d_secure":{"result":"authenticated"}}})
}

#[tokio::test]
async fn postgres_documented_stripe_capture_events_credit_hosted_checkout_once() -> TestResult {
    let setup = include_str!("../../../../docs/payments-stripe.md");
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    for (kind, balance) in [("charge.succeeded", 100), ("charge.captured", 200)] {
        assert!(
            setup
                .lines()
                .any(|line| line.trim() == format!("- `{kind}`"))
        );
        let id = kind.replace('.', "_");
        let order = h.new_order().await?;
        h.start(&order).await?;
        h.deliver(
            &qualified_event(
                session(&order, &format!("{id}_completion"), "completed", "paid"),
                webhook::now()?,
            ),
            StatusCode::ACCEPTED,
        )
        .await?;
        h.assert_state(&order, OrderState::AwaitingPayment, balance - 100)
            .await?;
        let mut capture = charge_capture(&order, &id, webhook::now()? - 1, authenticated_card());
        capture["type"] = json!(kind);
        let mut tampered = capture.clone();
        tampered["data"]["object"]["amount_captured"] = json!(1);
        h.deliver(&tampered, StatusCode::BAD_REQUEST).await?;
        assert_eq!(
            h.deliver(&capture, StatusCode::OK).await?["outcome"],
            "applied"
        );
        assert_eq!(h.deliver(&capture, StatusCode::OK).await?["replay"], true);
        h.run_recovery(&provider).await?;
        assert_eq!(
            h.journal_status(&format!("evt_{id}_completion")).await?,
            "ignored"
        );
        h.assert_state(&order, OrderState::Paid, balance).await?;
        assert_eq!(
            sqlx::query_as::<_, (i64, i64, i64)>(
                "SELECT (SELECT count(*) FROM invoices WHERE intent_id=$1),
                        (SELECT count(*) FROM wallet_purchase_lots WHERE purchase_id=$1),
                        (SELECT count(*) FROM wallet_entries WHERE operation_id=$1)",
            )
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?,
            (1, 1, 1)
        );
    }
    h.close().await
}

async fn fill_order_allowance(
    coins: &CoinPurchases,
    payer: Uuid,
) -> TestResult<(CoinOrder, CoinOrderRequest)> {
    use crate::coin_store::MAX_OUTSTANDING_QUOTES;

    let mut old = None;
    for _ in 0..MAX_OUTSTANDING_QUOTES {
        let quote = coins.catalogue(payer, None).await?.packages.remove(0);
        let request = CoinOrderRequest {
            request_id: Uuid::now_v7(),
            package_id: quote.id,
            quote_id: quote.quote_id,
            character_id: None,
        };
        old = Some((coins.create_order(payer, &request).await?, request));
    }
    old.ok_or_else(|| "no old order".into())
}

#[tokio::test]
async fn postgres_provider_cutover_scopes_allowances_and_keeps_old_orders_readable() -> TestResult {
    use crate::{TestProvider, coin_store::MAX_OUTSTANDING_QUOTES};

    let (h, _) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let sandbox = CoinPurchases::new(
        h.pool.clone(),
        CoinSettings {
            enabled: true,
            environment: "testing".into(),
            origin: ORIGIN.into(),
            packages: parse_packages(PACKAGE).ok_or("package fixture")?,
        },
        TestProvider::new(&[42; 32])?,
        Arc::new(TestCoinHost(h.pool.clone())),
    )
    .with_test_maturity();
    let (old, old_request) = fill_order_allowance(&sandbox, h.payer).await?;
    assert!(matches!(
        sandbox.catalogue(h.payer, None).await,
        Err(CoinError::Unavailable)
    ));
    let fresh = h.coins.catalogue(h.payer, None).await?;
    let stripe_quote = fresh.packages.first().ok_or("no Stripe quote")?;
    let stripe_request = CoinOrderRequest {
        request_id: Uuid::now_v7(),
        package_id: stripe_quote.id,
        quote_id: stripe_quote.quote_id,
        character_id: None,
    };
    assert_eq!(
        fresh
            .recent_orders
            .first()
            .ok_or("no old history")?
            .order_id,
        old.order_id
    );
    assert!(
        fresh
            .recent_orders
            .iter()
            .all(|order| order.checkout_url.is_none())
    );
    let browser_history = h.coins.browser_orders(h.payer).await?;
    assert!(
        browser_history
            .iter()
            .all(|order| order.checkout_url.is_none())
    );
    assert!(
        h.coins
            .order(h.payer, old.request_id)
            .await?
            .checkout_url
            .is_none()
    );
    assert!(
        h.coins
            .checkout_status(h.payer, old.order_id)
            .await?
            .checkout_url
            .is_none()
    );
    assert!(
        h.coins
            .create_order(h.payer, &old_request)
            .await?
            .checkout_url
            .is_none()
    );
    assert!(matches!(
        h.coins.checkout(h.payer, old.order_id).await,
        Err(CoinError::Unavailable)
    ));
    assert!(matches!(
        h.coins.checkout(Uuid::now_v7(), old.order_id).await,
        Err(CoinError::NotFound)
    ));

    let (left, right) = tokio::join!(
        h.coins.create_order(h.payer, &stripe_request),
        h.coins.create_order(h.payer, &stripe_request),
    );
    let order = left?;
    assert_eq!(order.order_id, right?.order_id);
    h.start(&order).await?;
    assert!(
        sandbox
            .order(h.payer, order.request_id)
            .await?
            .checkout_url
            .is_none()
    );
    assert!(
        sandbox
            .order(h.payer, old.request_id)
            .await?
            .checkout_url
            .is_some()
    );
    let cookie = h.browser_cookie().await?;
    let app = crate::coin_http::router(h.pool.clone(), Some(Arc::new(sandbox)));
    for lang in ["en", "pl"] {
        let page = app
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/panel/payments/coin-checkout"))
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let body = to_bytes(page.into_body(), 128 * 1024).await?;
        let body = std::str::from_utf8(&body)?;
        assert!(body.contains(&format!(
            "href=\"{}?lang={lang}\"",
            checkout_path(old.order_id)
        )));
        assert!(!body.contains(&format!(
            "href=\"{}?lang={lang}\"",
            checkout_path(order.order_id)
        )));
    }
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM coin_purchase_orders WHERE environment='testing' AND state='awaiting_payment'",
    )
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(rows, MAX_OUTSTANDING_QUOTES);
    h.close().await
}

#[tokio::test]
async fn postgres_stripe_merchant_cutover_keeps_allowances_separate() -> TestResult {
    let (h, mut provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let (old, old_request) = fill_order_allowance(&h.coins, h.payer).await?;
    provider.merchant = Some("acct_replacement".into());
    provider.transport = Arc::new(QualifiedRemote {
        merchant: Some("acct_replacement"),
        ..Default::default()
    });
    let replacement = h.service(&provider)?;
    let catalogue = replacement.catalogue(h.payer, None).await?;
    assert!(
        catalogue
            .recent_orders
            .iter()
            .all(|order| order.checkout_url.is_none())
    );
    assert!(
        replacement
            .create_order(h.payer, &old_request)
            .await?
            .checkout_url
            .is_none()
    );
    assert!(matches!(
        replacement.checkout(h.payer, old.order_id).await,
        Err(CoinError::Conflict)
    ));
    let quote = catalogue.packages.first().ok_or("no replacement quote")?;
    let order = replacement
        .create_order(
            h.payer,
            &CoinOrderRequest {
                request_id: Uuid::now_v7(),
                package_id: quote.id,
                quote_id: quote.quote_id,
                character_id: None,
            },
        )
        .await?;
    assert!(
        replacement
            .checkout(h.payer, order.order_id)
            .await?
            .checkout_url
            .is_some()
    );
    assert!(
        h.coins
            .order(h.payer, order.request_id)
            .await?
            .checkout_url
            .is_none()
    );
    assert!(
        h.coins
            .order(h.payer, old.request_id)
            .await?
            .checkout_url
            .is_some()
    );
    h.close().await
}

struct SlowCheckout(Arc<QualifiedRemote>);

impl Transport for SlowCheckout {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_secs(7)).await;
            self.0.send(request).await
        })
    }
}

#[tokio::test]
async fn postgres_stripe_worker_budgets_both_checkout_calls_and_binding() -> TestResult {
    let remote = Arc::new(QualifiedRemote {
        fail_first: Some(Timeout::AfterCommit),
        ..QualifiedRemote::default()
    });
    let (h, mut provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    assert!(matches!(
        h.coins.checkout(h.payer, order.order_id).await,
        Err(CoinError::Unavailable)
    ));
    provider.transport = Arc::new(SlowCheckout(remote.clone()));
    let (left, right) = tokio::join!(h.run_recovery(&provider), h.run_recovery(&provider));
    left?;
    right?;
    let binding: (String, String) = sqlx::query_as(
        "SELECT r.status,i.provider_reference FROM stripe_checkout_requests r
         JOIN payment_intents i ON i.id=r.request_key WHERE r.order_id=$1",
    )
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(
        binding,
        ("bound".into(), format!("cs_{}", order.order_id.simple()))
    );
    {
        let state = remote.state.lock().map_err(|_| "remote fixture lock")?;
        assert_eq!(state.requests.len(), 2);
        assert_eq!(state.requests[0], state.requests[1]);
        assert_eq!(state.sessions.len(), 1);
    }
    h.close().await
}

#[tokio::test]
async fn postgres_stripe_worker_budgets_both_payment_intent_discovery_calls() -> TestResult {
    let remote = Arc::new(QualifiedRemote::default());
    let (h, mut provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    let capture = charge_capture(
        &order,
        "slow_discovery",
        webhook::now()? - 1,
        authenticated_card(),
    );
    h.deliver(&capture, StatusCode::ACCEPTED).await?;
    provider.transport = Arc::new(SlowCheckout(remote));
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_slow_discovery").await?, "applied");
    h.assert_state(&order, OrderState::Paid, 100).await?;
    h.close().await
}

// Advance durable inbox clocks without sleeping through the review horizon.
async fn age_inbox(h: &Harness) -> TestResult {
    sqlx::query(
        "UPDATE stripe_verified_events SET received_at=clock_timestamp()-interval '8 days',
             retry_at=clock_timestamp()-interval '1 second' WHERE outcome IN ('pending','review')",
    )
    .execute(&h.pool)
    .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_stripe_reviewed_checkout_and_capture_resume_after_restore() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    let checkout = qualified_event(
        session(&order, "review_checkout", "async_payment_succeeded", "paid"),
        webhook::now()?,
    );
    let capture = charge_capture(
        &order,
        "review_capture",
        webhook::now()? - 1,
        authenticated_card(),
    );
    for event in [&checkout, &capture] {
        h.deliver(event, StatusCode::ACCEPTED).await?;
    }
    age_inbox(&h).await?;
    h.run_recovery(&provider).await?;
    h.run_recovery(&provider).await?;
    for id in ["evt_review_checkout", "evt_review_capture"] {
        assert_eq!(h.journal_status(id).await?, "review");
    }
    h.assert_state(&order, OrderState::AwaitingPayment, 0)
        .await?;

    h.start(&order).await?;
    let mut altered = capture.clone();
    altered["created"] = json!(capture["created"].as_i64().ok_or("capture timestamp")? - 1);
    h.deliver(&altered, StatusCode::CONFLICT).await?;
    h.deliver(&capture, StatusCode::ACCEPTED).await?;
    age_inbox(&h).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_review_checkout").await?, "review");
    h.assert_state(&order, OrderState::Processing, 0).await?;
    assert!(matches!(
        h.coins.reconcile(h.payer, order.request_id).await,
        Err(CoinError::Conflict)
    ));

    let (left, right) = tokio::join!(h.run_recovery(&provider), h.run_recovery(&provider));
    left?;
    right?;
    assert_eq!(h.journal_status("evt_review_capture").await?, "applied");
    h.assert_state(&order, OrderState::Paid, 100).await?;
    age_inbox(&h).await?;
    h.run_recovery(&provider).await?;
    for event in [&checkout, &capture] {
        assert_eq!(h.deliver(event, StatusCode::OK).await?["replay"], true);
    }
    let paid = h.coins.order(h.payer, order.request_id).await?;
    assert!(!paid.review_required && paid.receipt_id.is_some() && paid.checkout_url.is_none());
    let cookie = h.browser_cookie().await?;
    let app = crate::coin_http::router(h.pool.clone(), Some(h.coins.clone()));
    for (lang, label) in [("en", "Paid"), ("pl", "Opłacona")] {
        let page = app
            .clone()
            .oneshot(
                Request::get(format!(
                    "{}?lang={lang}&stripe_return=success",
                    checkout_path(order.order_id)
                ))
                .header("cookie", &cookie)
                .body(Body::empty())?,
            )
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let body = to_bytes(page.into_body(), 128 * 1024).await?;
        assert!(std::str::from_utf8(&body)?.contains(&format!("data-payment-state>{label}</dd>")));
    }
    h.assert_state(&order, OrderState::Paid, 100).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_stripe_retained_capture_releases_old_checkout_review() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    let checkout = qualified_event(
        session(&order, "old_checkout", "completed", "paid"),
        webhook::now()?,
    );
    h.deliver(&checkout, StatusCode::ACCEPTED).await?;
    age_inbox(&h).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_old_checkout").await?, "review");
    h.assert_state(&order, OrderState::Processing, 0).await?;

    // Restore the capture evidence an older worker could commit without credit
    // after seeing that Checkout had already moved the intent to succeeded.
    sqlx::query(
        "INSERT INTO stripe_capture_evidence(order_id, environment, merchant, capture_id,
             payment_intent, captured_at, method, market, authentication, minor_units, currency)
         SELECT r.order_id, r.environment, r.merchant, $2, s.payment_intent,
                clock_timestamp(), 'card', 'PL', '3ds_authenticated', r.minor_units, r.currency
         FROM stripe_checkout_requests r JOIN stripe_checkouts s USING (order_id)
         WHERE r.order_id=$1",
    )
    .bind(order.order_id)
    .bind(format!("ch_{}", order.order_id.simple()))
    .execute(&h.pool)
    .await?;
    age_inbox(&h).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_old_checkout").await?, "applied");
    assert_eq!(h.deliver(&checkout, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Paid, 100).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_stripe_reviewed_dispute_recovers_when_payment_intent_is_bound() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    let opened = qualified_event(
        event(
            "review_open",
            "charge.dispute.created",
            json!({
                "id": "dp_review_open", "charge": format!("ch_{}", order.order_id.simple()),
                "payment_intent": pi(&order), "amount": 499, "currency": "pln",
                "reason":"fraudulent", "status":"needs_response"
            }),
        ),
        webhook::now()?,
    );
    h.deliver(&opened, StatusCode::ACCEPTED).await?;
    age_inbox(&h).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_review_open").await?, "review");
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    age_inbox(&h).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_review_open").await?, "ignored");
    let status: String = sqlx::query_scalar(
        "SELECT status FROM stripe_dispute_revisions WHERE order_id=$1 AND event_id='evt_review_open'",
    )
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(status, "open");
    h.deliver(
        &charge_capture(
            &order,
            "capture_with_dispute",
            webhook::now()? - 1,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    h.assert_state(&order, OrderState::Processing, 0).await?;
    h.close().await
}

#[tokio::test]
async fn qualified_stripe_inbox_applies_expiry_and_reconciles_a_partial_refund() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let remote = Arc::new(QualifiedRemote::default());
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let expired = h.new_order().await?;
    h.start(&expired).await?;
    sqlx::query("UPDATE coin_purchase_orders SET created_at=now()-interval '24 hours' WHERE id=$1")
        .bind(expired.order_id)
        .execute(&h.pool)
        .await?;
    let expiry = qualified_event(
        session(&expired, "qualified_expiry", "expired", "unpaid"),
        webhook::now()?,
    );
    assert_eq!(
        h.deliver(&expiry, StatusCode::OK).await?["outcome"],
        "applied"
    );
    assert_eq!(h.deliver(&expiry, StatusCode::OK).await?["replay"], true);
    let cancelled = h.coins.order(h.payer, expired.request_id).await?;
    assert_eq!(cancelled.display_state(), "cancelled");
    assert_eq!(cancelled.checkout_url, None);

    let order = h.new_order().await?;
    h.start(&order).await?;
    let bind = qualified_event(
        session(&order, "bind_for_refund", "completed", "unpaid"),
        webhook::now()?,
    );
    h.deliver(&bind, StatusCode::OK).await?;
    h.deliver(
        &charge_capture(
            &order,
            "capture_for_refund",
            webhook::now()?,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;
    let refund = h
        .coins
        .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
        .await?;

    let notice = qualified_event(
        event(
            "qualified_partial",
            "charge.refunded",
            json!({
                "id":format!("ch_{}",order.order_id.simple()), "payment_intent":pi(&order),
                "amount":499, "amount_refunded":199, "currency":"pln",
            }),
        ),
        webhook::now()?,
    );
    assert_eq!(
        h.deliver(&notice, StatusCode::ACCEPTED).await?["outcome"],
        "pending"
    );
    assert_eq!(h.journal_status("evt_qualified_partial").await?, "pending");
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider.clone()),
    );
    let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(jobs.len(), 1);
    dispatch.deliver(&jobs[0]).await?;
    dispatch.deliver(&jobs[0]).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_qualified_partial").await?, "ignored");
    assert_eq!(h.deliver(&notice, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Paid, 60).await?;
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds,
        [(format!("refund:{}", refund.intent), 199)]
    );

    let mut loss = qualified_event(
        dispute(&order, "qualified_residual_loss", "closed", "lost"),
        webhook::now()?,
    );
    loss["data"]["object"]["charge"] = json!(format!("ch_{}", order.order_id.simple()));
    loss["data"]["object"]["reason"] = json!("fraudulent");
    loss["data"]["object"]["amount"] = json!(300);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(
        h.journal_status("evt_qualified_residual_loss").await?,
        "applied"
    );
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_stripe_recovery_replays_original_checkout_after_both_timeout_boundaries()
-> TestResult {
    for failure in [Timeout::BeforeCommit, Timeout::AfterCommit] {
        let remote = Arc::new(QualifiedRemote {
            fail_first: Some(failure),
            ..QualifiedRemote::default()
        });
        let (h, mut provider) = Harness::qualified(remote.clone()).await?;
        let order = h.new_order().await?;
        assert!(matches!(
            h.coins.checkout(h.payer, order.order_id).await,
            Err(CoinError::Unavailable)
        ));
        let persisted: (String, Uuid, String, i64, String) = sqlx::query_as(
            "SELECT merchant,request_key,status,minor_units,currency FROM stripe_checkout_requests
             WHERE order_id=$1",
        )
        .bind(order.order_id)
        .fetch_one(&h.pool)
        .await?;
        assert_eq!(
            persisted,
            (
                MERCHANT.into(),
                order.order_id,
                "pending".into(),
                499,
                "PLN".into()
            )
        );
        assert_eq!(
            remote
                .state
                .lock()
                .map_err(|_| "remote fixture lock")?
                .sessions
                .len(),
            usize::from(matches!(failure, Timeout::AfterCommit)),
        );
        provider.origin = "https://new-origin.example".into();
        let (left, right) = tokio::join!(h.run_recovery(&provider), h.run_recovery(&provider));
        left?;
        right?;
        h.start(&order).await?;
        let binding: (String, String, String) = sqlx::query_as(
            "SELECT r.status,s.session_id,i.provider_reference FROM stripe_checkout_requests r
             JOIN stripe_checkouts s USING(order_id) JOIN payment_intents i ON i.id=r.request_key
             WHERE r.order_id=$1",
        )
        .bind(order.order_id)
        .fetch_one(&h.pool)
        .await?;
        let reference = format!("cs_{}", order.order_id.simple());
        assert_eq!(binding, ("bound".into(), reference.clone(), reference));
        {
            let state = remote.state.lock().map_err(|_| "remote fixture lock")?;
            assert_eq!(state.sessions.len(), 1);
            assert_eq!(state.requests.len(), 2);
            assert_eq!(state.requests[0], state.requests[1]);
        }
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_stripe_early_capture_recovers_without_redelivery_and_binds_the_digest()
-> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    let captured_at = webhook::now()? - 10;
    let capture = charge_capture(&order, "early", captured_at, authenticated_card());
    assert_eq!(
        h.deliver(&capture, StatusCode::ACCEPTED).await?["outcome"],
        "pending"
    );
    assert_eq!(h.journal_status("evt_early").await?, "pending");
    h.assert_state(&order, OrderState::AwaitingPayment, 0)
        .await?;

    let mut conflicting = capture.clone();
    conflicting["created"] = json!(captured_at - 1);
    h.deliver(&conflicting, StatusCode::CONFLICT).await?;
    let mut wrong_merchant = capture.clone();
    wrong_merchant["account"] = json!("acct_other");
    h.deliver(&wrong_merchant, StatusCode::UNAUTHORIZED).await?;
    let mut bad_charge = capture.clone();
    bad_charge["id"] = json!("evt_bad_charge");
    bad_charge["data"]["object"]["amount_captured"] = json!(10);
    h.deliver(&bad_charge, StatusCode::BAD_REQUEST).await?;

    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_early").await?, "applied");
    h.assert_state(&order, OrderState::Paid, 100).await?;
    let record: (String, f64, f64, String, i16) = sqlx::query_as(
        "SELECT capture_id,extract(epoch FROM purchased_at)::float8,
                extract(epoch FROM matures_at)::float8,method_code,hold_days
         FROM wallet_purchase_lots WHERE purchase_id=$1",
    )
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(
        record,
        (
            format!("ch_{}", order.order_id.simple()),
            captured_at as f64,
            (captured_at + 30 * 86_400) as f64,
            "stripe:card:pl:3ds_authenticated".into(),
            30
        )
    );
    assert_eq!(h.deliver(&capture, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Paid, 100).await?;

    let second = h.new_order().await?;
    h.start(&second).await?;
    h.deliver(
        &qualified_event(
            session(&second, "paid_without_capture", "completed", "paid"),
            webhook::now()?,
        ),
        StatusCode::ACCEPTED,
    )
    .await?;
    h.assert_state(&second, OrderState::AwaitingPayment, 100)
        .await?;
    let unknown = charge_capture(
        &second,
        "unverified_method",
        webhook::now()?,
        json!({"type":"unknown"}),
    );
    h.deliver(&unknown, StatusCode::OK).await?;
    h.assert_state(&second, OrderState::Processing, 100).await?;
    let held: String = sqlx::query_scalar(
        "SELECT after->>'reason' FROM audit_log WHERE action='coin_purchase.payment_held' AND request_id=$1",
    ).bind(second.order_id).fetch_one(&h.pool).await?;
    assert_eq!(held, "purchase_capture_method_unverified");

    let third = h.new_order().await?;
    h.start(&third).await?;
    h.deliver(
        &qualified_event(
            session(&third, "missing_capture", "completed", "paid"),
            webhook::now()?,
        ),
        StatusCode::ACCEPTED,
    )
    .await?;
    sqlx::query(
        "UPDATE stripe_verified_events SET received_at=clock_timestamp()-interval '8 days'
         WHERE event_id='evt_missing_capture'",
    )
    .execute(&h.pool)
    .await?;
    // The first queued event now has evidence. The second needs review.
    h.run_recovery(&provider).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_missing_capture").await?, "review");
    h.assert_state(&third, OrderState::Processing, 100).await?;

    let refunded = qualified_event(
        event(
            "refund",
            "charge.refunded",
            json!({
                "id": format!("ch_{}", order.order_id.simple()), "payment_intent": pi(&order),
                "amount":499, "amount_refunded":499, "currency":"pln",
            }),
        ),
        webhook::now()?,
    );
    let mut unrelated_charge = refunded.clone();
    unrelated_charge["id"] = json!("evt_wrong_refund");
    unrelated_charge["data"]["object"]["id"] = json!("ch_wrong");
    h.deliver(&unrelated_charge, StatusCode::UNPROCESSABLE_ENTITY)
        .await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;
    assert_eq!(
        h.deliver(&refunded, StatusCode::OK).await?["outcome"],
        "applied"
    );
    assert_eq!(h.deliver(&refunded, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_stripe_review_fences_wrong_merchant_and_dead_inbox_entries() -> TestResult {
    let remote = Arc::new(QualifiedRemote {
        merchant: Some("acct_wrong"),
        ..QualifiedRemote::default()
    });
    let (mut h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    assert!(matches!(
        h.coins.checkout(h.payer, order.order_id).await,
        Err(CoinError::Unavailable)
    ));
    let state: String =
        sqlx::query_scalar("SELECT status FROM stripe_checkout_requests WHERE order_id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(state, "review");
    assert!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .requests
            .is_empty()
    );

    let expired = qualified_event(
        session(&order, "unresolved", "expired", "unpaid"),
        webhook::now()?,
    );
    h.deliver(&expired, StatusCode::ACCEPTED).await?;
    sqlx::query(
        "UPDATE stripe_verified_events SET received_at=clock_timestamp()-interval '8 days'",
    )
    .execute(&h.pool)
    .await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_unresolved").await?, "review");
    let review: Vec<String> = sqlx::query_scalar(
        "SELECT after->>'reason' FROM audit_log WHERE action='stripe.payment_review' ORDER BY id",
    )
    .fetch_all(&h.pool)
    .await?;
    assert_eq!(review, ["merchant_mismatch", "unresolved_event"]);
    h.assert_state(&order, OrderState::Processing, 0).await?;
    let public = h.coins.order(h.payer, order.request_id).await?;
    assert!(public.review_required);
    assert_eq!(public.code, crate::coin::REVIEW_CODE);
    assert_eq!(public.checkout_url, None);
    let mut recovered_config = provider.clone();
    recovered_config.transport = Arc::new(QualifiedRemote::default());
    let other = h.new_order().await?;
    let existing = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
         VALUES($1,$2,'stripe',$3,499,'PLN','pending')",
    ).bind(existing).bind(h.payer).bind(format!("cs_{}", other.order_id.simple()))
        .execute(&h.pool).await?;
    let service = h.service(&recovered_config)?;
    assert!(matches!(
        service.checkout(h.payer, other.order_id).await,
        Err(CoinError::Unavailable)
    ));
    let refused: (String, bool) = sqlx::query_as(
        "SELECT r.status,s.session_id IS NULL FROM stripe_checkout_requests r
         JOIN stripe_checkouts s USING(order_id) WHERE r.order_id=$1",
    )
    .bind(other.order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(refused, ("review".into(), true));
    let bound: Uuid =
        sqlx::query_scalar("SELECT id FROM payment_intents WHERE provider_reference=$1")
            .bind(format!("cs_{}", other.order_id.simple()))
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(bound, existing);

    let mut alternate = provider;
    alternate.merchant = Some("acct_alternate".into());
    h.app = stripe_router(h.service(&alternate)?, alternate);
    let mut same_id = qualified_event(
        event("unresolved", "customer.updated", json!({})),
        webhook::now()?,
    );
    same_id["account"] = json!("acct_alternate");
    assert_eq!(
        h.deliver(&same_id, StatusCode::OK).await?["outcome"],
        "ignored"
    );
    let scopes: Vec<(String, String)> = sqlx::query_as(
        "SELECT merchant,outcome FROM stripe_verified_events WHERE event_id='evt_unresolved' ORDER BY merchant",
    ).fetch_all(&h.pool).await?;
    assert_eq!(
        scopes,
        [
            ("acct_alternate".into(), "ignored".into()),
            (MERCHANT.into(), "review".into())
        ]
    );
    h.close().await
}

#[tokio::test]
async fn postgres_stripe_dispute_history_rechecks_quote_time_trust_under_the_wallet_lock()
-> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    sqlx::query("UPDATE accounts SET created_at=clock_timestamp()-interval '100 days' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    sqlx::query(
        "INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,'fixture',true)",
    )
    .bind(h.payer)
    .execute(&h.pool)
    .await?;

    // Existing matured purchases qualify even when their remaining quantity is zero.
    use crate::coin_store::CoinHost;
    let host = settlement::Host(h.pool.clone());
    for _ in 0..3 {
        let key = Uuid::now_v7();
        let mut tx = h.pool.begin().await?;
        host.credit_in(&mut tx, key, h.payer, 1).await?;
        sqlx::query(
            "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
             VALUES($1,$2,'fixture',$3,499,'PLN','succeeded')",
        ).bind(key).bind(h.payer).bind(key.to_string()).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO wallet_purchase_lots(purchase_id,account_id,credit_operation_id,provider,capture_id,
                 method_code,sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
             VALUES($1,$2,$1,'fixture',$3,'fixture:card',false,transaction_timestamp()-interval '31 days',
                 transaction_timestamp()-interval '1 day',30,'fixture',1,0)",
        ).bind(key).bind(h.payer).bind(key.to_string()).execute(&mut *tx).await?;
        tx.commit().await?;
    }

    let initial = h.new_order().await?;
    let next = h.new_order().await?;
    let captured_at = webhook::now()?;
    for (order, name, hold_days, balance) in [
        (&initial, "initial", 0, 103),
        (&next, "after_dispute", 30, 203),
    ] {
        h.start(order).await?;
        let trusted_snapshot: bool = sqlx::query_scalar(
            "SELECT (q.maturity_policy->>'trusted_at_quote')::bool
             FROM coin_purchase_quotes q JOIN coin_purchase_orders o ON o.quote_id=q.id
             WHERE o.id=$1",
        )
        .bind(order.order_id)
        .fetch_one(&h.pool)
        .await?;
        assert!(trusted_snapshot);
        // Model the approved method snapshot without changing process-global flags.
        sqlx::query(
            "UPDATE coin_purchase_quotes q
             SET maturity_policy=jsonb_set(q.maturity_policy,'{trust_methods}',$2)
             FROM coin_purchase_orders o WHERE o.quote_id=q.id AND o.id=$1",
        )
        .bind(order.order_id)
        .bind(json!(["stripe:card:pl:3ds_authenticated"]))
        .execute(&h.pool)
        .await?;
        h.deliver(
            &qualified_event(session(order, name, "completed", "paid"), captured_at),
            StatusCode::ACCEPTED,
        )
        .await?;
        h.deliver(
            &charge_capture(
                order,
                &format!("charge_{name}"),
                captured_at,
                authenticated_card(),
            ),
            StatusCode::OK,
        )
        .await?;
        h.assert_state(order, OrderState::Paid, balance).await?;
        let actual: i16 =
            sqlx::query_scalar("SELECT hold_days FROM wallet_purchase_lots WHERE purchase_id=$1")
                .bind(order.order_id)
                .fetch_one(&h.pool)
                .await?;
        assert_eq!(actual, hold_days);

        if hold_days == 0 {
            for (name, kind, status, timestamp) in [
                ("opened", "created", "needs_response", captured_at),
                ("won", "closed", "won", captured_at + 1),
            ] {
                let mut signed = qualified_event(dispute(order, name, kind, status), timestamp);
                signed["data"]["object"]["charge"] =
                    json!(format!("ch_{}", order.order_id.simple()));
                signed["data"]["object"]["reason"] = json!("fraudulent");
                h.deliver(&signed, StatusCode::OK).await?;
                assert_eq!(h.deliver(&signed, StatusCode::OK).await?["replay"], true);
                let mut db = h.pool.acquire().await?;
                let now = time::OffsetDateTime::now_utc();
                assert!(!oteryn_wallet::purchase_trust_in(&mut db, h.payer, now, 90, 3).await?);
                h.assert_state(order, OrderState::Paid, balance).await?;
            }
        }
    }

    let revisions: Vec<String> =
        sqlx::query_scalar("SELECT status FROM stripe_dispute_revisions ORDER BY provider_time")
            .fetch_all(&h.pool)
            .await?;
    assert_eq!(revisions, ["open", "won"]);
    let mut loss = qualified_event(dispute(&next, "loss", "closed", "lost"), captured_at + 1);
    loss["data"]["object"]["charge"] = json!(format!("ch_{}", next.order_id.simple()));
    loss["data"]["object"]["reason"] = json!("fraudulent");
    assert_eq!(
        h.deliver(&loss, StatusCode::ACCEPTED).await?["outcome"],
        "pending"
    );
    // Run the real job for any previously pending checkout notifications too.
    for _ in 0..3 {
        h.run_recovery(&provider).await?;
    }
    assert_eq!(h.journal_status("evt_loss").await?, "applied");
    h.assert_state(&next, OrderState::Chargeback, 103).await?;
    assert_eq!(h.deliver(&loss, StatusCode::OK).await?["replay"], true);
    h.assert_state(&next, OrderState::Chargeback, 103).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_capture_reverses_only_incremental_coins() -> TestResult {
    let h = Harness::in_mode(0, true).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    let mut paid = session(&order, "paid", "completed", "paid");
    paid["livemode"] = json!(false);
    h.deliver(&paid, StatusCode::OK).await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;

    let charge = format!("ch_{}", order.order_id.simple());
    let refund = |id, total| {
        let mut event = event(
            id,
            "charge.refunded",
            json!({
                "id": charge, "payment_intent": pi(&order), "amount": 499,
                "amount_refunded": total, "currency": "pln"
            }),
        );
        event["livemode"] = json!(false);
        event
    };
    let first = refund("first_partial", 125);
    h.deliver(&first, StatusCode::OK).await?;
    h.assert_state(&order, OrderState::Paid, 75).await?;
    assert_eq!(h.deliver(&first, StatusCode::OK).await?["replay"], true);
    assert_eq!(
        h.deliver(&refund("stale", 120), StatusCode::OK).await?["outcome"],
        "ignored"
    );
    h.deliver(&refund("second_partial", 250), StatusCode::OK)
        .await?;
    h.assert_state(&order, OrderState::Paid, 50).await?;
    h.deliver(&refund("too_large", 500), StatusCode::UNPROCESSABLE_ENTITY)
        .await?;
    let mut wrong_capture = refund("wrong_capture", 300);
    wrong_capture["data"]["object"]["id"] = json!("ch_wrong");
    h.deliver(&wrong_capture, StatusCode::UNPROCESSABLE_ENTITY)
        .await?;
    h.assert_state(&order, OrderState::Paid, 50).await?;

    let dispute_event = |id, kind, status| {
        let mut event = dispute(&order, id, kind, status);
        event["livemode"] = json!(false);
        event["data"]["object"]["charge"] = json!(charge);
        event["data"]["object"]["balance_transactions"] = json!([{"amount":-499,"fee":200}]);
        event
    };
    h.deliver(
        &dispute_event("open", "created", "needs_response"),
        StatusCode::OK,
    )
    .await?;
    h.assert_state(&order, OrderState::Paid, 50).await?;
    h.deliver(&dispute_event("lost", "closed", "lost"), StatusCode::OK)
        .await?;
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    h.deliver(&refund("whole_refund", 499), StatusCode::OK)
        .await?;
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    let deltas: Vec<(String, i64)> = sqlx::query_as(
        "SELECT event_id,coins FROM coin_capture_reversals WHERE order_id=$1 ORDER BY created_at",
    )
    .bind(order.order_id)
    .fetch_all(&h.pool)
    .await?;
    assert_eq!(
        deltas,
        [
            ("evt_first_partial".into(), 25),
            ("evt_second_partial".into(), 25),
            ("evt_open".into(), 0),
            ("evt_lost".into(), 50),
            ("evt_whole_refund".into(), 0)
        ]
    );
    h.close().await
}

#[tokio::test]
async fn postgres_partial_dispute_requires_distinct_debit_evidence() -> TestResult {
    let h = Harness::in_mode(0, true).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    let mut paid = session(&order, "paid", "completed", "paid");
    paid["livemode"] = json!(false);
    h.deliver(&paid, StatusCode::OK).await?;
    let charge = format!("ch_{}", order.order_id.simple());
    let mut partial = event(
        "partial",
        "charge.refunded",
        json!({
            "id": charge, "payment_intent": pi(&order), "amount": 499,
            "amount_refunded": 125, "currency": "pln",
        }),
    );
    partial["livemode"] = json!(false);
    h.deliver(&partial, StatusCode::OK).await?;
    let mut lost = dispute(&order, "missing_proof", "closed", "lost");
    lost["livemode"] = json!(false);
    lost["data"]["object"]["charge"] = json!(charge);
    lost["data"]["object"]["amount"] = json!(100);
    h.deliver(&lost, StatusCode::SERVICE_UNAVAILABLE).await?;
    h.assert_state(&order, OrderState::Paid, 75).await?;

    let mut conflicting = lost.clone();
    conflicting["id"] = json!("evt_conflicting");
    conflicting["data"]["object"]["status"] = json!("won");
    h.deliver(&conflicting, StatusCode::UNPROCESSABLE_ENTITY)
        .await?;

    let mut proven = lost.clone();
    proven["id"] = json!("evt_proven");
    proven["data"]["object"]["balance_transactions"] = json!([{
        "id":"txn_dispute","currency":"pln","reporting_category":"dispute",
        "amount":-100,"fee":75,"net":-175
    }]);
    h.deliver(&proven, StatusCode::OK).await?;
    // Confirmed distinct principal is 225 / 499 of the 100-coin credit.
    h.assert_state(&order, OrderState::Paid, 55).await?;
    assert_eq!(
        h.deliver(&lost, StatusCode::OK).await?["outcome"],
        "ignored"
    );
    partial["id"] = json!("evt_full");
    partial["data"]["object"]["amount_refunded"] = json!(499);
    h.deliver(&partial, StatusCode::OK).await?;
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_won_sandbox_dispute_closes_without_reversal() -> TestResult {
    let h = Harness::in_mode(0, true).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    let mut paid = session(&order, "paid", "completed", "paid");
    paid["livemode"] = json!(false);
    h.deliver(&paid, StatusCode::OK).await?;
    // Seed one historical mature capture so the dispute is the only
    // changing input to the Wallet trust decision.
    let historical = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,'fixture',true)",
    )
    .bind(h.payer)
    .execute(&h.pool)
    .await?;
    sqlx::query(
        "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
         VALUES($1,$2,'fixture','historical-trust-capture',499,'PLN','succeeded')",
    ).bind(historical).bind(h.payer).execute(&h.pool).await?;
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'top_up',$2,100)",
    )
    .bind(historical)
    .bind(h.payer)
    .execute(&h.pool)
    .await?;
    sqlx::query(
        "INSERT INTO wallet_purchase_lots(purchase_id,account_id,credit_operation_id,provider,
             capture_id,method_code,sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
         SELECT $1,$2,$1,'fixture','historical-trust-capture','stripe:checkout',false,
                $3,$3,0,'fixture',100,0",
    ).bind(historical).bind(h.payer).bind(time::OffsetDateTime::now_utc()).execute(&h.pool).await?;
    let trusted = async || -> TestResult<bool> {
        let mut db = h.pool.acquire().await?;
        Ok(oteryn_wallet::purchase_trust_in(
            &mut db,
            h.payer,
            time::OffsetDateTime::now_utc(),
            0,
            1,
        )
        .await?)
    };
    assert!(trusted().await?);
    let charge = format!("ch_{}", order.order_id.simple());
    for (id, kind, status, expected) in [
        ("opened", "created", "needs_response", "applied"),
        ("won", "closed", "won", "applied"),
        ("stale_open", "created", "needs_response", "ignored"),
    ] {
        let mut event = dispute(&order, id, kind, status);
        event["livemode"] = json!(false);
        event["data"]["object"]["charge"] = json!(charge);
        event["data"]["object"]["amount"] = json!(100);
        assert_eq!(
            h.deliver(&event, StatusCode::OK).await?["outcome"],
            expected
        );
        assert_eq!(trusted().await?, id != "opened");
        h.assert_state(&order, OrderState::Paid, 100).await?;
    }
    let events: Vec<(String, i64)> = sqlx::query_as(
        "SELECT phase,coins FROM coin_capture_reversals WHERE order_id=$1 ORDER BY created_at",
    )
    .bind(order.order_id)
    .fetch_all(&h.pool)
    .await?;
    assert_eq!(events, [("open".into(), 0), ("won".into(), 0)]);
    h.close().await
}

#[tokio::test]
async fn postgres_qualified_sandbox_inbox_recovers_partial_reversals() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote {
        sandbox: true,
        ..Default::default()
    }))
    .await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    let timestamp = webhook::now()?;
    let sandbox = |mut event: Value| {
        event["livemode"] = json!(false);
        qualified_event(event, timestamp)
    };
    let paid = sandbox(session(&order, "qualified_paid", "completed", "paid"));
    h.deliver(&paid, StatusCode::ACCEPTED).await?;
    h.deliver(
        &sandbox(charge_capture(
            &order,
            "qualified_capture",
            timestamp,
            authenticated_card(),
        )),
        StatusCode::OK,
    )
    .await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;

    let charge = format!("ch_{}", order.order_id.simple());
    let mut refund = sandbox(event(
        "qualified_partial",
        "charge.refunded",
        json!({
            "id": charge, "payment_intent": pi(&order), "amount": 499,
            "amount_refunded": 125, "currency": "pln",
        }),
    ));
    h.deliver(&refund, StatusCode::OK).await?;
    assert_eq!(h.deliver(&refund, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Paid, 75).await?;
    let mut mismatched = refund.clone();
    mismatched["id"] = json!("evt_wrong_qualified_capture");
    mismatched["data"]["object"]["id"] = json!("ch_mismatch");
    h.deliver(&mismatched, StatusCode::UNPROCESSABLE_ENTITY)
        .await?;

    let mut lost = sandbox(dispute(&order, "qualified_unproven", "closed", "lost"));
    lost["data"]["object"]["charge"] = json!(charge);
    lost["data"]["object"]["reason"] = json!("fraudulent");
    lost["data"]["object"]["amount"] = json!(100);
    h.deliver(&lost, StatusCode::ACCEPTED).await?;
    h.deliver(&lost, StatusCode::ACCEPTED).await?;
    h.assert_state(&order, OrderState::Paid, 75).await?;
    let mut tx = h.pool.begin().await?;
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(h.payer)
        .execute(&mut *tx)
        .await?;
    assert!(matches!(
        oteryn_wallet::check_payer_in(&mut tx, h.payer).await,
        Err(oteryn_wallet::Error::Refused(
            oteryn_wallet::Refusal::PurchaseEvidenceRequired
        ))
    ));
    tx.commit().await?;

    let mut proven = lost.clone();
    proven["id"] = json!("evt_qualified_proven");
    proven["data"]["object"]["balance_transactions"] = json!([{
        "id":"txn_qualified_dispute", "currency":"pln", "reporting_category":"dispute",
        "amount":-100, "fee":75, "net":-175,
    }]);
    h.deliver(&proven, StatusCode::ACCEPTED).await?;
    // Drain the early checkout notification and both dispute revisions.
    for _ in 0..3 {
        h.run_recovery(&provider).await?;
    }
    assert_eq!(h.journal_status("evt_qualified_proven").await?, "applied");
    h.assert_state(&order, OrderState::Paid, 55).await?;
    assert_eq!(
        h.deliver(&lost, StatusCode::OK).await?["outcome"],
        "ignored"
    );

    refund["id"] = json!("evt_qualified_full");
    refund["data"]["object"]["amount_refunded"] = json!(499);
    h.deliver(&refund, StatusCode::OK).await?;
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    let deltas: Vec<i64> = sqlx::query_scalar(
        "SELECT coins FROM coin_capture_reversals WHERE order_id=$1 ORDER BY created_at",
    )
    .bind(order.order_id)
    .fetch_all(&h.pool)
    .await?;
    assert_eq!(deltas, [25, 20, 55]);
    h.close().await
}

#[tokio::test]
async fn postgres_qualified_cumulative_reversal_excludes_the_voluntary_refund() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote {
        sandbox: true,
        ..Default::default()
    }))
    .await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    let timestamp = webhook::now()?;
    let sandbox = |mut event: Value| {
        event["livemode"] = json!(false);
        qualified_event(event, timestamp)
    };
    h.deliver(
        &sandbox(session(&order, "mixed_bind", "completed", "unpaid")),
        StatusCode::OK,
    )
    .await?;
    h.deliver(
        &sandbox(charge_capture(
            &order,
            "mixed_capture",
            timestamp,
            authenticated_card(),
        )),
        StatusCode::OK,
    )
    .await?;
    let charge = format!("ch_{}", order.order_id.simple());
    let notice = |id, cumulative| {
        sandbox(event(
            id,
            "charge.refunded",
            json!({"id":charge,"payment_intent":pi(&order),"amount":499,
                   "amount_refunded":cumulative,"currency":"pln"}),
        ))
    };
    h.deliver(&notice("mixed_external", 125), StatusCode::OK)
        .await?;
    h.assert_state(&order, OrderState::Paid, 75).await?;
    assert!(matches!(
        h.coins
            .refund_order(h.payer, order.order_id, Uuid::now_v7(), 76)
            .await,
        Err(crate::refund_policy::Refusal::ExceedsUnspent { available: 75 })
    ));
    let refund = h
        .coins
        .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
        .await?;
    assert_eq!(refund.amount.minor_units, 199);
    let voluntary = notice("mixed_voluntary", 324);
    h.deliver(&voluntary, StatusCode::ACCEPTED).await?;
    let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(jobs.len(), 1);
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider.clone()),
    );
    dispatch.deliver(&jobs[0]).await?;
    dispatch.deliver(&jobs[0]).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_mixed_voluntary").await?, "ignored");
    h.assert_state(&order, OrderState::Paid, 35).await?;

    let next = notice("mixed_next_external", 374);
    assert_eq!(
        h.deliver(&next, StatusCode::OK).await?["outcome"],
        "applied"
    );
    assert_eq!(h.deliver(&next, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Paid, 25).await?;
    let mut lost = sandbox(dispute(&order, "mixed_loss", "closed", "lost"));
    lost["data"]["object"]["charge"] = json!(charge);
    lost["data"]["object"]["reason"] = json!("fraudulent");
    lost["data"]["object"]["amount"] = json!(125);
    lost["data"]["object"]["balance_transactions"] = json!([{
        "id":"txn_mixed_loss", "currency":"pln", "reporting_category":"dispute",
        "amount":-125, "fee":75, "net":-200,
    }]);
    h.deliver(&lost, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_mixed_loss").await?, "applied");
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    let deltas: Vec<i64> = sqlx::query_scalar(
        "SELECT coins FROM coin_capture_reversals WHERE order_id=$1 ORDER BY created_at",
    )
    .bind(order.order_id)
    .fetch_all(&h.pool)
    .await?;
    assert_eq!(deltas, [25, 10, 25]);
    h.close().await
}

struct StaleMerchantCheck {
    observed: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

impl Transport for StaleMerchantCheck {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            assert_eq!(request.uri().path(), "/v1/account");
            self.observed.notify_one();
            self.resume.notified().await;
            Ok(br#"{"id":"acct_other"}"#.to_vec())
        })
    }
}

#[tokio::test]
async fn postgres_checkout_review_preserves_binding_and_projects_unbound_review() -> TestResult {
    let remote = Arc::new(QualifiedRemote {
        fail_first: Some(Timeout::BeforeCommit),
        ..QualifiedRemote::default()
    });
    let (h, mut worker) = Harness::qualified_at(remote.clone(), Some(20261130200000)).await?;
    let order = h.new_order().await?;
    assert!(matches!(
        h.coins.checkout(h.payer, order.order_id).await,
        Err(CoinError::Unavailable)
    ));

    let stale = Arc::new(StaleMerchantCheck {
        observed: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
    });
    worker.transport = stale.clone();
    let browser = async {
        tokio::time::timeout(std::time::Duration::from_secs(5), stale.observed.notified()).await?;
        let result = h.start(&order).await;
        stale.resume.notify_one();
        result
    };
    let (recovered, started) = tokio::join!(h.run_recovery(&worker), browser);
    recovered?;
    started?;
    let status: String =
        sqlx::query_scalar("SELECT status FROM stripe_checkout_requests WHERE order_id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(status, "bound");
    let timestamp = webhook::now()?;
    h.deliver(
        &qualified_event(
            session(&order, "review_race", "completed", "unpaid"),
            timestamp,
        ),
        StatusCode::OK,
    )
    .await?;
    h.deliver(
        &charge_capture(
            &order,
            "review_race_capture",
            timestamp,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;

    let unbound = h.new_order().await?;
    // Install the same durable pending attempt left by a provider timeout.
    sqlx::query(
        "WITH started AS (
             UPDATE coin_purchase_orders SET stripe_checkout_started_at=now()-interval '23 hours'
             WHERE id=$1 RETURNING id
         ) INSERT INTO stripe_checkouts(order_id) SELECT id FROM started",
    )
    .bind(unbound.order_id)
    .execute(&h.pool)
    .await?;
    sqlx::query(
        "INSERT INTO stripe_checkout_requests
             (order_id,environment,merchant,request_key,minor_units,currency,request_body,created_at)
         VALUES ($1,$2,$3,$1,499,'PLN','fixture',now()-interval '23 hours')",
    )
    .bind(unbound.order_id)
    .bind(&worker.environment)
    .bind(MERCHANT)
    .execute(&h.pool)
    .await?;
    worker.transport = remote;
    h.run_recovery(&worker).await?;
    h.run_recovery(&worker).await?;
    let public = h.coins.order(h.payer, unbound.request_id).await?;
    assert_eq!(public.state, OrderState::Processing);
    assert!(public.review_required);
    assert_eq!(public.code, crate::coin::REVIEW_CODE);
    assert_eq!(public.checkout_url, None);
    assert_eq!(public.revision, unbound.revision + 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log WHERE action='stripe.payment_review' AND target=$1",
        )
        .bind(unbound.order_id.to_string())
        .fetch_one(&h.pool)
        .await?,
        1
    );
    // Recreate both stored forms of review from before the fix and upgrade.
    sqlx::query("UPDATE stripe_checkout_requests SET status='review' WHERE order_id=$1")
        .bind(order.order_id)
        .execute(&h.pool)
        .await?;
    sqlx::query(
        "UPDATE coin_purchase_orders SET state='awaiting_payment',review_required=false,
             checkout_url=$2,code='COIN_ORDER_AWAITING_PAYMENT' WHERE id=$1",
    )
    .bind(unbound.order_id)
    .bind(unbound.checkout_url)
    .execute(&h.pool)
    .await?;
    oteryn_db::migrate(&h.pool).await?;
    let repaired: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM stripe_checkout_requests WHERE order_id IN ($1,$2) ORDER BY (order_id=$1) DESC",
    )
    .bind(order.order_id)
    .bind(unbound.order_id)
    .fetch_all(&h.pool)
    .await?;
    assert_eq!(repaired, ["bound", "review"]);
    let public = h.coins.order(h.payer, unbound.request_id).await?;
    assert_eq!(public.state, OrderState::Processing);
    assert!(public.review_required);
    assert_eq!(public.code, crate::coin::REVIEW_CODE);
    assert_eq!(public.checkout_url, None);
    h.assert_state(&order, OrderState::Paid, 100).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_prevented_stripe_dispute_is_journaled_without_debit() -> TestResult {
    let (h, _) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    let timestamp = webhook::now()?;
    h.deliver(
        &qualified_event(
            session(&order, "prevented_bind", "completed", "unpaid"),
            timestamp,
        ),
        StatusCode::OK,
    )
    .await?;
    h.deliver(
        &charge_capture(&order, "prevented_capture", timestamp, authenticated_card()),
        StatusCode::OK,
    )
    .await?;

    let mut prevented = qualified_event(
        dispute(&order, "prevented", "closed", "prevented"),
        timestamp,
    );
    prevented["data"]["object"]["charge"] = json!(format!("ch_{}", order.order_id.simple()));
    prevented["data"]["object"]["reason"] = json!("fraudulent");
    assert_eq!(
        h.deliver(&prevented, StatusCode::OK).await?["outcome"],
        "ignored"
    );
    assert_eq!(h.deliver(&prevented, StatusCode::OK).await?["replay"], true);
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT status FROM stripe_dispute_revisions WHERE event_id='evt_prevented'",
        )
        .fetch_one(&h.pool)
        .await?,
        "prevented"
    );
    h.assert_state(&order, OrderState::Paid, 100).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_checkout_requires_a_policy_for_the_configured_merchant() -> TestResult {
    let remote = Arc::new(QualifiedRemote::default());
    let (mut h, provider) = Harness::qualified(remote.clone()).await?;
    let disabled = Arc::new(CoinPurchases::with_stripe(
        h.pool.clone(),
        settings(&provider)?,
        provider.clone(),
        Arc::new(settlement::Host(h.pool.clone())),
    ));
    let enabled = std::mem::replace(&mut h.coins, disabled);
    let no_policy = h.new_order().await?;
    assert!(matches!(
        h.coins.checkout(h.payer, no_policy.order_id).await,
        Err(CoinError::Conflict)
    ));
    h.coins = enabled;
    let other_merchant = h.new_order().await?;
    let mut alternate = provider;
    alternate.merchant = Some("acct_alternate".into());
    let alternate_remote = Arc::new(QualifiedRemote {
        merchant: Some("acct_alternate"),
        ..Default::default()
    });
    alternate.transport = alternate_remote.clone();
    assert!(matches!(
        h.service(&alternate)?
            .checkout(h.payer, other_merchant.order_id)
            .await,
        Err(CoinError::Conflict)
    ));
    for remote in [remote, alternate_remote] {
        assert!(
            remote
                .state
                .lock()
                .map_err(|_| "remote fixture lock")?
                .requests
                .is_empty()
        );
    }
    h.close().await
}

#[tokio::test]
async fn postgres_live_partial_refund_and_loss_recover_wallet_coins() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    for (name, is_loss, final_balance) in
        [("partial_refund", false, 75), ("partial_loss", true, 150)]
    {
        let order = h.new_order().await?;
        let timestamp = webhook::now()?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        h.deliver(
            &charge_capture(
                &order,
                &format!("{name}_capture"),
                timestamp,
                authenticated_card(),
            ),
            StatusCode::OK,
        )
        .await?;
        let reversal = partial_reversal(&order, name, is_loss, timestamp, true);
        if is_loss {
            h.deliver(&reversal, StatusCode::ACCEPTED).await?;
            h.run_recovery(&provider).await?;
        } else {
            h.deliver(&reversal, StatusCode::OK).await?;
        }
        assert_eq!(h.deliver(&reversal, StatusCode::OK).await?["replay"], true);
        h.assert_state(&order, OrderState::Paid, final_balance)
            .await?;
    }
    h.close().await
}

fn partial_reversal(
    order: &CoinOrder,
    name: &str,
    is_loss: bool,
    timestamp: i64,
    live: bool,
) -> Value {
    let charge = format!("ch_{}", order.order_id.simple());
    let mut notice = if is_loss {
        let mut loss = dispute(order, name, "closed", "lost");
        loss["data"]["object"]["amount"] = json!(125);
        loss["data"]["object"]["charge"] = json!(charge);
        loss["data"]["object"]["reason"] = json!("fraudulent");
        loss
    } else {
        event(
            name,
            "charge.refunded",
            json!({
                "id":charge, "payment_intent":pi(order), "amount":499,
                "amount_refunded":125, "currency":"pln"
            }),
        )
    };
    notice["livemode"] = json!(live);
    qualified_event(notice, timestamp)
}

#[tokio::test]
async fn postgres_early_partial_stripe_reversals_credit_only_net_principal() -> TestResult {
    for (sandbox, is_loss) in [(true, false), (true, true), (false, false), (false, true)] {
        let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote {
            sandbox,
            ..Default::default()
        }))
        .await?;
        let order = h.new_order().await?;
        let timestamp = webhook::now()?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, !sandbox).await?;
        let notice = partial_reversal(&order, "early_partial", is_loss, timestamp, !sandbox);
        h.deliver(&notice, StatusCode::ACCEPTED).await?;
        let mut captured = charge_capture(&order, "early_capture", timestamp, authenticated_card());
        captured["livemode"] = json!(!sandbox);
        h.deliver(&captured, StatusCode::OK).await?;
        h.assert_state(&order, OrderState::Processing, 0).await?;
        h.run_recovery(&provider).await?;
        let reconciled = h.coins.reconcile(h.payer, order.request_id).await?;
        assert_eq!(reconciled.state, OrderState::Paid);
        h.assert_state(&order, OrderState::Paid, 75).await?;
        // A later cumulative full refund must recover only the credited amount.
        let mut full = partial_reversal(&order, "early_full", false, timestamp, !sandbox);
        full["data"]["object"]["amount_refunded"] = json!(499);
        h.deliver(&full, StatusCode::OK).await?;
        let final_state = if is_loss {
            OrderState::Chargeback
        } else {
            OrderState::Refunded
        };
        h.assert_state(&order, final_state, 0).await?;
        let debts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM coin_outstanding_debts WHERE account_id=$1 AND owed>0",
        )
        .bind(h.payer)
        .fetch_one(&h.pool)
        .await?;
        assert_eq!(debts, 0);
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_signed_pending_loss_blocks_premium_time_and_own_use_reservation() -> TestResult {
    use oteryn_store::{catalog, purchase, web::Buy};
    use oteryn_wallet::{AdjustmentKind, Ledger, Refusal, WalletFlags};
    use sqlx::PgConnection;

    struct CatalogAdmin;
    impl catalog::CatalogAccess for CatalogAdmin {
        async fn account_state(
            &self,
            actor: Uuid,
            db: &mut PgConnection,
        ) -> Result<catalog::AccountState, catalog::Error> {
            sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
                .bind(actor)
                .fetch_one(db)
                .await?;
            Ok(catalog::AccountState::Active)
        }

        async fn permitted(
            &self,
            _: Uuid,
            _: catalog::Action,
            _: &mut PgConnection,
        ) -> Result<bool, catalog::Error> {
            Ok(true)
        }
    }

    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    let timestamp = webhook::now()?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(&order, "own_use_capture", timestamp, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    let refund = partial_reversal(&order, "own_use_refund", false, timestamp, true);
    h.deliver(&refund, StatusCode::OK).await?;
    let mut loss = partial_reversal(&order, "own_use_loss", true, timestamp, true);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    assert_eq!(h.journal_status("evt_own_use_loss").await?, "pending");
    h.assert_state(&order, OrderState::Paid, 75).await?;
    assert_eq!(
        oteryn_wallet::outstanding_debt(&mut *h.pool.acquire().await?, h.payer).await?,
        0
    );

    let catalog =
        catalog::CatalogStore::new(h.pool.clone(), catalog::CatalogFlags { enabled: true });
    let revision = catalog.import(
        br#"{"contract_version":1,"offers":[{"offer_key":"premium-time","currency":"COINS","unit_price":"60","max_quantity":1,"purchasable":true,"units":[{"product_id":"oteryn.premium_time","product_version":"1","unit_kind":"PREMIUM_TIME","grant_key":"premium_time","grant_revision":"1","quantity":5}]}]}"#,
        h.payer,
        &CatalogAdmin,
    ).await?;
    catalog.activate(&revision, h.payer, &CatalogAdmin).await?;
    let store = purchase::database(
        h.pool.clone(),
        purchase::Settings {
            purchase_enabled: true,
            delivery_enabled: true,
            environment: "testing".into(),
            source_authority: "stripe-test".into(),
            peer_identity: "stripe-test-peer".into(),
            enabled_unit_kinds: vec!["PREMIUM_TIME".into()],
            ..Default::default()
        },
        true,
    );
    let request = purchase::PurchaseRequest {
        contract_version: 1,
        operation: "PurchaseStoreOfferV1".into(),
        source_authority: "stripe-test".into(),
        purchase_request_id: Uuid::now_v7().to_string(),
        account_id: h.payer.to_string(),
        character_id: Uuid::now_v7().to_string(),
        world_id: Uuid::now_v7().to_string(),
        catalog_revision: revision,
        offer_key: "premium-time".into(),
        currency: "COINS".into(),
        unit_price: "60".into(),
        quantity: 1,
    };
    assert_eq!(
        store.buy(serde_json::to_vec(&request)?).await,
        Err(oteryn_store::web::Error::Denied)
    );
    let mut wire_request = request;
    wire_request.purchase_request_id = Uuid::now_v7().to_string();
    let answer = store.purchase(&serde_json::to_vec(&wire_request)?).await?;
    assert_eq!(
        serde_json::from_slice::<Value>(&answer)?["result"],
        "ACCOUNT_RESTRICTED"
    );

    let accounts = purchase::DatabaseAccounts;
    let wallet = Ledger::new(
        h.pool.clone(),
        WalletFlags { enabled: true },
        accounts,
        accounts,
        accounts,
    )
    .with_coin_maturity(true);
    for kind in [
        AdjustmentKind::StorePurchase,
        AdjustmentKind::PassPurchase,
        AdjustmentKind::CardSetPurchase,
    ] {
        let mut tx = h.pool.begin().await?;
        let operation = Uuid::now_v7();
        let result = wallet
            .clone()
            .with_adjustment_kind(kind)
            .adjust_in(
                &mut tx,
                operation,
                h.payer,
                -1,
                h.payer,
                &format!("store-purchase:{operation}"),
            )
            .await;
        assert!(
            matches!(
                result,
                Err(oteryn_wallet::Error::Refused(
                    Refusal::PurchaseEvidenceRequired
                ))
            ),
            "{kind:?}: {result:?}"
        );
        tx.rollback().await?;
    }
    assert!(matches!(
        wallet.reserve(Uuid::now_v7(), h.payer, 60).await,
        Err(oteryn_wallet::Error::Refused(
            Refusal::PurchaseEvidenceRequired
        ))
    ));
    let entitlements: i64 = sqlx::query_scalar("SELECT count(*) FROM premium_ledger")
        .fetch_one(&h.pool)
        .await?;
    assert_eq!(entitlements, 0);
    h.assert_state(&order, OrderState::Paid, 75).await?;

    loss["id"] = json!("evt_own_use_proven");
    loss["data"]["object"]["balance_transactions"] = json!([{
        "id":"txn_own_use","currency":"pln","reporting_category":"dispute",
        "amount":-125,"fee":75,"net":-200
    }]);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    for _ in 0..2 {
        h.run_recovery(&provider).await?;
    }
    assert_eq!(h.journal_status("evt_own_use_proven").await?, "applied");
    h.assert_state(&order, OrderState::Paid, 50).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_reviewed_refund_evidence_still_fences_payer_reconcile() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    let timestamp = webhook::now()?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    let notice = partial_reversal(&order, "review_refund", false, timestamp, true);
    h.deliver(&notice, StatusCode::ACCEPTED).await?;
    sqlx::query(
        "UPDATE stripe_verified_events SET outcome='review' WHERE event_id='evt_review_refund'",
    )
    .execute(&h.pool)
    .await?;
    h.deliver(
        &charge_capture(&order, "review_capture", timestamp, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    assert!(matches!(
        h.coins.reconcile(h.payer, order.request_id).await,
        Err(CoinError::Conflict)
    ));
    h.assert_state(&order, OrderState::Processing, 0).await?;
    h.run_recovery(&provider).await?;
    h.coins.reconcile(h.payer, order.request_id).await?;
    h.assert_state(&order, OrderState::Paid, 75).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_independent_full_refund_disposes_of_undispatched_partial_booking() -> TestResult {
    let remote = Arc::new(QualifiedRemote::default());
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    let timestamp = webhook::now()?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(
            &order,
            "superseded_capture",
            timestamp,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    h.coins
        .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
        .await?;
    h.assert_state(&order, OrderState::Paid, 60).await?;
    let mut notice = partial_reversal(&order, "superseded_refund", false, timestamp, true);
    notice["data"]["object"]["amount_refunded"] = json!(499);
    h.deliver(&notice, StatusCode::OK).await?;
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(jobs.len(), 1);
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider),
    );
    dispatch.deliver(&jobs[0]).await?;
    assert_eq!(h.deliver(&notice, StatusCode::OK).await?["replay"], true);
    assert!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds
            .is_empty()
    );
    h.close().await
}

#[tokio::test]
async fn postgres_exhausted_undispatched_stripe_refund_settles_original_booking() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    let remote = Arc::new(QualifiedRemote {
        refund_readback: true,
        ..Default::default()
    });
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(
            &order,
            "exhausted_capture",
            webhook::now()?,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider),
    );
    let intent: Uuid =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    let mut tx = h.pool.begin().await?;
    let booking = dispatch
        .queue_in(&mut tx, intent, Uuid::now_v7(), Some(40), h.payer, None)
        .await?;
    tx.commit().await?;
    h.assert_state(&order, OrderState::Paid, 60).await?;

    // The worker lost its final lease before entering provider dispatch.
    let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    sqlx::query("UPDATE outbox SET attempts=max_attempts,leased_until=now() WHERE id=$1")
        .bind(job.id)
        .execute(&h.pool)
        .await?;
    assert!(oteryn_db::outbox::claim(&h.pool, 5, 60).await?.is_empty());

    for amount in [0_i64, 200] {
        sqlx::query(
            "UPDATE outbox SET run_after=now(),
             payload=jsonb_set(payload,'{amount,minor_units}',to_jsonb($2::bigint)) WHERE id=$1",
        )
        .bind(job.id)
        .bind(amount)
        .execute(&h.pool)
        .await?;
        assert_eq!(dispatch.clean().await, Err(Error::InvalidInput.to_string()));
    }
    sqlx::query("UPDATE outbox SET run_after=now(),payload=$2::jsonb WHERE id=$1")
        .bind(job.id)
        .bind(&job.payload)
        .execute(&h.pool)
        .await?;
    let disabled = dispatch.clone().with_recovery_policy(|_| None);
    assert_eq!(disabled.clean().await, Err(Error::Unavailable.to_string()));
    assert!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds
            .is_empty()
    );
    let unresolved: (String, bool, bool) = sqlx::query_as(
        "SELECT state, EXISTS (SELECT FROM wallet_incoming_capacity WHERE id=$2),
                EXISTS (SELECT FROM audit_log WHERE request_id=$2 AND action='coin_purchase.refund_attempted')
         FROM outbox WHERE id=$1",
    )
    .bind(job.id)
    .bind(booking.request_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(unresolved, ("dead".into(), true, false));

    sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
        .bind(job.id)
        .execute(&h.pool)
        .await?;
    let dispatch = dispatch
        .with_recovery_policy(|key| (key == "OTERYN_REFUNDS_ENABLED").then(|| "true".into()));
    let (first, second) = tokio::join!(dispatch.clean(), dispatch.clean());
    assert_eq!((first, second), (Ok(()), Ok(())));
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds,
        [(format!("refund:{}", booking.intent), 199)],
    );
    let outcome: (String, bool, i64, i64) = sqlx::query_as(
        "SELECT state, EXISTS (SELECT FROM wallet_incoming_capacity WHERE id=$2),
                (SELECT count(*) FROM audit_log WHERE request_id=$2 AND action='coin_purchase.refund_attempted'),
                (SELECT count(*) FROM audit_log WHERE request_id=$2 AND action='coin_purchase.refund_dispatched')
         FROM outbox WHERE id=$1",
    )
    .bind(job.id)
    .bind(booking.request_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(outcome, ("done".into(), false, 1, 1));
    h.assert_state(&order, OrderState::Paid, 60).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_stripe_refund_conflict_and_exhausted_job_use_authoritative_readback() -> TestResult
{
    use oteryn_db::outbox::Cleanup;

    for dead in [false, true] {
        let remote = Arc::new(QualifiedRemote {
            refund_conflict: true,
            ..Default::default()
        });
        let (h, provider) = Harness::qualified(remote.clone()).await?;
        let order = h.new_order().await?;
        let timestamp = webhook::now()?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        h.deliver(
            &charge_capture(&order, "external_race", timestamp, authenticated_card()),
            StatusCode::OK,
        )
        .await?;
        let booking = h
            .coins
            .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
            .await?;
        let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
        assert_eq!(jobs.len(), 1);
        let job = &jobs[0];
        let dispatch = crate::refund_policy::Dispatch::for_checkout(
            h.pool.clone(),
            provider.environment.clone(),
            Some(provider),
        )
        .with_recovery_policy(|key| (key == "OTERYN_REFUNDS_ENABLED").then(|| "true".into()));

        if dead {
            assert!(matches!(
                dispatch.deliver(job).await,
                Err(Error::Unavailable)
            ));
            let mut notice = partial_reversal(&order, "external_full", false, timestamp, true);
            notice["data"]["object"]["amount_refunded"] = json!(499);
            h.deliver(&notice, StatusCode::ACCEPTED).await?;
            h.assert_state(&order, OrderState::Paid, 60).await?;
            sqlx::query("UPDATE outbox SET state='dead',attempts=max_attempts,leased_until=NULL WHERE id=$1")
                .bind(job.id).execute(&h.pool).await?;
            remote.external_refunded.store(true, Ordering::SeqCst);
            dispatch.clean().await?;
            let state: String = sqlx::query_scalar("SELECT state FROM outbox WHERE id=$1")
                .bind(job.id)
                .fetch_one(&h.pool)
                .await?;
            assert_eq!(state, "done");
            assert_eq!(
                h.deliver(&notice, StatusCode::OK).await?["outcome"],
                "ignored"
            );
        } else {
            remote.external_refunded.store(true, Ordering::SeqCst);
            dispatch.deliver(job).await?;
        }
        dispatch.deliver(job).await?;
        h.assert_state(&order, OrderState::Refunded, 0).await?;
        let reserved: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$1)")
                .bind(booking.request_id)
                .fetch_one(&h.pool)
                .await?;
        assert!(!reserved);
        let disposition: String = sqlx::query_scalar(
            "SELECT action FROM audit_log WHERE request_id=$1 AND action='coin_purchase.refund_superseded'",
        ).bind(booking.request_id).fetch_one(&h.pool).await?;
        assert_eq!(disposition, "coin_purchase.refund_superseded");
        assert_eq!(
            remote
                .state
                .lock()
                .map_err(|_| "remote fixture lock")?
                .refunds,
            [(format!("refund:{}", booking.intent), 199)],
        );
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_settled_refund_recovers_after_final_lease_expires() -> TestResult {
    use oteryn_db::outbox::{self, Cleanup};

    for tampered in [false, true] {
        let remote = Arc::new(QualifiedRemote::default());
        let (h, provider) = Harness::qualified(remote.clone()).await?;
        let order = h.new_order().await?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        h.deliver(
            &charge_capture(
                &order,
                "final_lease_capture",
                webhook::now()?,
                authenticated_card(),
            ),
            StatusCode::OK,
        )
        .await?;
        let booking = h
            .coins
            .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
            .await?;
        sqlx::query("UPDATE outbox SET max_attempts=1 WHERE kind=$1 AND idempotency_key=$2")
            .bind(crate::refund_policy::JOB_KIND)
            .bind(order.order_id.to_string())
            .execute(&h.pool)
            .await?;
        let jobs = outbox::claim(&h.pool, 5, 60).await?;
        assert_eq!(jobs.len(), 1);
        let job = &jobs[0];
        assert_eq!(job.attempts, 1);
        let dispatch = crate::refund_policy::Dispatch::for_checkout(
            h.pool.clone(),
            provider.environment.clone(),
            Some(provider),
        );
        dispatch.deliver(job).await?;
        let reserved: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$1)")
                .bind(booking.request_id)
                .fetch_one(&h.pool)
                .await?;
        assert!(!reserved);

        // Settlement committed, but the worker never acknowledged the last lease.
        sqlx::query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE id=$1")
            .bind(job.id)
            .execute(&h.pool)
            .await?;
        assert!(outbox::claim(&h.pool, 5, 60).await?.is_empty());
        let status = async || -> TestResult<(String, i32, Option<String>)> {
            Ok(
                sqlx::query_as("SELECT state,attempts,last_error FROM outbox WHERE id=$1")
                    .bind(job.id)
                    .fetch_one(&h.pool)
                    .await?,
            )
        };
        let dead = (
            "dead".into(),
            1,
            Some("lease expired on final attempt".into()),
        );
        assert_eq!(status().await?, dead);

        if tampered {
            // Keep the real request ID, but break its binding to the booked coins.
            sqlx::query("UPDATE outbox SET payload=jsonb_set(payload,'{coins}','41') WHERE id=$1")
                .bind(job.id)
                .execute(&h.pool)
                .await?;
            assert_eq!(dispatch.clean().await, Err(Error::InvalidInput.to_string()));
            assert_eq!(status().await?, dead);
        } else {
            dispatch.clean().await?;
            assert_eq!(status().await?, ("done".into(), 1, None));
        }
        h.assert_state(&order, OrderState::Paid, 60).await?;
        assert_eq!(
            remote
                .state
                .lock()
                .map_err(|_| "remote fixture lock")?
                .refunds,
            [(format!("refund:{}", booking.intent), 199)],
        );
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_refund_readback_applies_independent_loss_with_tagged_payout() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    for dead in [false, true] {
        let remote = Arc::new(QualifiedRemote {
            lose_refund_response: true,
            external_refunded: AtomicBool::new(!dead),
            external_refund_amount: Some(50),
            ..Default::default()
        });
        let (h, provider) = Harness::qualified(remote.clone()).await?;
        let order = h.new_order().await?;
        let timestamp = webhook::now()?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        h.deliver(
            &charge_capture(&order, "readback_capture", timestamp, authenticated_card()),
            StatusCode::OK,
        )
        .await?;
        let booking = h
            .coins
            .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
            .await?;
        let mut notice = partial_reversal(&order, "readback_independent", false, timestamp, true);
        notice["data"]["object"]["amount_refunded"] = json!(50);
        h.deliver(&notice, StatusCode::ACCEPTED).await?;
        h.assert_state(&order, OrderState::Paid, 60).await?;

        let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
        assert_eq!(jobs.len(), 1);
        let job = &jobs[0];
        let dispatch = crate::refund_policy::Dispatch::for_checkout(
            h.pool.clone(),
            provider.environment.clone(),
            Some(provider),
        );
        if dead {
            assert!(matches!(
                dispatch.deliver(job).await,
                Err(Error::Unavailable)
            ));
            sqlx::query("UPDATE outbox SET state='dead',attempts=max_attempts,leased_until=NULL WHERE id=$1")
                .bind(job.id).execute(&h.pool).await?;
            remote.external_refunded.store(true, Ordering::SeqCst);
            dispatch.clean().await?;
            let state: String = sqlx::query_scalar("SELECT state FROM outbox WHERE id=$1")
                .bind(job.id)
                .fetch_one(&h.pool)
                .await?;
            assert_eq!(state, "done");
        } else {
            dispatch.deliver(job).await?;
        }
        assert_eq!(
            h.deliver(&notice, StatusCode::OK).await?["outcome"],
            "ignored"
        );
        h.assert_state(&order, OrderState::Paid, 50).await?;
        let effect: (String, i64, i64) = sqlx::query_as(
            "SELECT e.outcome,r.minor_units,r.coins
             FROM stripe_verified_events e JOIN coin_capture_reversals r ON r.order_id=$1
             WHERE e.event_id LIKE 'refund-readback:%'",
        )
        .bind(order.order_id)
        .fetch_one(&h.pool)
        .await?;
        assert_eq!(effect, ("applied".into(), 249, 10));
        let disposed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM audit_log WHERE request_id=$1 AND action='coin_purchase.refund_dispatched')
                AND NOT EXISTS (SELECT FROM wallet_incoming_capacity WHERE id=$1)",
        ).bind(booking.request_id).fetch_one(&h.pool).await?;
        assert!(disposed);
        dispatch.deliver(job).await?;
        notice["id"] = json!("evt_readback_cumulative");
        notice["data"]["object"]["amount_refunded"] = json!(249);
        assert_eq!(
            h.deliver(&notice, StatusCode::OK).await?["outcome"],
            "ignored"
        );
        h.assert_state(&order, OrderState::Paid, 50).await?;
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_stripe_partial_refund_conflict_restores_only_the_surviving_coins() -> TestResult {
    let remote = Arc::new(QualifiedRemote {
        refund_conflict: true,
        external_refunded: AtomicBool::new(true),
        external_refund_amount: Some(125),
        ..Default::default()
    });
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    let timestamp = webhook::now()?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(&order, "partial_collision", timestamp, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    let booking = h
        .coins
        .refund_order(h.payer, order.order_id, Uuid::now_v7(), 80)
        .await?;
    let notice = partial_reversal(&order, "partial_collision_refund", false, timestamp, true);
    h.deliver(&notice, StatusCode::ACCEPTED).await?;
    h.assert_state(&order, OrderState::Paid, 20).await?;

    let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(jobs.len(), 1);
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider),
    );
    dispatch.deliver(&jobs[0]).await?;
    dispatch.deliver(&jobs[0]).await?;
    assert_eq!(
        h.deliver(&notice, StatusCode::OK).await?["outcome"],
        "ignored"
    );
    h.assert_state(&order, OrderState::Paid, 75).await?;
    let reserved: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$1)")
            .bind(booking.request_id)
            .fetch_one(&h.pool)
            .await?;
    assert!(!reserved);
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds,
        [(format!("refund:{}", booking.intent), 399)],
    );
    h.close().await
}

#[tokio::test]
async fn postgres_paid_voluntary_refund_excludes_mature_purchase_from_trust() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    sqlx::query("UPDATE accounts SET created_at=now()-interval '100 days' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    sqlx::query(
        "INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,'fixture',true)",
    )
    .bind(h.payer)
    .execute(&h.pool)
    .await?;
    let now = webhook::now()?;
    let mut orders = Vec::new();
    for index in 0..3 {
        let order = h.new_order().await?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        h.deliver(
            &charge_capture(
                &order,
                &format!("mature_capture_{index}"),
                now - 31 * 86400,
                authenticated_card(),
            ),
            StatusCode::OK,
        )
        .await?;
        orders.push(order);
    }
    let order = orders.first().ok_or("purchase fixture")?;
    let before = h.new_order().await?;
    let trusted = async |quote| -> TestResult<bool> {
        Ok(sqlx::query_scalar(
            "SELECT (maturity_policy->>'trusted_at_quote')::bool FROM coin_purchase_quotes WHERE id=$1",
        ).bind(quote).fetch_one(&h.pool).await?)
    };
    assert!(trusted(before.quote_id).await?);
    sqlx::query("UPDATE coin_purchase_quotes SET maturity_policy=jsonb_set(maturity_policy,'{trust_methods}',$2) WHERE id=$1")
        .bind(before.quote_id)
        .bind(json!(["stripe:card:pl:3ds_authenticated"]))
        .execute(&h.pool).await?;
    let mut db = h.pool.acquire().await?;
    let as_of = time::OffsetDateTime::now_utc();
    assert!(oteryn_wallet::purchase_trust_in(&mut db, h.payer, as_of, 90, 3).await?);
    drop(db);
    h.coins
        .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
        .await?;
    let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(jobs.len(), 1);
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider),
    );
    dispatch.deliver(&jobs[0]).await?;
    h.assert_state(order, OrderState::Paid, 260).await?;
    let mut db = h.pool.acquire().await?;
    assert!(!oteryn_wallet::purchase_trust_in(&mut db, h.payer, as_of, 90, 3).await?);
    drop(db);
    let after = h.new_order().await?;
    assert!(!trusted(after.quote_id).await?);
    h.start(&before).await?;
    bind_qualified_order(&h, &before, true).await?;
    h.deliver(
        &charge_capture(&before, "after_refund", now, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    let hold: i16 =
        sqlx::query_scalar("SELECT hold_days FROM wallet_purchase_lots WHERE purchase_id=$1")
            .bind(before.order_id)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(hold, 30);
    h.close().await
}

async fn bind_qualified_order(h: &Harness, order: &CoinOrder, live: bool) -> TestResult {
    let mut binding = qualified_event(
        session(
            order,
            &format!("bind_{}", order.order_id.simple()),
            "completed",
            "unpaid",
        ),
        webhook::now()?,
    );
    binding["livemode"] = json!(live);
    h.deliver(&binding, StatusCode::OK).await?;
    Ok(())
}
