mod legacy_refund;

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
use sqlx::{AssertSqlSafe, Row, postgres::PgPoolOptions};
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
        checkout_ready: true,
        dispute_reinstatement_enabled: false,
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
    let (settings, stripe) =
        StripeProvider::configured(pool.clone(), |name| vars.get(name).cloned())
            .ok_or("valid Stripe settings")?;
    assert!(settings.enabled && stripe.live);
    assert!(!stripe.checkout_ready);
    assert!(!stripe.dispute_reinstatement_enabled);
    for (value, enabled) in [("TRUE", false), ("false", false), ("true", true)] {
        vars.insert("OTERYN_STRIPE_DISPUTE_REINSTATEMENT_ENABLED", value.into());
        let (_, stripe) =
            StripeProvider::configured_settlement(pool.clone(), |key| vars.get(key).cloned())
                .ok_or("Stripe settlement settings")?;
        assert_eq!(stripe.dispute_reinstatement_enabled, enabled);
    }
    assert_eq!(settings.environment, "stripe:production");
    assert!(!format!("{stripe:?}").contains(SECRET));
    assert!(!format!("{stripe:?}").contains(KEY));
    assert!(Reconciliation::configured(pool.clone(), |name| vars.get(name).cloned()).is_none());
    assert!(
        StripeProvider::configured_checkout(pool.clone(), |name| vars.get(name).cloned()).is_none()
    );
    vars.insert("OTERYN_PAYMENTS_ENABLED", "true".into());
    assert!(
        StripeProvider::configured_checkout(pool.clone(), |name| vars.get(name).cloned()).is_some()
    );
    assert!(Reconciliation::configured(pool.clone(), |name| vars.get(name).cloned()).is_some());
    let (live_checkout, stripe) =
        StripeProvider::configured_coin_purchases(pool.clone(), |name| vars.get(name).cloned())
            .ok_or("live Stripe status surface")?;
    assert!(!stripe.checkout_ready);
    assert!(live_checkout.packages.is_empty());
    vars.insert("OTERYN_COIN_MATURITY_ENABLED", "true".into());
    let (live_checkout, stripe) =
        StripeProvider::configured_coin_purchases(pool.clone(), |name| vars.get(name).cloned())
            .ok_or("live Stripe status with qualified maturity")?;
    assert!(stripe.checkout_ready);
    assert!(live_checkout.packages.is_empty());
    vars.insert("OTERYN_ENV", "testing".into());
    std::fs::write(&key, "sk_test_checkout_transport_fixture")?;
    let (test_checkout, _) =
        StripeProvider::configured_coin_purchases(pool.clone(), |name| vars.get(name).cloned())
            .ok_or("test Stripe offers")?;
    assert_eq!(test_checkout.packages.len(), 1);
    vars.insert("OTERYN_ENV", "production".into());
    std::fs::write(&key, KEY)?;
    vars.insert("OTERYN_REFUNDS_ENABLED", "true".into());
    for (enabled, catalogue) in [
        ("false", Some(PACKAGE)),
        ("true", None),
        ("true", Some("[]")),
        ("true", Some("malformed")),
    ] {
        vars.insert("OTERYN_PAYMENTS_ENABLED", enabled.into());
        vars.remove("PORTAL_COIN_PACKAGES");
        if let Some(catalogue) = catalogue {
            vars.insert("PORTAL_COIN_PACKAGES", catalogue.into());
        }
        let lookup = |name: &str| vars.get(name).cloned();
        assert!(StripeProvider::configured_checkout(pool.clone(), lookup).is_none());
        let status = StripeProvider::configured_coin_purchases(pool.clone(), lookup);
        assert_eq!(status.is_some(), enabled == "true");
        if let Some((settings, _)) = status {
            assert!(settings.packages.is_empty());
        }
        assert_eq!(
            Reconciliation::configured(pool.clone(), lookup).is_some(),
            enabled == "true",
        );
        assert!(
            crate::refund_policy::Dispatch::configured_delivery(pool.clone(), lookup).is_some()
        );
        assert!(
            crate::refund_policy::Dispatch::configured_recovery(pool.clone(), lookup).is_some()
        );
        let without_refunds = |name: &str| {
            (name != "OTERYN_REFUNDS_ENABLED")
                .then(|| lookup(name))
                .flatten()
        };
        assert!(
            crate::refund_policy::Dispatch::configured_delivery(pool.clone(), without_refunds)
                .is_none()
        );
        assert!(
            crate::refund_policy::Dispatch::configured_recovery(pool.clone(), without_refunds)
                .is_some()
        );
        let (settlement, stripe) = StripeProvider::configured_settlement(pool.clone(), lookup)
            .ok_or("Stripe settlement survives checkout pause")?;
        assert!(settlement.packages.is_empty());
        let coins = Arc::new(CoinPurchases::with_stripe(
            pool.clone(),
            settlement,
            stripe.clone(),
            Arc::new(TestCoinHost(pool.clone())),
        ));
        let app = stripe_router(coins, stripe);
        let body = br#"{}"#;
        let signature = signature(SECRET, webhook::now()?, body)?;
        for (signature, expected) in [
            ("bad", StatusCode::UNAUTHORIZED),
            (&signature, StatusCode::BAD_REQUEST),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::post(PATH)
                        .header("stripe-signature", signature)
                        .body(Body::from(body.as_slice()))?,
                )
                .await?;
            assert_eq!(response.status(), expected);
        }
    }
    vars.insert("OTERYN_PAYMENTS_ENABLED", "true".into());
    vars.insert("PORTAL_COIN_PACKAGES", PACKAGE.into());
    vars.insert("OTERYN_STRIPE_ENABLED", "false".into());
    assert!(
        StripeProvider::configured_settlement(pool.clone(), |name| vars.get(name).cloned())
            .is_none()
    );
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

enum Schema {
    Latest,
    Through(i64),
    Without(&'static [i64]),
}

impl Harness {
    async fn new(timeouts: usize) -> TestResult<Self> {
        Self::in_mode(timeouts, false).await
    }

    async fn in_mode(timeouts: usize, sandbox: bool) -> TestResult<Self> {
        Self::in_mode_at(timeouts, sandbox, Schema::Latest).await
    }

    async fn in_mode_at(timeouts: usize, sandbox: bool, migrations: Schema) -> TestResult<Self> {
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
        match migrations {
            Schema::Latest => oteryn_db::migrate(&pool).await?,
            Schema::Through(version) => oteryn_db::MIGRATOR.run_to(version, &pool).await?,
            // Exercise current code with only the historical repairs pending.
            Schema::Without(pending) => {
                let migrator = sqlx::migrate::Migrator {
                    migrations: std::borrow::Cow::Owned(
                        oteryn_db::MIGRATOR
                            .iter()
                            .filter(|migration| !pending.contains(&migration.version))
                            .cloned()
                            .collect(),
                    ),
                    ..sqlx::migrate::Migrator::DEFAULT
                };
                migrator.run(&pool).await?;
            }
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
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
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
async fn postgres_refund_claim_follows_stored_provider_and_environment() -> TestResult {
    use crate::refund_policy::{Dispatch, JOB_KIND, Refund};
    use oteryn_db::outbox;

    let h = Harness::new(0).await?;
    let stripe_order = h.new_order().await?;
    h.start(&stripe_order).await?;
    h.deliver(
        &session(&stripe_order, "paid_switch_fixture", "completed", "paid"),
        StatusCode::OK,
    )
    .await?;
    h.coins
        .refund_order(h.payer, stripe_order.order_id, Uuid::now_v7(), 40)
        .await?;

    let claim = |dispatch: Dispatch| {
        let pool = &h.pool;
        async move {
            outbox::claim_filtered_with_deadline(
                pool,
                10,
                60,
                std::time::Duration::from_secs(30),
                &[],
                |query| dispatch.restrict_claim(query),
            )
            .await
        }
    };
    let job_status = |order: Uuid| {
        let pool = &h.pool;
        async move {
            sqlx::query_as::<_, (String, i32)>(
                "SELECT state,attempts FROM outbox WHERE kind=$1 AND idempotency_key=$2",
            )
            .bind(JOB_KIND)
            .bind(order.to_string())
            .fetch_one(pool)
            .await
        }
    };

    let sandbox = Dispatch::configured(h.pool.clone(), |key| {
        match key {
            "PORTAL_COIN_PURCHASES_ENABLED"
            | "OTERYN_PAYMENTS_ENABLED"
            | "OTERYN_REFUNDS_ENABLED" => Some("true"),
            "OTERYN_ENV" => Some("testing"),
            "OTERYN_PUBLIC_ORIGIN" => Some(ORIGIN),
            _ => None,
        }
        .map(str::to_owned)
    })
    .ok_or("sandbox fixture configuration")?;

    assert!(claim(sandbox.clone()).await?.is_empty());
    assert_eq!(
        job_status(stripe_order.order_id).await?,
        ("pending".into(), 0)
    );
    // Even if an environment is reused, the stored intent's provider must match.
    let same_environment = Dispatch::for_checkout(h.pool.clone(), "stripe:production".into(), None);
    assert!(claim(same_environment.clone()).await?.is_empty());

    let sandbox_coins = CoinPurchases::new(
        h.pool.clone(),
        CoinSettings {
            enabled: true,
            packages: parse_packages(PACKAGE).ok_or("package fixture")?,
            origin: ORIGIN.into(),
            environment: "testing".into(),
        },
        crate::TestProvider::new(&[42; 32])?,
        Arc::new(TestCoinHost(h.pool.clone())),
    )
    .with_test_maturity()
    .with_test_refunds("testing");
    let catalogue = sandbox_coins.catalogue(h.payer, None).await?;
    let package = catalogue.packages.first().ok_or("sandbox package")?;
    let sandbox_order = sandbox_coins
        .create_order(
            h.payer,
            &CoinOrderRequest {
                request_id: Uuid::now_v7(),
                package_id: package.id,
                quote_id: package.quote_id,
                character_id: None,
            },
        )
        .await?;
    sandbox_coins
        .sandbox_complete(h.payer, sandbox_order.order_id, true)
        .await?;
    sandbox_coins
        .refund_order(h.payer, sandbox_order.order_id, Uuid::now_v7(), 100)
        .await?;

    let stripe = Dispatch::for_checkout(
        h.pool.clone(),
        "stripe:production".into(),
        Some(provider(h.pool.clone(), h.mock.clone(), false)),
    );
    let jobs = claim(stripe.clone()).await?;
    let [job] = jobs.as_slice() else {
        return Err("Stripe must claim exactly its own refund".into());
    };
    let refund: Refund = serde_json::from_str(&job.payload)?;
    assert_eq!(refund.order, stripe_order.order_id);
    assert_eq!(job.attempts, 1);
    assert_eq!(
        job_status(sandbox_order.order_id).await?,
        ("pending".into(), 0)
    );
    assert!(matches!(
        same_environment.deliver(job).await,
        Err(Error::InvalidInput)
    ));

    let mut forged = job.clone();
    forged.payload = serde_json::to_string(&Refund {
        request_id: Uuid::now_v7(),
        ..refund
    })?;
    assert!(matches!(
        stripe.deliver(&forged).await,
        Err(Error::InvalidInput)
    ));
    assert!(
        h.mock
            .requests
            .lock()
            .map_err(|_| "mock poisoned")?
            .iter()
            .all(|request| request.uri().path() == "/v1/checkout/sessions")
    );

    stripe.deliver(job).await?;
    assert!(outbox::finish(&h.pool, job, None, false).await?);
    assert_eq!(job_status(stripe_order.order_id).await?, ("done".into(), 1));

    let jobs = claim(sandbox.clone()).await?;
    let [job] = jobs.as_slice() else {
        return Err("sandbox must claim exactly its own refund".into());
    };
    assert_eq!(
        serde_json::from_str::<Refund>(&job.payload)?.order,
        sandbox_order.order_id
    );
    sandbox.deliver(job).await?;
    assert!(outbox::finish(&h.pool, job, None, false).await?);
    assert_eq!(
        job_status(sandbox_order.order_id).await?,
        ("done".into(), 1)
    );
    h.close().await
}

async fn checkout_browser(
    pool: &PgPool,
    coins: Arc<CoinPurchases>,
    payer: Uuid,
) -> TestResult<(Router, String)> {
    use axum::Extension;

    let app = crate::coin_http::router(pool.clone(), Some(coins))
        .merge(checkout_login_fixture(pool.clone(), payer))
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
        .ok_or("session cookie")?
        .to_owned();
    Ok((app, cookie))
}

async fn browser_payment_deadline(stripe: bool) -> TestResult {
    let h = Harness::new(0).await?;
    let coins = if stripe {
        h.coins.clone()
    } else {
        Arc::new(CoinPurchases::new(
            h.pool.clone(),
            CoinSettings {
                enabled: true,
                origin: ORIGIN.into(),
                environment: "testing".into(),
                packages: parse_packages(PACKAGE).ok_or("package fixture")?,
            },
            crate::TestProvider::new(&[42; 32])?,
            Arc::new(TestCoinHost(h.pool.clone())),
        ))
    };
    let mut orders = Vec::new();
    for _ in 0..3 {
        let catalogue = coins.catalogue(h.payer, None).await?;
        let package = catalogue.packages.first().ok_or("no package")?;
        orders.push(
            coins
                .create_order(
                    h.payer,
                    &CoinOrderRequest {
                        request_id: Uuid::now_v7(),
                        package_id: package.id,
                        quote_id: package.quote_id,
                        character_id: None,
                    },
                )
                .await?,
        );
    }
    let [overdue, fresh, racing] = orders.as_slice() else {
        return Err("expected three orders".into());
    };
    sqlx::query("UPDATE coin_purchase_orders SET created_at=clock_timestamp()-interval '24 hours' WHERE id=$1")
        .bind(overdue.order_id).execute(&h.pool).await?;
    let (app, cookie) = checkout_browser(&h.pool, coins.clone(), h.payer).await?;
    let (_, session_token) = cookie.split_once('=').ok_or("session cookie")?;
    let csrf: String = sqlx::query_scalar(
        "SELECT csrf_token FROM web_sessions WHERE account_id=$1 AND id_hash=sha256(convert_to($2,'UTF8'))",
    ).bind(h.payer).bind(session_token).fetch_one(&h.pool).await?;
    let action = if stripe { "stripe" } else { "pay" };
    let path = |order: &CoinOrder, lang| format!("{}?lang={lang}", checkout_path(order.order_id));
    let post = |order: &CoinOrder, lang, token: &str, action| {
        Request::post(path(order, lang))
            .header("origin", ORIGIN)
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf={token}&action={action}")))
    };
    for lang in ["pl", "en"] {
        let response = app
            .clone()
            .oneshot(post(overdue, lang, &csrf, action)?)
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(!response.headers().contains_key("location"));
        for (order, offered) in [(overdue, false), (fresh, true)] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(path(order, lang))
                        .header("cookie", &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            assert!(html.contains("data-payment-state"));
            assert_eq!(
                html.contains(&format!(r#"name="action" value="{action}""#)),
                offered
            );
            if !stripe {
                assert_eq!(html.contains(r#"name="action" value="fail""#), offered);
            }
        }
    }
    assert_eq!(coins.order(h.payer, overdue.request_id).await?, *overdue);
    assert_eq!(coins.balance(h.payer).await?.total_coins, 0);
    assert!(
        h.mock
            .requests
            .lock()
            .map_err(|_| "mock poisoned")?
            .is_empty()
    );
    let (started, events): (bool, i64) = sqlx::query_as(
        "SELECT stripe_checkout_started_at IS NOT NULL,
                (SELECT count(*) FROM payment_events WHERE intent_id=o.payment_intent_id)
         FROM coin_purchase_orders o WHERE id=$1",
    )
    .bind(overdue.order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!((started, events), (false, 0));

    // The first read sees a live order. Publish the overdue timestamp while
    // the POST is waiting for the order lock used to admit the payment.
    let mut lock = h.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await?;
    sqlx::query("UPDATE coin_purchase_orders SET created_at=clock_timestamp()-interval '24 hours' WHERE id=$1")
        .bind(racing.order_id).execute(&mut *lock).await?;
    let attempt = tokio::spawn(app.clone().oneshot(post(racing, "en", &csrf, action)?));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
        )
        .bind(blocker)
        .fetch_one(&h.pool)
        .await?
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok::<_, sqlx::Error>(())
    })
    .await??;
    lock.commit().await?;
    assert_eq!(attempt.await??.status(), StatusCode::CONFLICT);
    assert_eq!(coins.order(h.payer, racing.request_id).await?, *racing);
    assert_eq!(coins.balance(h.payer).await?.total_coins, 0);
    assert!(
        h.mock
            .requests
            .lock()
            .map_err(|_| "mock poisoned")?
            .is_empty()
    );

    let expiry = if stripe {
        let provider = provider(h.pool.clone(), h.mock.clone(), false);
        crate::order_expiry::OrderExpiry::with_stripe(
            h.pool.clone(),
            provider.environment.clone(),
            provider,
        )
    } else {
        crate::order_expiry::OrderExpiry::configured(h.pool.clone(), |key| match key {
            "PORTAL_COIN_PURCHASES_ENABLED" => Some("true".into()),
            "OTERYN_ENV" => Some("testing".into()),
            "OTERYN_PUBLIC_ORIGIN" => Some(ORIGIN.into()),
            _ => None,
        })
        .ok_or("expiry fixture is disabled")?
    };
    assert_eq!(expiry.run().await?, 2);
    assert_eq!(expiry.run().await?, 0);
    let cancelled = coins.order(h.payer, overdue.request_id).await?;
    assert_eq!(cancelled.code, crate::order_expiry::CANCELLED_CODE);
    assert_eq!(cancelled.checkout_url, None);
    assert_eq!(cancelled.revision, overdue.revision + 1);
    let response = app
        .clone()
        .oneshot(post(overdue, "pl", &csrf, action)?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()["location"], path(overdue, "pl"));

    for (token, action, status) in [
        ("bad", action, StatusCode::FORBIDDEN),
        (csrf.as_str(), "unknown", StatusCode::BAD_REQUEST),
        (csrf.as_str(), action, StatusCode::SEE_OTHER),
        (csrf.as_str(), action, StatusCode::SEE_OTHER),
    ] {
        let response = app
            .clone()
            .oneshot(post(fresh, "en", token, action)?)
            .await?;
        assert_eq!(response.status(), status);
    }
    if stripe {
        assert_eq!(
            h.mock.requests.lock().map_err(|_| "mock poisoned")?.len(),
            1
        );
        // Stripe may report a payment admitted before the cutoff after it passes.
        sqlx::query("UPDATE coin_purchase_orders SET created_at=clock_timestamp()-interval '24 hours' WHERE id=$1")
            .bind(fresh.order_id).execute(&h.pool).await?;
        let response = app
            .clone()
            .oneshot(post(fresh, "pl", &csrf, action)?)
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(!response.headers().contains_key("location"));
        let paid = session(fresh, "deadline_paid", "completed", "paid");
        for replay in [false, true] {
            let response = h.deliver(&paid, StatusCode::OK).await?;
            assert_eq!(response["outcome"], "applied");
            assert_eq!(response["replay"], replay);
        }
    }
    let paid = coins.order(h.payer, fresh.request_id).await?;
    assert_eq!(paid.state, OrderState::Paid);
    assert!(paid.receipt_id.is_some());
    assert_eq!(coins.balance(h.payer).await?.total_coins, 100);
    h.close().await
}

#[tokio::test]
async fn stripe_browser_refuses_payment_after_order_deadline() -> TestResult {
    browser_payment_deadline(true).await
}

#[tokio::test]
async fn sandbox_browser_refuses_payment_after_order_deadline() -> TestResult {
    browser_payment_deadline(false).await
}

#[tokio::test]
async fn qualified_stripe_refuses_to_reserve_an_overdue_checkout() -> TestResult {
    let remote = Arc::new(QualifiedRemote::default());
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    sqlx::query("UPDATE coin_purchase_orders SET created_at=clock_timestamp()-interval '24 hours' WHERE id=$1")
        .bind(order.order_id).execute(&h.pool).await?;
    let amount = Amount {
        minor_units: order.price.minor_units,
        currency: order.price.currency.clone(),
    };
    assert!(matches!(
        provider.create_intent(order.order_id, &amount).await,
        Err(Error::IllegalTransition)
    ));
    let (started, requested): (bool, bool) = sqlx::query_as(
        "SELECT stripe_checkout_started_at IS NOT NULL,
                EXISTS(SELECT FROM stripe_checkout_requests WHERE order_id=o.id)
         FROM coin_purchase_orders o WHERE id=$1",
    )
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!((started, requested), (false, false));
    assert!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .requests
            .is_empty()
    );
    h.close().await
}

#[tokio::test]
async fn stripe_test_order_get_is_read_only_and_sandbox_actions_are_refused() -> TestResult {
    let h = Harness::in_mode(0, true).await?;
    let order = h.new_order().await?;
    let path = checkout_path(order.order_id);
    let sandbox_settings = CoinSettings {
        enabled: true,
        origin: ORIGIN.into(),
        environment: "testing".into(),
        packages: parse_packages(PACKAGE).ok_or("package fixture")?,
    };
    let sandbox = Arc::new(CoinPurchases::new(
        h.pool.clone(),
        sandbox_settings,
        crate::TestProvider::new(&[42; 32])?,
        Arc::new(TestCoinHost(h.pool.clone())),
    ));
    for (coins, stripe) in [(sandbox.clone(), false), (h.coins.clone(), true)] {
        let (app, cookie) = checkout_browser(&h.pool, coins, h.payer).await?;
        let page = app
            .clone()
            .oneshot(
                Request::get(&path)
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(page.into_body(), 65536).await?.to_vec())?;
        assert!(!html.contains("name=\"action\" value=\"pay\""));
        assert!(!html.contains("name=\"action\" value=\"fail\""));
        assert_eq!(html.contains("name=\"action\" value=\"stripe\""), stripe);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stripe_checkouts")
                .fetch_one(&h.pool)
                .await?,
            0
        );
        let (_, session) = cookie.split_once('=').ok_or("session cookie")?;
        let csrf: String = sqlx::query_scalar(
            "SELECT csrf_token FROM web_sessions WHERE account_id=$1 AND id_hash=sha256(convert_to($2,'UTF8'))",
        ).bind(h.payer).bind(session).fetch_one(&h.pool).await?;
        let post = |action: &str, token: &str| {
            Request::post(&path)
                .header("host", "oteryn.example")
                .header("origin", ORIGIN)
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={token}&action={action}")))
        };
        for action in ["pay", "fail"] {
            assert_eq!(
                app.clone().oneshot(post(action, &csrf)?).await?.status(),
                StatusCode::FORBIDDEN
            );
        }
        if stripe {
            assert_eq!(
                app.clone()
                    .oneshot(post("stripe", "wrong")?)
                    .await?
                    .status(),
                StatusCode::FORBIDDEN
            );
            let response = app.oneshot(post("stripe", &csrf)?).await?;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert!(
                response.headers()["location"]
                    .to_str()?
                    .starts_with("https://checkout.stripe.com/")
            );
        }
    }
    assert_eq!(
        h.coins.order(h.payer, order.request_id).await?.state,
        OrderState::AwaitingPayment
    );
    h.close().await
}

#[tokio::test]
async fn player_checkout_dispatches_only_unspent_stripe_coins_once() -> TestResult {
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

    let (app, cookie) = checkout_browser(&h.pool, h.coins.clone(), h.payer).await?;
    let path = checkout_path(order.order_id);
    let page = app
        .clone()
        .oneshot(
            Request::get(&path)
                .header("cookie", &cookie)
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
            .header("cookie", &cookie)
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
    refuse_refund: bool,
    refund_post_gate: Option<RefundPostGate>,
    sandbox: bool,
    merchant: Option<&'static str>,
    fail_first: Option<Timeout>,
    slow_recovery: AtomicBool,
    lose_first_refund_before_commit: bool,
    charge_disputed: AtomicBool,
    refund_account_unavailable: AtomicBool,
    show_saved_refund: AtomicBool,
    refund_conflict: bool,
    external_refund_on_post: bool,
    lose_refund_response: bool,
    list_posted_refund: bool,
    external_refunded: AtomicBool,
    external_refund_amount: Option<i64>,
    state: Mutex<RemoteState>,
}

#[derive(Default)]
struct RefundPostGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[derive(Clone, Copy)]
enum Timeout {
    BeforeCommit,
    AfterCommit,
}

#[derive(Default)]
struct RemoteState {
    refunds: Vec<(String, i64)>,
    refund_tag: Option<String>,
    refund_bodies: Vec<String>,
    refund_reads: usize,
    successful_refund: Option<Value>,
    refund_list_fields: BTreeMap<String, Value>,
    requests: Vec<(String, String)>,
    sessions: BTreeMap<String, Value>,
}

impl Transport for QualifiedRemote {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            if self.slow_recovery.load(Ordering::Relaxed)
                && (request.uri().path() == "/v1/account"
                    || (request.uri().path() == "/v1/checkout/sessions"
                        && request.method() == "POST"))
            {
                tokio::time::sleep(std::time::Duration::from_secs(7)).await;
            }
            let reply = match request.uri().path() {
                "/v1/account" => {
                    if self.refund_account_unavailable.load(Ordering::SeqCst) {
                        return Err(Error::Unavailable);
                    }
                    json!({"id": self.merchant.unwrap_or(MERCHANT)})
                }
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
                    if let Some(gate) = &self.refund_post_gate {
                        gate.entered.notify_one();
                        gate.release.notified().await;
                    }
                    let mut state = self.state.lock().map_err(|_| Error::Unavailable)?;
                    state.refunds.push((key, amount));
                    state.refund_tag = form.get("metadata[oteryn_refund]").map(ToString::to_string);
                    if self.external_refund_on_post {
                        self.external_refunded.store(true, Ordering::SeqCst);
                    }
                    state.refund_bodies.push(request.body().clone());
                    if self.charge_disputed.load(Ordering::SeqCst) {
                        return Err(Error::StripeChargeDisputed);
                    }
                    if self.refund_conflict
                        || (self.lose_first_refund_before_commit && state.refunds.len() == 1)
                    {
                        return Err(Error::Unavailable);
                    }
                    let refund = json!({"id":"re_qualified","status":if self.refuse_refund {"failed"} else {"succeeded"},"amount":amount,
                                       "currency":"pln","payment_intent":form.get("payment_intent")});
                    if self.lose_refund_response || self.list_posted_refund {
                        let mut refund = refund.clone();
                        refund["metadata"] =
                            json!({"oteryn_refund":form.get("metadata[oteryn_refund]")});
                        state.successful_refund = Some(refund);
                    }
                    if self.lose_refund_response {
                        return Err(Error::Unavailable);
                    }
                    refund
                }
                "/v1/refunds" if request.method() == "GET" => {
                    self.state
                        .lock()
                        .map_err(|_| Error::Unavailable)?
                        .refund_reads += 1;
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
                    let state = self.state.lock().map_err(|_| Error::Unavailable)?;
                    if (!self.lose_refund_response
                        || self.external_refunded.load(Ordering::SeqCst)
                        || self.show_saved_refund.load(Ordering::SeqCst))
                        && let Some(mut refund) = state.successful_refund.clone()
                    {
                        refund["charge"] = json!(charge);
                        for (key, value) in &state.refund_list_fields {
                            refund[key] = value.clone();
                        }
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

pub(crate) fn provider_for_offer_fixture(pool: PgPool) -> StripeProvider {
    let mut provider = provider(pool, Arc::new(Mock::default()), true);
    provider.merchant = Some(MERCHANT.into());
    provider
}

/// Refund offers verify that the key still belongs to the configured merchant.
pub(crate) fn provider_for_refund_offer_fixture(pool: PgPool) -> StripeProvider {
    let remote = QualifiedRemote {
        sandbox: true,
        ..Default::default()
    };
    let mut provider = provider(pool, Arc::new(remote), true);
    provider.merchant = Some(MERCHANT.into());
    provider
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
        Self::qualified_at(remote, Schema::Latest).await
    }

    async fn qualified_at(
        remote: Arc<QualifiedRemote>,
        migrations: Schema,
    ) -> TestResult<(Self, StripeProvider)> {
        let mut harness = Self::in_mode_at(0, remote.sandbox, migrations).await?;
        let mut provider = provider(harness.pool.clone(), harness.mock.clone(), remote.sandbox);
        provider.merchant = Some(MERCHANT.into());
        provider.transport = remote;
        harness.coins = harness.service(&provider)?;
        harness.app = stripe_router(harness.coins.clone(), provider.clone());
        Ok((harness, provider))
    }

    fn enable_dispute_reinstatement(&mut self, provider: &mut StripeProvider) -> TestResult {
        provider.dispute_reinstatement_enabled = true;
        self.coins = self.service(provider)?;
        self.app = stripe_router(self.coins.clone(), provider.clone());
        Ok(())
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
async fn postgres_full_stripe_refund_closes_held_capture_without_invoice() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    let timestamp = webhook::now()?;
    let mut refund = partial_reversal(&order, "full_held_refund", false, timestamp, true);
    refund["data"]["object"]["amount_refunded"] = json!(499);
    assert_eq!(
        h.deliver(&refund, StatusCode::ACCEPTED).await?["outcome"],
        "pending"
    );
    h.deliver(
        &charge_capture(&order, "full_held_capture", timestamp, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    h.assert_state(&order, OrderState::Processing, 0).await?;
    let held = h.coins.order(h.payer, order.request_id).await?;
    assert!(held.review_required && held.receipt_id.is_none());

    let mut wrong_capture = refund.clone();
    wrong_capture["id"] = json!("evt_wrong_held_capture");
    wrong_capture["data"]["object"]["id"] = json!("ch_wrong");
    h.deliver(&wrong_capture, StatusCode::UNPROCESSABLE_ENTITY)
        .await?;
    assert_eq!(
        h.journal_status("evt_wrong_held_capture").await?,
        "rejected"
    );
    assert_eq!(
        h.coins.order(h.payer, order.request_id).await?.revision,
        held.revision
    );

    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_full_held_refund").await?, "applied");
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    let stored: (String, i64, i64, i64) = sqlx::query_as(
        "SELECT i.state,
                (SELECT count(*) FROM invoices WHERE intent_id=i.id),
                (SELECT count(*) FROM wallet_operations WHERE id=i.id),
                (SELECT count(*) FROM coin_purchase_reversals
                 WHERE order_id=o.id AND kind='refund' AND outcome='fenced' AND debited=0)
         FROM coin_purchase_orders o JOIN payment_intents i ON i.id=o.payment_intent_id
         WHERE o.id=$1",
    )
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(stored, ("refunded".into(), 0, 0, 1));

    assert_eq!(h.deliver(&refund, StatusCode::OK).await?["replay"], true);
    wrong_capture["id"] = refund["id"].clone();
    h.deliver(&wrong_capture, StatusCode::CONFLICT).await?;
    h.deliver(
        &qualified_event(session(&order, "late_paid", "completed", "paid"), timestamp),
        StatusCode::OK,
    )
    .await?;
    h.run_recovery(&provider).await?;
    let restarted = h.service(&provider)?;
    let closed = restarted.order(h.payer, order.request_id).await?;
    assert_eq!(closed.state, OrderState::Refunded);
    assert_eq!(closed.code, "COIN_ORDER_REFUNDED_BEFORE_CREDIT");
    assert_eq!(closed.revision, held.revision + 1);
    assert!(!closed.review_required);
    assert_eq!(closed.receipt_id, None);
    assert_eq!(closed.checkout_url, None);
    assert!(!restarted.balance(h.payer).await?.review_required);
    assert!(matches!(
        restarted.reconcile(h.payer, order.request_id).await,
        Err(CoinError::Conflict)
    ));
    assert!(matches!(
        restarted.order(Uuid::now_v7(), order.request_id).await,
        Err(CoinError::NotFound)
    ));
    let catalogue = restarted.catalogue(h.payer, None).await?;
    assert!(catalogue.recent_orders.iter().any(|entry| {
        entry.order_id == closed.order_id
            && entry.state == OrderState::Refunded
            && !entry.review_required
            && entry.checkout_url.is_none()
    }));
    assert_held_refund_pages(&h, restarted, &closed).await?;
    h.close().await
}

async fn assert_held_refund_pages(
    h: &Harness,
    coins: Arc<CoinPurchases>,
    order: &CoinOrder,
) -> TestResult {
    let cookie = crate::account::test_session_cookie(&h.pool, h.payer).await?;
    let app = crate::coin_http::router(h.pool.clone(), Some(coins)).merge(crate::account::router(
        h.pool.clone(),
        crate::account::Flags {
            panel_premium_payments: true,
        },
    ));
    let off = crate::coin_http::router(h.pool.clone(), None)
        .merge(crate::account::router(h.pool.clone(), Default::default()));
    for (locale, label, review) in [
        ("en", "Refunded", "This order requires staff review."),
        (
            "pl",
            "Zwrócona",
            "To zamówienie wymaga sprawdzenia przez zespół.",
        ),
    ] {
        let checkout = format!("{}?lang={locale}", checkout_path(order.order_id));
        let history = format!("/{locale}/panel/payments");
        for (path, disabled) in [
            (&checkout, StatusCode::SERVICE_UNAVAILABLE),
            (&history, StatusCode::NOT_FOUND),
        ] {
            let request = || {
                Request::get(path)
                    .header("cookie", &cookie)
                    .body(Body::empty())
            };
            let page = app.clone().oneshot(request()?).await?;
            assert_eq!(page.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(page.into_body(), 65536).await?.to_vec())?;
            assert!(html.contains(&format!(">{label}</dd>")));
            assert!(!html.contains(review));
            assert!(!html.contains("name=\"refund_request\""));
            assert!(!html.contains("/payments/receipts/"));
            assert!(!html.contains(&format!("href=\"{checkout}")));
            assert_eq!(off.clone().oneshot(request()?).await?.status(), disabled);
        }
    }
    Ok(())
}

#[tokio::test]
async fn postgres_migration_closes_only_historical_unbooked_stripe_refunds() -> TestResult {
    let (h, _) = Harness::qualified_at(
        Arc::new(QualifiedRemote::default()),
        Schema::Through(20261206103040),
    )
    .await?;
    let orders = [h.new_order().await?, h.new_order().await?];
    for order in &orders {
        h.start(order).await?;
        bind_qualified_order(&h, order, true).await?;
    }
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    let mut historical = Vec::new();
    for (order, booked) in orders.iter().zip([false, true]) {
        let timestamp = webhook::now()?;
        let suffix = order.order_id.simple();
        h.deliver(
            &charge_capture(
                order,
                &format!("historical_capture_{suffix}"),
                timestamp,
                authenticated_card(),
            ),
            StatusCode::OK,
        )
        .await?;
        let held = h.coins.order(h.payer, order.request_id).await?;
        assert_eq!(held.state, OrderState::Processing);
        assert!(held.review_required && held.receipt_id.is_none());
        if booked {
            sqlx::query(
                "INSERT INTO stripe_pre_credit_refunds(order_id,request_id) VALUES ($1,$2)",
            )
            .bind(order.order_id)
            .bind(Uuid::now_v7())
            .execute(&h.pool)
            .await?;
        }
        let mut refund = partial_reversal(
            order,
            &format!("historical_refund_{suffix}"),
            false,
            timestamp,
            true,
        );
        refund["data"]["object"]["amount_refunded"] = json!(499);
        assert_eq!(
            h.deliver(&refund, StatusCode::OK).await?["outcome"],
            "applied"
        );
        let refunded = h.coins.order(h.payer, order.request_id).await?;
        assert_eq!(refunded.review_required, booked);
        // Recreate the old order snapshot and retain the actual signed inbox,
        // intent and reversal evidence produced by the webhook.
        sqlx::query(
            "UPDATE coin_purchase_orders SET state='processing', review_required=true,
                 code='COIN_ORDER_REVERSAL_REVIEW_REQUIRED' WHERE id=$1",
        )
        .bind(order.order_id)
        .execute(&h.pool)
        .await?;
        let held = h.coins.order(h.payer, order.request_id).await?;
        historical.push((held, booked));
    }

    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    oteryn_db::migrate(&h.pool).await?;
    oteryn_db::migrate(&h.pool).await?;
    for (held, booked) in historical {
        let state = if booked {
            OrderState::Processing
        } else {
            OrderState::Refunded
        };
        h.assert_state(&held, state, 0).await?;
        let migrated = h.coins.order(h.payer, held.request_id).await?;
        assert_eq!(migrated.revision, held.revision + i64::from(!booked));
        assert_eq!(migrated.review_required, booked);
        assert_eq!(migrated.receipt_id, None);
        let audits: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE target=$1
             AND action='coin_purchase.pre_credit_reversal_reconciled'",
        )
        .bind(held.order_id.to_string())
        .fetch_one(&h.pool)
        .await?;
        assert_eq!(audits, i64::from(!booked));
    }
    h.close().await
}

#[tokio::test]
async fn postgres_migration_accepts_late_partial_stripe_refund_evidence() -> TestResult {
    let (h, provider) = Harness::qualified_at(
        Arc::new(QualifiedRemote::default()),
        Schema::Through(20261218150001),
    )
    .await?;
    let orders = [h.new_order().await?, h.new_order().await?];
    let mut historical = Vec::new();
    for (order, disputed) in orders.iter().zip([false, true]) {
        h.start(order).await?;
        bind_qualified_order(&h, order, true).await?;
        let suffix = order.order_id.simple();
        let timestamp = webhook::now()?;
        let queued = partial_reversal(order, &format!("queued_{suffix}"), false, timestamp, true);
        h.deliver(&queued, StatusCode::ACCEPTED).await?;
        h.deliver(
            &charge_capture(
                order,
                &format!("capture_{suffix}"),
                timestamp,
                authenticated_card(),
            ),
            StatusCode::OK,
        )
        .await?;
        h.assert_state(order, OrderState::Processing, 0).await?;

        let mut full = partial_reversal(order, &format!("full_{suffix}"), false, timestamp, true);
        full["data"]["object"]["amount_refunded"] = json!(499);
        assert_eq!(
            h.deliver(&full, StatusCode::OK).await?["outcome"],
            "applied"
        );
        h.assert_state(order, OrderState::Refunded, 0).await?;
        // Restore the order projection left by the legacy full refund handler.
        // The signed delivery produced the intent, payment event and reversal.
        sqlx::query(
            "UPDATE coin_purchase_orders SET state='processing', review_required=true,
                 code='COIN_ORDER_REVERSAL_REVIEW_REQUIRED' WHERE id=$1",
        )
        .bind(order.order_id)
        .execute(&h.pool)
        .await?;
        h.run_recovery(&provider).await?;
        assert_eq!(
            h.journal_status(&format!("evt_queued_{suffix}")).await?,
            "applied"
        );

        let mut late =
            partial_reversal(order, &format!("late_{suffix}"), false, timestamp - 1, true);
        late["data"]["object"]["amount_refunded"] = json!(250);
        let mut wrong_capture = late.clone();
        wrong_capture["id"] = json!(format!("evt_wrong_capture_{suffix}"));
        wrong_capture["data"]["object"]["id"] = json!("ch_wrong");
        h.deliver(&wrong_capture, StatusCode::UNPROCESSABLE_ENTITY)
            .await?;
        assert_eq!(
            h.deliver(&late, StatusCode::OK).await?["outcome"],
            "applied"
        );
        if disputed {
            let loss = partial_reversal(order, &format!("loss_{suffix}"), true, timestamp, true);
            h.deliver(&loss, StatusCode::ACCEPTED).await?;
            h.run_recovery(&provider).await?;
            assert_eq!(
                h.journal_status(&format!("evt_loss_{suffix}")).await?,
                "applied"
            );
        }
        let journal: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT phase,minor_units,coins FROM coin_capture_reversals
             WHERE order_id=$1 ORDER BY phase,minor_units",
        )
        .bind(order.order_id)
        .fetch_all(&h.pool)
        .await?;
        let mut expected = vec![("refund".into(), 125, 0), ("refund".into(), 250, 0)];
        if disputed {
            expected.insert(0, ("lost".into(), 125, 0));
        }
        assert_eq!(journal, expected);
        assert_eq!(h.deliver(&full, StatusCode::OK).await?["replay"], true);
        h.assert_state(order, OrderState::Processing, 0).await?;
        historical.push((
            h.coins.order(h.payer, order.request_id).await?,
            disputed,
            full,
            late,
        ));
    }

    // Reproduce a database that already ran the original backfill with these rows.
    oteryn_db::MIGRATOR.run_to(20261218160000, &h.pool).await?;
    for (order, _, _, _) in &historical {
        h.assert_state(order, OrderState::Processing, 0).await?;
    }

    // Roll back the real migrator once, then retry through the production entry point.
    let mut attempt = h.pool.begin().await?;
    let migrator = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Owned(oteryn_db::MIGRATOR.iter().cloned().collect()),
        locking: false,
        ..sqlx::migrate::Migrator::DEFAULT
    };
    migrator.run_direct(None, attempt.as_mut(), false).await?;
    attempt.rollback().await?;
    for (order, _, _, _) in &historical {
        h.assert_state(order, OrderState::Processing, 0).await?;
    }
    oteryn_db::migrate(&h.pool).await?;
    oteryn_db::migrate(&h.pool).await?;
    h.run_recovery(&provider).await?;
    let restarted = h.service(&provider)?;
    for (held, disputed, full, late) in historical {
        assert_eq!(h.deliver(&full, StatusCode::OK).await?["replay"], true);
        assert_eq!(h.deliver(&late, StatusCode::OK).await?["replay"], true);
        let order = restarted.order(h.payer, held.request_id).await?;
        let state = if disputed {
            OrderState::Processing
        } else {
            OrderState::Refunded
        };
        h.assert_state(&order, state, 0).await?;
        assert_eq!(order.revision, held.revision + i64::from(!disputed));
        assert_eq!(order.review_required, disputed);
        assert_eq!(order.receipt_id, None);
        let stored: (String, i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT i.state, (SELECT count(*) FROM invoices WHERE intent_id=i.id),
                    (SELECT count(*) FROM wallet_operations WHERE id=i.id),
                    (SELECT count(*) FROM wallet_purchase_lots WHERE purchase_id=o.id),
                    (SELECT count(*) FROM coin_capture_reversals WHERE order_id=o.id),
                    (SELECT count(*) FROM audit_log WHERE target=o.id::text
                     AND action='coin_purchase.pre_credit_reversal_reconciled')
             FROM coin_purchase_orders o JOIN payment_intents i ON i.id=o.payment_intent_id
             WHERE o.id=$1",
        )
        .bind(order.order_id)
        .fetch_one(&h.pool)
        .await?;
        assert_eq!(
            stored,
            (
                "refunded".into(),
                0,
                0,
                0,
                2 + i64::from(disputed),
                i64::from(!disputed)
            )
        );
        if !disputed {
            assert_eq!(order.code, "COIN_ORDER_REFUNDED_BEFORE_CREDIT");
            assert_eq!(order.checkout_url, None);
            assert!(matches!(
                restarted.order(Uuid::now_v7(), order.request_id).await,
                Err(CoinError::NotFound)
            ));
            assert!(matches!(
                restarted.reconcile(h.payer, order.request_id).await,
                Err(CoinError::Conflict)
            ));
            assert!(
                restarted
                    .catalogue(h.payer, None)
                    .await?
                    .recent_orders
                    .iter()
                    .any(|entry| {
                        entry.order_id == order.order_id
                            && entry.state == state
                            && !entry.review_required
                    })
            );
            assert_held_refund_pages(&h, restarted.clone(), &order).await?;
        }
    }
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

struct CheckoutLinkHost {
    settlement: settlement::Host,
    payer: Uuid,
    other: Uuid,
}

impl crate::coin_store::CoinHost for CheckoutLinkHost {
    fn payer<'a>(
        &'a self,
        bearer: &'a str,
    ) -> crate::coin_store::HostFuture<'a, Result<Uuid, CoinError>> {
        Box::pin(async move {
            match bearer {
                "owner" => Ok(self.payer),
                "other" => Ok(self.other),
                _ => Err(CoinError::Unauthorized),
            }
        })
    }

    fn ownership(
        &self,
        payer: Uuid,
        character: Uuid,
    ) -> crate::coin_store::HostFuture<'_, crate::coin_store::Ownership> {
        self.settlement.ownership(payer, character)
    }

    fn restriction_in<'a>(
        &'a self,
        db: &'a mut sqlx::PgConnection,
        payer: Uuid,
    ) -> crate::coin_store::HostFuture<'a, Result<Option<String>, CoinError>> {
        self.settlement.restriction_in(db, payer)
    }

    fn credit_in<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'static, sqlx::Postgres>,
        key: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> crate::coin_store::HostFuture<'a, Result<(), CoinError>> {
        self.settlement.credit_in(tx, key, payer, coins)
    }

    fn reverse_in<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'static, sqlx::Postgres>,
        key: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> crate::coin_store::HostFuture<'a, Result<crate::coin_store::Debit, CoinError>> {
        self.settlement.reverse_in(tx, key, payer, coins)
    }

    fn wallet(
        &self,
        payer: Uuid,
    ) -> crate::coin_store::HostFuture<'_, Result<crate::coin_store::WalletSnapshot, CoinError>>
    {
        self.settlement.wallet(payer)
    }
}

#[tokio::test]
async fn postgres_stripe_checkout_links_follow_the_bound_merchant() -> TestResult {
    use axum::{Extension, middleware, routing::get};
    use oteryn_web::session::{BrowserSession, PrivilegeChange, SessionLayer};

    const API: &str = "/api/v1/native-account/coin-purchases";
    const NEW_MERCHANT: &str = "acct_rotated";
    let remote = Arc::new(QualifiedRemote {
        sandbox: true,
        fail_first: Some(Timeout::BeforeCommit),
        ..QualifiedRemote::default()
    });
    let (h, original) = Harness::qualified(remote.clone()).await?;
    let payer = h.payer;
    let host = Arc::new(CheckoutLinkHost {
        settlement: settlement::Host(h.pool.clone()),
        payer,
        other: Uuid::now_v7(),
    });
    let service = |provider: &StripeProvider| -> TestResult<Arc<CoinPurchases>> {
        Ok(Arc::new(
            CoinPurchases::with_stripe(
                h.pool.clone(),
                settings(provider)?,
                provider.clone(),
                host.clone(),
            )
            .with_test_maturity(),
        ))
    };
    let router = |provider: &StripeProvider| -> TestResult<Router> {
        Ok(crate::coin_http::router(
            h.pool.clone(),
            Some(service(provider)?),
        ))
    };
    let login = Router::new()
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
        ))
        .oneshot(Request::get("/fixture-session").body(Body::empty())?)
        .await?;
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = login.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("session cookie")?;
    let browser = |path: &str| {
        Request::get(path)
            .header("cookie", cookie)
            .body(Body::empty())
    };
    let get_api = |path: &str, token: &str| {
        Request::get(path)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
    };
    let first_app = router(&original)?;
    let catalogue_path = format!("{API}/catalogue");
    let catalogue = checkout_link_json(&first_app, get_api(&catalogue_path, "owner")?).await?;
    let request_id = Uuid::now_v7();
    let body = json!({
        "version": 1, "request_id": request_id, "package_id": catalogue["packages"][0]["id"],
        "quote_id": catalogue["packages"][0]["quote_id"], "character_id": null,
    });
    let create = |body: &Value| {
        Request::post(format!("{API}/orders"))
            .header("authorization", "Bearer owner")
            .body(Body::from(body.to_string()))
    };
    let order = checkout_link_json(&first_app, create(&body)?).await?;
    let order_id = Uuid::parse_str(order["order_id"].as_str().ok_or("order ID")?)?;
    let path = checkout_path(order_id);
    let status_path = format!("{API}/requests/{request_id}");
    let link = json!(format!("{ORIGIN}{path}"));
    assert_eq!(order["checkout_url"], link);
    // The first provider call times out before Stripe commits a session.
    assert!(matches!(
        service(&original)?.checkout(payer, order_id).await,
        Err(CoinError::Unavailable)
    ));
    assert_eq!(
        checkout_link_json(&first_app, get_api(&status_path, "owner")?).await?["checkout_url"],
        link
    );
    drop(first_app);
    h.run_recovery(&original).await?;

    let mut rotated = original.clone();
    rotated.merchant = Some(NEW_MERCHANT.into());
    let new_remote = Arc::new(QualifiedRemote {
        sandbox: true,
        merchant: Some(NEW_MERCHANT),
        ..QualifiedRemote::default()
    });
    rotated.transport = new_remote.clone();
    let mismatch = router(&rotated)?;
    assert!(service(&rotated)?.checkout(payer, order_id).await.is_err());
    let mut hidden = order.clone();
    hidden["checkout_url"] = Value::Null;
    assert_eq!(
        checkout_link_json(&mismatch, get_api(&status_path, "owner")?).await?,
        hidden
    );
    assert_eq!(checkout_link_json(&mismatch, create(&body)?).await?, hidden);
    let recent = checkout_link_json(&mismatch, get_api(&catalogue_path, "owner")?).await?;
    assert_eq!(recent["recent_orders"], json!([hidden]));
    assert!(!recent["packages"].as_array().ok_or("packages")?.is_empty());
    let mut conflicting = body.clone();
    conflicting["quote_id"] = json!(Uuid::now_v7());
    assert_eq!(
        mismatch
            .clone()
            .oneshot(create(&conflicting)?)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    for (path, token, expected) in [
        (status_path.as_str(), "invalid", StatusCode::UNAUTHORIZED),
        (status_path.as_str(), "other", StatusCode::NOT_FOUND),
        (
            &format!("{API}/requests/invalid"),
            "owner",
            StatusCode::BAD_REQUEST,
        ),
    ] {
        assert_eq!(
            mismatch
                .clone()
                .oneshot(get_api(path, token)?)
                .await?
                .status(),
            expected
        );
    }

    let disabled = crate::coin_http::router(h.pool.clone(), None);
    for request in [
        get_api(&status_path, "owner")?,
        create(&body)?,
        get_api(&catalogue_path, "owner")?,
        browser(&path)?,
    ] {
        let response = disabled.clone().oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!response.headers().contains_key("location"));
        assert!(to_bytes(response.into_body(), 8192).await?.is_empty());
    }

    let restored = router(&original)?;
    assert_eq!(
        checkout_link_json(&restored, get_api(&status_path, "owner")?).await?,
        order
    );
    assert_eq!(checkout_link_json(&restored, create(&body)?).await?, order);
    assert_eq!(
        checkout_link_json(&restored, get_api(&catalogue_path, "owner")?).await?["recent_orders"],
        json!([order])
    );
    assert_eq!(
        service(&original)?
            .checkout(payer, order_id)
            .await?
            .checkout_url
            .as_deref(),
        Some(format!("https://checkout.stripe.com/c/pay/{}", order_id.simple()).as_str())
    );
    let stored: (String, String, String, String) = sqlx::query_as(
        "SELECT r.merchant,r.status,s.session_id,o.checkout_url FROM stripe_checkout_requests r
         JOIN stripe_checkouts s USING(order_id) JOIN coin_purchase_orders o ON o.id=r.order_id
         WHERE r.request_key=$1",
    )
    .bind(order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(
        stored,
        (
            MERCHANT.into(),
            "bound".into(),
            format!("cs_{}", order_id.simple()),
            format!("{ORIGIN}{path}")
        )
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM coin_purchase_orders")
            .fetch_one(&h.pool)
            .await?,
        1
    );
    {
        let state = remote
            .state
            .lock()
            .map_err(|_| "original remote fixture lock")?;
        assert_eq!(state.requests.len(), 2);
        assert_eq!(state.requests[0], state.requests[1]);
        assert_eq!(state.sessions.len(), 1);
        assert!(
            new_remote
                .state
                .lock()
                .map_err(|_| "new remote fixture lock")?
                .requests
                .is_empty()
        );
    }
    h.close().await
}

async fn checkout_link_json(app: &Router, request: Request<Body>) -> TestResult<Value> {
    let response = app.clone().oneshot(request).await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 16384).await?,
    )?)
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
        remote
            .slow_recovery
            .store(matches!(failure, Timeout::AfterCommit), Ordering::Relaxed);
        let (left, right) = tokio::join!(h.run_recovery(&provider), h.run_recovery(&provider));
        left?;
        right?;
        remote.slow_recovery.store(false, Ordering::Relaxed);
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
        h.start(&order).await?;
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
async fn postgres_sandbox_sales_keep_stripe_worker_recovery_registered() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    let remote = Arc::new(QualifiedRemote {
        sandbox: true,
        fail_first: Some(Timeout::AfterCommit),
        ..QualifiedRemote::default()
    });
    let (h, _) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    assert!(matches!(
        h.coins.checkout(h.payer, order.order_id).await,
        Err(CoinError::Unavailable)
    ));
    let mut expiry = qualified_event(
        session(&order, "sandbox_overlap_recovery", "expired", "unpaid"),
        webhook::now()?,
    );
    expiry["livemode"] = json!(false);
    assert_eq!(
        h.deliver(&expiry, StatusCode::ACCEPTED).await?["outcome"],
        "pending"
    );

    let schema = h.schema.clone();
    let worker_pool = PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(schema)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?)
        .await?;

    let dir = std::env::temp_dir().join(format!("stripe-recovery-overlap-{}", Uuid::now_v7()));
    std::fs::create_dir(&dir)?;
    let key = dir.join("key");
    let webhook = dir.join("webhook");
    std::fs::write(&key, "sk_test_overlap_recovery_fixture")?;
    std::fs::write(&webhook, SECRET)?;
    let lookup = |stripe: bool| {
        let key = &key;
        let webhook = &webhook;
        move |name: &str| match name {
            "OTERYN_ENV" => Some("testing".into()),
            "OTERYN_PUBLIC_ORIGIN" => Some(ORIGIN.into()),
            "PORTAL_COIN_PURCHASES_ENABLED" | "OTERYN_PAYMENTS_ENABLED" => Some("true".into()),
            "PORTAL_COIN_PACKAGES" => Some(PACKAGE.into()),
            "OTERYN_STRIPE_ENABLED" => Some(stripe.to_string()),
            "OTERYN_STRIPE_MERCHANT_ACCOUNT" => Some(MERCHANT.into()),
            "OTERYN_STRIPE_SECRET_KEY_FILE" => Some(key.display().to_string()),
            "OTERYN_STRIPE_WEBHOOK_SECRET_FILE" => Some(webhook.display().to_string()),
            _ => None,
        }
    };
    assert!(StripeProvider::configured_checkout(h.pool.clone(), lookup(true)).is_none());
    assert!(Recovery::configured_with(worker_pool.clone(), lookup(false)).is_none());
    assert_eq!(
        h.journal_status("evt_sandbox_overlap_recovery").await?,
        "pending"
    );

    // A separately constructed worker recovers the original Session and applies
    // the journaled event without a second webhook delivery.
    let mut recovery = Recovery::configured_with(worker_pool.clone(), lookup(true))
        .ok_or("qualified Stripe recovery must register during sandbox sales")?;
    recovery.0.provider.transport = remote.clone();
    recovery.clean().await?;
    // Checkout and inbox recovery run concurrently. A claim that ran before
    // the binding committed is due again on the next pass.
    sqlx::query(
        "UPDATE stripe_verified_events SET retry_at=now()
         WHERE event_id='evt_sandbox_overlap_recovery' AND outcome='pending'",
    )
    .execute(&h.pool)
    .await?;
    recovery.clean().await?;
    assert_eq!(
        h.journal_status("evt_sandbox_overlap_recovery").await?,
        "applied"
    );
    assert_eq!(
        h.coins
            .order(h.payer, order.request_id)
            .await?
            .display_state(),
        "failed"
    );

    let mut restarted = Recovery::configured_with(worker_pool.clone(), lookup(true))
        .ok_or("Stripe recovery must register after restart")?;
    restarted.0.provider.transport = remote.clone();
    restarted.clean().await?;
    {
        let state = remote.state.lock().map_err(|_| "remote fixture lock")?;
        assert_eq!(state.requests.len(), 2);
        assert_eq!(state.requests[0], state.requests[1]);
        assert_eq!(state.sessions.len(), 1);
    }
    assert_eq!(h.deliver(&expiry, StatusCode::OK).await?["replay"], true);
    worker_pool.close().await;
    std::fs::remove_dir_all(dir)?;
    h.close().await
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
async fn postgres_round_three_capture_waits_for_database_time() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    let timestamp: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint + 3")
            .fetch_one(&h.pool)
            .await?;
    let mut capture = charge_capture(&order, "clock_skew", timestamp, authenticated_card());
    capture["account"] = json!("acct_other");
    h.deliver(&capture, StatusCode::UNAUTHORIZED).await?;
    capture["account"] = json!(MERCHANT);
    assert_eq!(
        h.deliver(&capture, StatusCode::ACCEPTED).await?["outcome"],
        "pending"
    );
    h.assert_state(&order, OrderState::AwaitingPayment, 0)
        .await?;

    let far_future = charge_capture(&order, "far_future", timestamp + 600, authenticated_card());
    h.deliver(&far_future, StatusCode::UNPROCESSABLE_ENTITY)
        .await?;
    assert_eq!(h.journal_status("evt_far_future").await?, "rejected");
    assert_eq!(h.journal_status("evt_clock_skew").await?, "pending");
    sqlx::query(
        "SELECT pg_sleep(greatest(0, $1::bigint - extract(epoch FROM clock_timestamp()))::float8)",
    )
    .bind(timestamp)
    .execute(&h.pool)
    .await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_clock_skew").await?, "applied");
    assert_eq!(h.deliver(&capture, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Paid, 100).await?;
    let captures: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM stripe_capture_evidence WHERE order_id=$1 AND captured_at=to_timestamp($2)",
    )
    .bind(order.order_id)
    .bind(timestamp as f64)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(captures, 1);
    h.close().await
}

#[tokio::test]
async fn postgres_round_three_capture_backfill_requeues_only_small_clock_skew() -> TestResult {
    let (h, provider) = Harness::qualified_at(
        Arc::new(QualifiedRemote::default()),
        Schema::Through(20261203150001),
    )
    .await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    let timestamp = webhook::now()? - 10;
    let old = charge_capture(&order, "old_clock_skew", timestamp, authenticated_card());
    h.deliver(&old, StatusCode::ACCEPTED).await?;
    bind_qualified_order(&h, &order, true).await?;
    sqlx::query(
        "UPDATE stripe_verified_events SET outcome='rejected' WHERE event_id='evt_old_clock_skew'",
    )
    .execute(&h.pool)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log(action,target,before,after,request_id,created_at)
         VALUES('stripe.payment_review','evt_old_clock_skew','null',$1,$2,to_timestamp($3))",
    )
    .bind(json!({
        "environment": &provider.environment,
        "merchant": MERCHANT,
        "type": "charge.succeeded",
        "reason": "capture_time_in_future"
    }))
    .bind(Uuid::now_v7())
    .bind((timestamp - 1) as f64)
    .execute(&h.pool)
    .await?;
    let far = charge_capture(
        &order,
        "old_far_future",
        timestamp + 600,
        authenticated_card(),
    );
    h.deliver(&far, StatusCode::UNPROCESSABLE_ENTITY).await?;

    oteryn_db::migrate(&h.pool).await?;
    assert_eq!(h.journal_status("evt_old_clock_skew").await?, "pending");
    assert_eq!(h.journal_status("evt_old_far_future").await?, "rejected");
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_old_clock_skew").await?, "applied");
    h.assert_state(&order, OrderState::Paid, 100).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_capture_backfill_uses_review_insert_time() -> TestResult {
    let (h, provider) = Harness::qualified_at(
        Arc::new(QualifiedRemote::default()),
        Schema::Through(20261203150001),
    )
    .await?;
    let timestamp = webhook::now()? - 10;
    let order = h.new_order().await?;
    let refused_order = h.new_order().await?;
    let capture = charge_capture(&order, "near_cutoff", timestamp, authenticated_card());
    let refused = charge_capture(
        &refused_order,
        "beyond_cutoff",
        timestamp,
        authenticated_card(),
    );
    for (order, delivery, review_seconds, review_nanos) in [
        (&order, &capture, timestamp - 5, 200_000_000),
        (&refused_order, &refused, timestamp - 6, 975_000_000),
    ] {
        h.start(order).await?;
        h.deliver(delivery, StatusCode::ACCEPTED).await?;
        bind_qualified_order(&h, order, true).await?;

        // Recreate an old rejection after signed intake. The capture is 5.05 s
        // ahead of transaction start. The first review is made 4.8 s before
        // the capture, the second 5.025 s before it.
        let event_id = delivery["id"].as_str().ok_or("missing event id")?;
        let review_time =
            uuid::Timestamp::from_unix(uuid::NoContext, review_seconds.try_into()?, review_nanos);
        let mut tx = h.pool.begin().await?;
        sqlx::query("UPDATE stripe_verified_events SET outcome='rejected' WHERE event_id=$1")
            .bind(event_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO audit_log(id,action,target,before,after,request_id,created_at)
             VALUES($1,'stripe.payment_review',$2,'null',$3,$4,
                    to_timestamp($5::bigint)-interval '5.05 seconds')",
        )
        .bind(Uuid::new_v7(review_time))
        .bind(event_id)
        .bind(json!({
            "environment": &provider.environment,
            "merchant": MERCHANT,
            "type": "charge.succeeded",
            "reason": "capture_time_in_future"
        }))
        .bind(Uuid::now_v7())
        .bind(timestamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    // The earlier backfill misses the capture; recovery needs the current schema.
    oteryn_db::MIGRATOR.run_to(20261205041100, &h.pool).await?;
    assert_eq!(h.journal_status("evt_near_cutoff").await?, "rejected");
    assert_eq!(h.journal_status("evt_beyond_cutoff").await?, "rejected");

    oteryn_db::migrate(&h.pool).await?;
    assert_eq!(h.journal_status("evt_near_cutoff").await?, "pending");
    assert_eq!(h.journal_status("evt_beyond_cutoff").await?, "rejected");
    h.assert_state(&order, OrderState::AwaitingPayment, 0)
        .await?;

    h.run_recovery(&provider).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_near_cutoff").await?, "applied");
    assert_eq!(h.journal_status("evt_beyond_cutoff").await?, "rejected");
    assert_eq!(h.deliver(&capture, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Paid, 100).await?;
    h.assert_state(&refused_order, OrderState::AwaitingPayment, 100)
        .await?;
    let captures: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT order_id,extract(epoch FROM captured_at)::bigint FROM stripe_capture_evidence",
    )
    .fetch_all(&h.pool)
    .await?;
    assert_eq!(captures, vec![(order.order_id, timestamp)]);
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

    // Age alone must never make a merchant-mismatch review eligible.
    sqlx::query(
        "WITH aged AS (
             UPDATE stripe_checkout_requests SET created_at=now()-interval '25 hours'
             WHERE order_id=$1 RETURNING order_id
         )
         UPDATE coin_purchase_orders o SET created_at=now()-interval '25 hours'
         FROM aged WHERE o.id=aged.order_id",
    )
    .bind(order.order_id)
    .execute(&h.pool)
    .await?;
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
    let (h, mut worker) =
        Harness::qualified_at(remote.clone(), Schema::Without(&[20261201020000])).await?;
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
async fn postgres_appeal_dispute_fixtures_are_open() -> TestResult {
    let (h, _) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    let now = webhook::now()?;
    h.deliver(
        &charge_capture(&order, "appeal_capture", now - 3, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    for (id, status) in [
        ("dp_first", "appeal_needs_response"),
        ("du_second", "appeal_under_review"),
    ] {
        let mut notice = qualified_dispute(&order, id, status, now - 1);
        notice["type"] = json!("charge.dispute.updated");
        notice["data"]["object"]["id"] = json!(id);
        h.deliver(&notice, StatusCode::OK).await?;
        let recorded: String =
            sqlx::query_scalar("SELECT status FROM stripe_dispute_revisions WHERE dispute_id=$1")
                .bind(id)
                .fetch_one(&h.pool)
                .await?;
        assert_eq!(recorded, "open");
    }
    for (name, field, value) in [
        ("unknown", "status", json!("future_status")),
        ("null_status", "status", Value::Null),
        ("null_amount", "amount", Value::Null),
        ("null_currency", "currency", Value::Null),
        ("empty_id", "id", json!("du_")),
        ("wrong_id", "id", json!("other_123")),
    ] {
        let mut bad = qualified_dispute(&order, name, "needs_response", now);
        bad["data"]["object"][field] = value;
        h.deliver(&bad, StatusCode::BAD_REQUEST).await?;
    }
    let mut created = dispute(&order, "alternate", "created", "needs_response");
    created["data"]["object"]["id"] = json!("du_alternate");
    assert!(
        webhook::parse(&serde_json::to_vec(&created)?, true)?
            .effect
            .is_some()
    );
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
async fn postgres_stripe_maturity_gates_native_issuance() -> TestResult {
    const API: &str = "/api/v1/native-account/coin-purchases";
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let app = |maturity| -> TestResult<Router> {
        let service = CoinPurchases::with_stripe(
            h.pool.clone(),
            settings(&provider)?,
            provider.clone(),
            Arc::new(TestCoinHost(h.pool.clone())),
        )
        .with_test_maturity_flag(maturity);
        Ok(crate::coin_http::router(
            h.pool.clone(),
            Some(Arc::new(service)),
        ))
    };
    let send = |app: Router, method, path: String, payer, body| async move {
        Ok::<_, Box<dyn std::error::Error>>(
            app.oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("authorization", format!("Bearer fixture-{payer}"))
                    .body(body)?,
            )
            .await?,
        )
    };
    let get_catalogue = |app| {
        send(
            app,
            "GET",
            format!("{API}/catalogue"),
            h.payer,
            Body::empty(),
        )
    };
    let off = app(false)?;
    let on = app(true)?;
    assert_eq!(
        get_catalogue(off.clone()).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let catalogue = get_catalogue(on.clone()).await?;
    assert_eq!(catalogue.status(), StatusCode::OK);
    let catalogue: Value = serde_json::from_slice(&to_bytes(catalogue.into_body(), 65536).await?)?;
    let package = &catalogue["packages"][0];
    let quote: Uuid = serde_json::from_value(package["quote_id"].clone())?;
    let request = Uuid::now_v7();
    let request_body = json!({
        "version": 1,
        "request_id": request,
        "quote_id": quote,
        "package_id": package["id"],
        "character_id": null,
    });
    let post = |app, payer| {
        send(
            app,
            "POST",
            format!("{API}/orders"),
            payer,
            Body::from(request_body.to_string()),
        )
    };
    assert_eq!(
        post(off.clone(), h.payer).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        post(on.clone(), Uuid::now_v7()).await?.status(),
        StatusCode::CONFLICT
    );

    let policy: String =
        sqlx::query_scalar("SELECT maturity_policy::text FROM coin_purchase_quotes WHERE id=$1")
            .bind(quote)
            .fetch_one(&h.pool)
            .await?;
    sqlx::query(
        "UPDATE coin_purchase_quotes SET maturity_policy=maturity_policy || '{\"trust_purchases\":0}'::jsonb
         WHERE id=$1",
    )
    .bind(quote)
    .execute(&h.pool)
    .await?;
    assert_eq!(
        post(on.clone(), h.payer).await?.status(),
        StatusCode::CONFLICT
    );
    let state: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM coin_purchase_quotes),
                (SELECT count(*) FROM coin_purchase_quotes WHERE consumed_at IS NOT NULL),
                (SELECT count(*) FROM coin_purchase_orders)",
    )
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(state, (1, 0, 0));
    sqlx::query("UPDATE coin_purchase_quotes SET maturity_policy=$2::text::jsonb WHERE id=$1")
        .bind(quote)
        .bind(policy)
        .execute(&h.pool)
        .await?;

    let placed = post(on, h.payer).await?;
    assert_eq!(placed.status(), StatusCode::OK);
    let mut placed: Value = serde_json::from_slice(&to_bytes(placed.into_body(), 65536).await?)?;
    assert!(placed["checkout_url"].is_string());
    let replay = post(off.clone(), h.payer).await?;
    assert_eq!(replay.status(), StatusCode::OK);
    // With issuance off the replay is the same order without a payment link.
    placed["checkout_url"] = Value::Null;
    assert_eq!(
        serde_json::from_slice::<Value>(&to_bytes(replay.into_body(), 65536).await?)?,
        placed
    );
    for suffix in ["orders".to_owned(), format!("requests/{request}")] {
        let response = send(
            off.clone(),
            "GET",
            format!("{API}/{suffix}"),
            h.payer,
            Body::empty(),
        )
        .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 65536).await?;
        assert!(std::str::from_utf8(&body)?.contains(&request.to_string()));
    }
    let durable: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM coin_purchase_orders WHERE request_id=$1 AND quote_id=$2),
                (SELECT count(*) FROM coin_purchase_quotes WHERE id=$2 AND consumed_at IS NOT NULL),
                (SELECT count(*) FROM stripe_checkouts)",
    )
    .bind(request)
    .bind(quote)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(durable, (1, 1, 0));
    h.close().await
}

#[tokio::test]
async fn postgres_checkout_requires_a_policy_for_the_configured_merchant() -> TestResult {
    let remote = Arc::new(QualifiedRemote::default());
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let no_policy = h.new_order().await?;
    // Recreate a stored order from before quotes carried a merchant policy.
    // Keep issuance enabled so checkout reaches the policy check.
    sqlx::query("UPDATE coin_purchase_quotes SET maturity_policy=NULL WHERE id=$1")
        .bind(no_policy.quote_id)
        .execute(&h.pool)
        .await?;
    assert!(matches!(
        h.coins.checkout(h.payer, no_policy.order_id).await,
        Err(CoinError::Conflict)
    ));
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
async fn postgres_round_three_distinct_disputes_recover_once_and_cap_principal() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    let timestamp = webhook::now()?;
    h.deliver(
        &charge_capture(&order, "multi_capture", timestamp, authenticated_card()),
        StatusCode::OK,
    )
    .await?;

    let loss = |name: &str, dispute: &str, amount: i64, debit: &str| {
        let mut notice = partial_reversal(&order, name, true, timestamp, true);
        notice["data"]["object"]["id"] = json!(dispute);
        notice["data"]["object"]["amount"] = json!(amount);
        notice["data"]["object"]["balance_transactions"] = json!([{
            "id": debit, "currency": "pln", "reporting_category": "dispute", "amount": -amount
        }]);
        notice
    };
    let first = loss("first_loss", "dp_first", 125, "txn_first");
    let second = loss("second_loss", "dp_second", 125, "txn_second");
    for (notice, id, balance) in [
        (&first, "evt_first_loss", 75),
        (&second, "evt_second_loss", 50),
    ] {
        h.deliver(notice, StatusCode::ACCEPTED).await?;
        h.run_recovery(&provider).await?;
        assert_eq!(h.journal_status(id).await?, "applied");
        assert_eq!(h.deliver(notice, StatusCode::OK).await?["replay"], true);
        h.assert_state(&order, OrderState::Paid, balance).await?;
    }
    let repeat = loss("repeat_loss", "dp_second", 125, "txn_second");
    h.deliver(&repeat, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_repeat_loss").await?, "ignored");
    let contradictory = loss("changed_loss", "dp_second", 126, "txn_second");
    h.deliver(&contradictory, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_changed_loss").await?, "rejected");
    h.assert_state(&order, OrderState::Paid, 50).await?;

    let over_cap = loss("last_over_cap", "dp_over_cap", 300, "txn_over_cap");
    h.deliver(&over_cap, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_last_over_cap").await?, "rejected");
    h.assert_state(&order, OrderState::Paid, 50).await?;

    let last = loss("last_loss", "dp_last", 249, "txn_last");
    h.deliver(&last, StatusCode::ACCEPTED).await?;
    // The conflicting revision remains eligible for delayed recovery, but
    // pending deliveries are prioritized.
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_last_loss").await?, "applied");
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    let deltas: Vec<(String, i64)> = sqlx::query_as(
        "SELECT dispute_id,coins FROM coin_capture_reversals WHERE order_id=$1 ORDER BY created_at",
    )
    .bind(order.order_id)
    .fetch_all(&h.pool)
    .await?;
    assert_eq!(
        deltas,
        [
            ("dp_first".into(), 25),
            ("dp_second".into(), 25),
            ("dp_last".into(), 50)
        ]
    );
    h.close().await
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
    use oteryn_store::{
        catalog, purchase,
        web::{Access, Buy, FutureResult},
    };
    use oteryn_wallet::{AdjustmentKind, Ledger, Refusal, WalletFlags};
    use oteryn_web::session::{SessionLayer, signed_in_session};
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

    struct CheckoutTarget {
        account: Uuid,
        character: Uuid,
        world: Uuid,
    }
    impl Access for CheckoutTarget {
        fn active(&self, account: Uuid) -> FutureResult<'_, bool> {
            Box::pin(async move { Ok(account == self.account) })
        }

        fn target<'a>(
            &'a self,
            _: &'a mut PgConnection,
            account: Uuid,
            character: Uuid,
            world: Uuid,
        ) -> FutureResult<'a, bool> {
            Box::pin(async move {
                Ok(account == self.account && character == self.character && world == self.world)
            })
        }

        fn has_purchase_target(&self, account: Uuid) -> FutureResult<'_, bool> {
            self.active(account)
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
            premium_snapshot_available: true,
            environment: "testing".into(),
            source_authority: "stripe-test".into(),
            peer_identity: "stripe-test-peer".into(),
            enabled_unit_kinds: vec!["PREMIUM_TIME".into()],
            ..Default::default()
        },
        true,
    );
    let target = CheckoutTarget {
        account: h.payer,
        character: Uuid::now_v7(),
        world: Uuid::now_v7(),
    };
    let request = purchase::PurchaseRequest {
        contract_version: 1,
        operation: "PurchaseStoreOfferV1".into(),
        source_authority: "stripe-test".into(),
        purchase_request_id: Uuid::now_v7().to_string(),
        account_id: h.payer.to_string(),
        character_id: target.character.to_string(),
        world_id: target.world.to_string(),
        catalog_revision: revision,
        offer_key: "premium-time".into(),
        currency: "COINS".into(),
        unit_price: "60".into(),
        quantity: 1,
    };
    let (_, cookie) = checkout_browser(&h.pool, h.coins.clone(), h.payer).await?;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(axum::http::header::COOKIE, cookie.parse()?);
    let session = signed_in_session(
        &SessionLayer::new(h.pool.clone()),
        &mut *h.pool.acquire().await?,
        &headers,
    )
    .await?
    .ok_or("signed-in checkout session")?;
    assert_eq!(
        store
            .buy(serde_json::to_vec(&request)?, &target, &session)
            .await,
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
    let paused = CoinPurchases::with_stripe(
        h.pool.clone(),
        CoinSettings {
            enabled: true,
            environment: provider.environment.clone(),
            origin: ORIGIN.into(),
            packages: Vec::new(),
        },
        provider,
        Arc::new(TestCoinHost(h.pool.clone())),
    )
    .with_test_maturity();
    let status = paused.order(h.payer, order.request_id).await?;
    assert_eq!(status.state, OrderState::Processing);
    assert!(status.checkout_url.is_none());
    assert!(matches!(
        paused.catalogue(h.payer, None).await,
        Err(CoinError::Unavailable)
    ));
    assert!(matches!(
        paused.reconcile(Uuid::now_v7(), order.request_id).await,
        Err(CoinError::NotFound)
    ));
    assert_eq!(
        paused.reconcile(h.payer, order.request_id).await?.state,
        OrderState::Paid
    );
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

    let remote = Arc::new(QualifiedRemote::default());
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

    let recovery = dispatch.clone().recovery(true);
    for amount in [0_i64, 200] {
        sqlx::query(
            "UPDATE outbox SET run_after=clock_timestamp()-interval '1 second',
             payload=jsonb_set(payload,'{amount,minor_units}',to_jsonb($2::bigint)) WHERE id=$1",
        )
        .bind(job.id)
        .bind(amount)
        .execute(&h.pool)
        .await?;
        assert_eq!(recovery.clean().await, Err(Error::InvalidInput.to_string()));
    }
    sqlx::query("UPDATE outbox SET run_after=clock_timestamp()-interval '1 second',payload=$2::jsonb WHERE id=$1")
        .bind(job.id)
        .bind(serde_json::from_str::<Value>(&job.payload)?)
        .execute(&h.pool)
        .await?;
    let disabled = dispatch.clone().recovery(false);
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

    sqlx::query("UPDATE outbox SET run_after=clock_timestamp()-interval '1 second' WHERE id=$1")
        .bind(job.id)
        .execute(&h.pool)
        .await?;
    let (first, second) = tokio::join!(recovery.clean(), recovery.clean());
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
async fn postgres_exhausted_undispatched_stripe_refund_recovers_original_booking() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    let remote = Arc::new(QualifiedRemote::default());
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    let timestamp = webhook::now()?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(&order, "first_refund_post", timestamp, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    let booking = h
        .coins
        .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
        .await?;
    h.assert_state(&order, OrderState::Paid, 60).await?;
    let job: Uuid = sqlx::query_scalar(
        "UPDATE outbox SET state='dead',attempts=max_attempts,
             payload=jsonb_set(payload, '{amount,minor_units}', '1')
         WHERE kind=$1 AND idempotency_key=$2 RETURNING id",
    )
    .bind(crate::refund_policy::JOB_KIND)
    .bind(order.order_id.to_string())
    .fetch_one(&h.pool)
    .await?;
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider),
    );
    let recovery = dispatch.clone().recovery(true);
    assert_eq!(recovery.clean().await, Err(Error::InvalidInput.to_string()));
    assert!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds
            .is_empty()
    );

    sqlx::query("UPDATE outbox SET payload=$2,run_after=clock_timestamp() WHERE id=$1")
        .bind(job)
        .bind(serde_json::to_value(&booking)?)
        .execute(&h.pool)
        .await?;
    assert_eq!(
        dispatch.recovery(false).clean().await,
        Err(Error::Unavailable.to_string())
    );
    assert!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds
            .is_empty()
    );
    sqlx::query("UPDATE outbox SET run_after=clock_timestamp() WHERE id=$1")
        .bind(job)
        .execute(&h.pool)
        .await?;
    let (first, second) = tokio::join!(recovery.clean(), recovery.clean());
    first?;
    second?;
    let state: (String, bool, bool) = sqlx::query_as(
        "SELECT state,attempts=max_attempts,
            NOT EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$2)
         FROM outbox WHERE id=$1",
    )
    .bind(job)
    .bind(booking.request_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(state, ("done".into(), true, true));
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds,
        [(
            format!("refund:{}", booking.intent),
            booking.amount.minor_units
        )]
    );
    let settled: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM audit_log WHERE request_id=$1
                       AND action='coin_purchase.refund_dispatched')",
    )
    .bind(booking.request_id)
    .fetch_one(&h.pool)
    .await?;
    assert!(settled);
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
            external_refund_on_post: !dead,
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
        );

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
            dispatch.clone().recovery(true).clean().await?;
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
            dispatch.clone().recovery(true).clean().await?;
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
        external_refund_on_post: true,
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

#[tokio::test]
async fn postgres_staff_dispatch_refunds_verified_stripe_capture_without_credit() -> TestResult {
    staff_pre_credit_refund_after_dispute(false).await
}

#[tokio::test]
async fn postgres_staff_pre_credit_refund_restores_from_provider_readback() -> TestResult {
    staff_pre_credit_refund_after_dispute(true).await
}

async fn staff_pre_credit_refund_after_dispute(restored: bool) -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let remote = Arc::new(QualifiedRemote::default());
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    let now = webhook::now()?;
    h.deliver(
        &charge_capture(&order, "staff_precredit", now - 14, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    let current = h.coins.order(h.payer, order.request_id).await?;
    assert_eq!(current.state, OrderState::Processing);
    assert!(current.review_required && current.receipt_id.is_none());
    let intent: Uuid =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider.clone()),
    );
    // A won dispute no longer blocks the refund.
    let open = qualified_dispute(&order, "staff_open_dispute", "needs_response", now - 13);
    h.deliver(&open, StatusCode::OK).await?;
    let mut tx = h.pool.begin().await?;
    assert!(matches!(
        dispatch.preview_in(&mut tx, intent, None).await,
        Err(crate::refund_policy::Refusal::UnavailablePurchase)
    ));
    tx.rollback().await?;
    let win = qualified_dispute(&order, "staff_won_dispute", "won", now - 12);
    h.deliver(&win, StatusCode::OK).await?;
    let request = Uuid::now_v7();
    let actor = Uuid::now_v7();
    for (dispute_id, initial, terminal, timestamp) in [
        ("dp_staff_open", "needs_response", "prevented", now - 8),
        (
            "dp_staff_inquiry",
            "warning_needs_response",
            "withdrawn",
            now - 6,
        ),
    ] {
        let mut opened = qualified_dispute(&order, dispute_id, initial, timestamp);
        opened["type"] = json!("charge.dispute.created");
        opened["data"]["object"]["id"] = json!(dispute_id);
        h.deliver(&opened, StatusCode::OK).await?;
        let mut tx = h.pool.begin().await?;
        assert_eq!(
            dispatch.preview_in(&mut tx, intent, None).await,
            Err(crate::refund_policy::Refusal::UnavailablePurchase)
        );
        assert_eq!(
            dispatch
                .queue_in(&mut tx, intent, request, None, actor, None)
                .await,
            Err(crate::refund_policy::Refusal::UnavailablePurchase)
        );
        tx.rollback().await?;
        let mut closed = qualified_dispute(
            &order,
            &format!("{dispute_id}_closed"),
            terminal,
            timestamp + 1,
        );
        closed["data"]["object"]["id"] = json!(dispute_id);
        h.deliver(&closed, StatusCode::OK).await?;
        assert_eq!(h.deliver(&opened, StatusCode::OK).await?["replay"], true);
    }
    let mut tx = h.pool.begin().await?;
    let quote = dispatch.preview_in(&mut tx, intent, None).await?;
    assert_eq!((quote.coins, quote.amount.minor_units), (0, 499));
    assert!(
        dispatch
            .preview_in(&mut tx, intent, Some(100))
            .await
            .is_err()
    );
    assert!(
        dispatch
            .queue_in(&mut tx, intent, request, None, actor, Some(h.payer))
            .await
            .is_err()
    );
    dispatch
        .queue_in(&mut tx, intent, request, None, actor, None)
        .await?;
    tx.commit().await?;
    let mut tx = h.pool.begin().await?;
    let replay = dispatch
        .queue_in(&mut tx, intent, request, None, actor, None)
        .await?;
    assert_eq!(replay.request_id, request);
    tx.commit().await?;
    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    assert!(matches!(
        h.coins.reconcile(h.payer, order.request_id).await,
        Err(CoinError::Conflict)
    ));
    let cookie = crate::account::test_session_cookie(&h.pool, h.payer).await?;
    let panel = crate::account::router(
        h.pool.clone(),
        crate::account::Flags {
            panel_premium_payments: true,
        },
    );
    let history = async |lang: &str, label: &str| -> TestResult {
        let response = panel
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/panel/payments"))
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(label));
        assert!(!html.contains("/payments/receipts/"));
        assert!(!html.contains(&checkout_path(order.order_id)));
        Ok(())
    };
    history("en", "Refund queued").await?;
    history("pl", "Zwrot oczekuje na realizację").await?;
    let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(jobs.len(), 1);
    drop(dispatch);
    let worker = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider.clone()),
    );
    let intervening =
        qualified_dispute(&order, "staff_intervening_open", "needs_response", now - 2);
    h.deliver(&intervening, StatusCode::OK).await?;
    assert!(matches!(
        worker.deliver(&jobs[0]).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds
            .len(),
        0
    );
    let closed = qualified_dispute(&order, "staff_intervening_closed", "prevented", now - 1);
    h.deliver(&closed, StatusCode::OK).await?;
    assert!(oteryn_db::outbox::finish(&h.pool, &jobs[0], Some("dispute open"), false).await?);
    sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
        .bind(jobs[0].id)
        .execute(&h.pool)
        .await?;
    let retry = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(retry.len(), 1);
    assert_eq!(
        (retry[0].id, retry[0].attempts),
        (jobs[0].id, jobs[0].attempts + 1)
    );
    if restored {
        // The database snapshot has the booking but predates the POST. Stripe
        // still knows the tagged payout that occurred after the snapshot.
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .successful_refund = Some(json!({
            "id":"re_precredit_restore","status":"succeeded","amount":499,"currency":"pln",
            "payment_intent":pi(&order),"metadata":{"oteryn_refund":request}
        }));
    }
    drop(worker);
    let restarted = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider),
    );
    restarted.deliver(&retry[0]).await?;
    restarted.deliver(&retry[0]).await?;
    assert!(oteryn_db::outbox::finish(&h.pool, &retry[0], None, false).await?);
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    let settled = [h.coins.order(h.payer, order.request_id).await?];
    assert_eq!(h.coins.order_history(h.payer, true, None).await?.0, settled);
    assert_eq!(
        h.coins.catalogue(h.payer, None).await?.recent_orders,
        settled
    );
    history("en", "Refunded").await?;
    history("pl", "Zwrócona").await?;
    let recorded: (String, bool, Option<Uuid>) = sqlx::query_as(
        "SELECT i.state,o.review_required,o.receipt_id
         FROM payment_intents i JOIN coin_purchase_orders o ON o.payment_intent_id=i.id
         WHERE i.id=$1",
    )
    .bind(intent)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(recorded, ("refunded".into(), false, None));
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds
            .len(),
        usize::from(!restored)
    );
    h.close().await
}

#[tokio::test]
async fn postgres_staff_pre_credit_refund_refuses_retained_dispute_loss_after_closure() -> TestResult
{
    use crate::refund_policy::{Dispatch, Refusal};

    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    let now = webhook::now()?;
    h.deliver(
        &charge_capture(
            &order,
            "precredit_loss_capture",
            now - 4,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    let mut lost = partial_reversal(&order, "precredit_loss", true, now - 3, true);
    lost["data"]["object"]["balance_transactions"] = json!([{
        "id":"txn_precredit_loss","currency":"pln","reporting_category":"dispute","amount":-125
    }]);
    h.deliver(&lost, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    let current = h.coins.order(h.payer, order.request_id).await?;
    assert_eq!(current.state, OrderState::Processing);
    assert!(current.review_required && current.receipt_id.is_none());
    let mut withdrawn = qualified_dispute(&order, "precredit_loss_closed", "withdrawn", now - 1);
    withdrawn["data"]["object"]["amount"] = json!(125);
    h.deliver(&withdrawn, StatusCode::OK).await?;
    let (intent, retained): (Uuid, i64) = sqlx::query_as(
        "SELECT payment_intent_id,
                (SELECT sum(minor_units)::bigint FROM coin_capture_reversals
                 WHERE order_id=o.id AND phase='lost')
         FROM coin_purchase_orders o WHERE id=$1",
    )
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(retained, 125);

    let dispatch =
        Dispatch::for_checkout(h.pool.clone(), provider.environment.clone(), Some(provider));
    let mut tx = h.pool.begin().await?;
    assert_eq!(
        dispatch.preview_in(&mut tx, intent, None).await,
        Err(Refusal::UnavailablePurchase)
    );
    assert_eq!(
        dispatch
            .queue_in(&mut tx, intent, Uuid::now_v7(), None, Uuid::now_v7(), None)
            .await,
        Err(Refusal::UnavailablePurchase)
    );
    tx.commit().await?;
    assert!(oteryn_db::outbox::claim(&h.pool, 5, 60).await?.is_empty());
    h.close().await
}

#[tokio::test]
async fn postgres_refused_pre_credit_then_wallet_refund() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let remote = Arc::new(QualifiedRemote {
        refuse_refund: true,
        ..Default::default()
    });
    let (h, provider) = Harness::qualified(remote).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    h.deliver(
        &charge_capture(
            &order,
            "refused_pre_credit",
            webhook::now()?,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    let intent: Uuid =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider),
    );
    let mut tx = h.pool.begin().await?;
    let booking = dispatch
        .queue_in(&mut tx, intent, Uuid::now_v7(), None, Uuid::now_v7(), None)
        .await?;
    assert_eq!(booking.coins, 0);
    tx.commit().await?;
    let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(jobs.len(), 1);
    dispatch.deliver(&jobs[0]).await?;
    assert!(oteryn_db::outbox::finish(&h.pool, &jobs[0], None, false).await?);
    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    h.coins.reconcile(h.payer, order.request_id).await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;
    let request = Uuid::now_v7();
    let mut tx = h.pool.begin().await?;
    dispatch
        .queue_in(&mut tx, intent, request, Some(20), h.payer, Some(h.payer))
        .await?;
    tx.rollback().await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;
    let original: String =
        sqlx::query_scalar("SELECT idempotency_key FROM outbox WHERE id=$1 AND state='done'")
            .bind(jobs[0].id)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(original, order.order_id.to_string());
    h.coins
        .refund_order(h.payer, order.order_id, request, 20)
        .await?;
    h.assert_state(&order, OrderState::Paid, 80).await?;
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM outbox WHERE kind='payments.coin_refund' AND state='pending'
         AND payload->>'order'=$1 AND payload->>'request_id'=$2 AND payload->>'coins'='20'",
    )
    .bind(order.order_id.to_string())
    .bind(request.to_string())
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(pending, 1);
    h.close().await
}

#[tokio::test]
async fn postgres_exhausted_pre_credit_refund_recovers_first_attempt_or_existing_refund()
-> TestResult {
    use oteryn_db::outbox::Cleanup;

    for already_refunded in [false, true] {
        let remote = Arc::new(QualifiedRemote {
            external_refunded: AtomicBool::new(already_refunded),
            ..Default::default()
        });
        let (h, provider) = Harness::qualified(remote.clone()).await?;
        let order = h.new_order().await?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
            .bind(h.payer)
            .execute(&h.pool)
            .await?;
        h.deliver(
            &charge_capture(
                &order,
                "exhausted_pre_credit",
                webhook::now()?,
                authenticated_card(),
            ),
            StatusCode::OK,
        )
        .await?;
        let intent: Uuid =
            sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
                .bind(order.order_id)
                .fetch_one(&h.pool)
                .await?;
        let dispatch = crate::refund_policy::Dispatch::for_checkout(
            h.pool.clone(),
            provider.environment.clone(),
            Some(provider),
        );
        let mut tx = h.pool.begin().await?;
        let booking = dispatch
            .queue_in(&mut tx, intent, Uuid::now_v7(), None, Uuid::now_v7(), None)
            .await?;
        assert_eq!(booking.coins, 0);
        let job: Uuid = sqlx::query_scalar(
            "UPDATE outbox SET state='dead',attempts=max_attempts WHERE idempotency_key=$1 RETURNING id",
        )
        .bind(order.order_id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if already_refunded {
            // An independent cumulative Stripe refund closes the uncredited
            // order while the original booking is still waiting for recovery.
            let now = webhook::now()?;
            let partial = partial_reversal(&order, "pre_credit_external_partial", false, now, true);
            h.deliver(&partial, StatusCode::OK).await?;
            let mut full = partial_reversal(&order, "pre_credit_external_full", false, now, true);
            full["data"]["object"]["amount_refunded"] = json!(499);
            h.deliver(&full, StatusCode::OK).await?;
        }
        let before = h.coins.order(h.payer, order.request_id).await?;
        if already_refunded {
            assert_eq!(before.state, OrderState::Refunded);
        }
        if !already_refunded {
            // Without permission to start a first POST, readback alone leaves it dead.
            assert!(dispatch.clone().recovery(false).clean().await.is_err());
            sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
                .bind(job)
                .execute(&h.pool)
                .await?;
        }
        dispatch.recovery(true).clean().await?;
        sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
            .bind(h.payer)
            .execute(&h.pool)
            .await?;
        h.assert_state(&order, OrderState::Refunded, 0).await?;
        let saved: (String, bool, String) = sqlx::query_as(
            "SELECT j.state,j.attempts=j.max_attempts,p.outcome
             FROM outbox j JOIN stripe_pre_credit_refunds p ON p.order_id::text=j.idempotency_key
             WHERE j.id=$1",
        )
        .bind(job)
        .fetch_one(&h.pool)
        .await?;
        let disposition = if already_refunded {
            "superseded"
        } else {
            "paid"
        };
        assert_eq!(saved, ("done".into(), true, disposition.into()));
        if already_refunded {
            assert_eq!(h.coins.order(h.payer, order.request_id).await?, before);
        }
        assert_eq!(
            remote
                .state
                .lock()
                .map_err(|_| "remote fixture lock")?
                .refunds
                .len(),
            usize::from(!already_refunded),
        );
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_round_two_final_voluntary_refund_settles_cumulative_principal() -> TestResult {
    use crate::refund_policy::{Dispatch, Refusal};

    for (external_minor, dispute_loss) in [(125, false), (126, false), (125, true)] {
        let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
        let order = h.new_order().await?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        let timestamp = webhook::now()?;
        h.deliver(
            &charge_capture(&order, "final_capture", timestamp, authenticated_card()),
            StatusCode::OK,
        )
        .await?;
        let mut partial = partial_reversal(&order, "final_external", dispute_loss, timestamp, true);
        if dispute_loss {
            partial["data"]["object"]["balance_transactions"] = json!([{
                "id":"txn_final_loss","currency":"pln","reporting_category":"dispute",
                "amount":-125,"fee":75,"net":-200
            }]);
            h.deliver(&partial, StatusCode::ACCEPTED).await?;
            h.run_recovery(&provider).await?;
        } else {
            partial["data"]["object"]["amount_refunded"] = json!(external_minor);
            h.deliver(&partial, StatusCode::OK).await?;
        }
        let target = if dispute_loss {
            OrderState::Chargeback
        } else {
            OrderState::Refunded
        };
        h.assert_state(&order, OrderState::Paid, 75).await?;
        assert!(matches!(
            h.coins
                .refund_order(h.payer, order.order_id, Uuid::now_v7(), 76)
                .await,
            Err(Refusal::ExceedsUnspent { available: 75 })
        ));
        assert!(matches!(
            h.coins
                .refund_order(Uuid::now_v7(), order.order_id, Uuid::now_v7(), 75)
                .await,
            Err(Refusal::UnavailablePurchase)
        ));
        let refund = h
            .coins
            .refund_order(h.payer, order.order_id, Uuid::now_v7(), 75)
            .await?;
        assert_eq!(refund.amount.minor_units, 499 - external_minor);
        let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
        assert_eq!(jobs.len(), 1);
        let dispatch =
            Dispatch::for_checkout(h.pool.clone(), provider.environment.clone(), Some(provider));
        let mut forged = jobs[0].clone();
        let mut wrong = refund.clone();
        wrong.amount.minor_units += 1;
        forged.payload = serde_json::to_string(&wrong)?;
        assert!(matches!(
            dispatch.deliver(&forged).await,
            Err(Error::InvalidInput)
        ));
        dispatch.deliver(&jobs[0]).await?;
        dispatch.deliver(&jobs[0]).await?;
        h.assert_state(&order, target, 0).await?;
        let state: String = sqlx::query_scalar("SELECT state FROM payment_intents WHERE id=$1")
            .bind(refund.intent)
            .fetch_one(&h.pool)
            .await?;
        assert_eq!(state, target.as_str());

        let mut full = partial_reversal(&order, "final_total", false, timestamp, true);
        full["data"]["object"]["amount_refunded"] = json!(if dispute_loss {
            refund.amount.minor_units
        } else {
            499
        });
        assert_eq!(
            h.deliver(&full, StatusCode::OK).await?["outcome"],
            "ignored"
        );
        assert_eq!(h.deliver(&full, StatusCode::OK).await?["replay"], true);
        h.assert_state(&order, target, 0).await?;
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_round_three_refund_job_waits_for_its_environment_and_merchant() -> TestResult {
    use oteryn_db::outbox::{CoinRefundScope, claim_with_coin_refund_scope};

    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote {
        sandbox: true,
        ..Default::default()
    }))
    .await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, false).await?;
    let mut capture = charge_capture(
        &order,
        "scope_capture",
        webhook::now()?,
        authenticated_card(),
    );
    capture["livemode"] = json!(false);
    h.deliver(&capture, StatusCode::OK).await?;
    let refund = h
        .coins
        .refund_order(h.payer, order.order_id, Uuid::now_v7(), 100)
        .await?;
    let budget = std::time::Duration::from_secs(5);
    let mut wrong_merchant = provider.clone();
    wrong_merchant.merchant = Some("acct_other".into());
    let wrong_dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        wrong_merchant.environment.clone(),
        Some(wrong_merchant),
    );
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider),
    );
    for scope in [
        CoinRefundScope {
            environment: "testing".into(),
            merchant: None,
        },
        wrong_dispatch.claim_scope(),
    ] {
        assert!(
            claim_with_coin_refund_scope(&h.pool, 5, 60, budget, &[], Some(&scope))
                .await?
                .is_empty()
        );
    }
    let attempts: i32 =
        sqlx::query_scalar("SELECT attempts FROM outbox WHERE kind=$1 AND idempotency_key=$2")
            .bind(crate::refund_policy::JOB_KIND)
            .bind(order.order_id.to_string())
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(attempts, 0);
    let jobs =
        claim_with_coin_refund_scope(&h.pool, 5, 60, budget, &[], Some(&dispatch.claim_scope()))
            .await?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].attempts, 1);
    assert_eq!(
        serde_json::from_str::<crate::refund_policy::Refund>(&jobs[0].payload)?,
        refund
    );
    assert!(wrong_dispatch.deliver(&jobs[0]).await.is_err());
    let attempted: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM audit_log WHERE request_id=$1 AND action='coin_purchase.refund_attempted')",
    )
    .bind(refund.request_id)
    .fetch_one(&h.pool)
    .await?;
    assert!(!attempted);
    dispatch.deliver(&jobs[0]).await?;
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_round_two_incremental_debt_is_projected_and_archived_on_release() -> TestResult {
    use crate::coin_store::{outstanding_debt, purchase_hold, release_purchase_hold_in};

    let (h, _) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    let timestamp = webhook::now()?;
    h.deliver(
        &charge_capture(&order, "hold_capture", timestamp, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    h.deliver(
        &partial_reversal(&order, "hold_first", false, timestamp, true),
        StatusCode::OK,
    )
    .await?;
    h.assert_state(&order, OrderState::Paid, 75).await?;
    let mut tx = h.pool.begin().await?;
    assert!(purchase_hold(&mut tx, h.payer).await?.is_none());
    TestCoinHost(h.pool.clone())
        .ledger()
        .adjust_in(
            &mut tx,
            Uuid::now_v7(),
            h.payer,
            -70,
            h.payer,
            "fixture coin use",
        )
        .await?;
    tx.commit().await?;

    let mut increment = partial_reversal(&order, "hold_increment", false, timestamp, true);
    increment["data"]["object"]["amount_refunded"] = json!(250);
    h.deliver(&increment, StatusCode::OK).await?;
    let mut tx = h.pool.begin().await?;
    let debt = outstanding_debt(&mut tx, h.payer).await?;
    assert!(debt > 0);
    let hold = purchase_hold(&mut tx, h.payer)
        .await?
        .ok_or("incremental hold missing")?;
    assert_eq!(hold.order_id, order.order_id);
    assert_eq!(hold.debt_coins, debt);
    assert!(
        release_purchase_hold_in(&mut tx, h.payer, h.payer, Uuid::now_v7(), "stale hold")
            .await?
            .is_none()
    );
    let released = release_purchase_hold_in(&mut tx, h.payer, h.payer, hold.hold_id, "reviewed")
        .await?
        .ok_or("hold release missing")?;
    assert_eq!(released.debt_coins, debt);
    assert_eq!(outstanding_debt(&mut tx, h.payer).await?, debt);
    tx.commit().await?;
    let archived: i64 =
        sqlx::query_scalar("SELECT debt_coins FROM coin_purchase_hold_releases WHERE hold_id=$1")
            .bind(hold.hold_id)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(archived, debt);
    h.close().await
}

#[tokio::test]
async fn postgres_round_two_stripe_settles_existing_order_without_sale_catalogue() -> TestResult {
    let (mut h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;

    let mut settlement = settings(&provider)?;
    settlement.packages.clear();
    let coins = Arc::new(
        CoinPurchases::with_stripe(
            h.pool.clone(),
            settlement,
            provider.clone(),
            Arc::new(settlement::Host(h.pool.clone())),
        )
        .with_test_maturity(),
    );
    assert!(matches!(
        coins.catalogue(h.payer, None).await,
        Err(CoinError::Unavailable)
    ));
    let held = h.new_order().await?;
    h.start(&held).await?;
    bind_qualified_order(&h, &held, true).await?;
    h.app = stripe_router(coins.clone(), provider);
    let capture = charge_capture(
        &order,
        "paused_checkout_capture",
        webhook::now()?,
        authenticated_card(),
    );
    let response = h
        .app
        .clone()
        .oneshot(
            Request::post(PATH)
                .header("stripe-signature", "bad")
                .body(Body::from(serde_json::to_vec(&capture)?))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    h.assert_state(&order, OrderState::AwaitingPayment, 0)
        .await?;
    assert_eq!(
        h.deliver(&capture, StatusCode::OK).await?["outcome"],
        "applied"
    );
    h.assert_state(&order, OrderState::Paid, 100).await?;

    sqlx::query(
        "INSERT INTO coin_purchase_holds(account_id,order_id,reason)
         VALUES($1,$2,'reversal_insufficient_balance')",
    )
    .bind(h.payer)
    .bind(held.order_id)
    .execute(&h.pool)
    .await?;
    let capture = charge_capture(
        &held,
        "paused_checkout_held_capture",
        webhook::now()?,
        authenticated_card(),
    );
    assert_eq!(
        h.deliver(&capture, StatusCode::OK).await?["outcome"],
        "applied"
    );
    h.assert_state(&held, OrderState::Processing, 100).await?;
    assert!(matches!(
        coins.reconcile(h.payer, held.request_id).await,
        Err(CoinError::Conflict)
    ));
    sqlx::query("DELETE FROM coin_purchase_holds WHERE account_id=$1 AND order_id=$2")
        .bind(h.payer)
        .bind(held.order_id)
        .execute(&h.pool)
        .await?;
    assert_eq!(
        coins.reconcile(h.payer, held.request_id).await?.state,
        OrderState::Paid
    );
    h.assert_state(&held, OrderState::Paid, 200).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_round_three_restored_refund_and_dead_ack_use_durable_evidence() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    let remote = Arc::new(QualifiedRemote::default());
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(
            &order,
            "restored_capture",
            webhook::now()?,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    let booking = h
        .coins
        .refund_order(h.payer, order.order_id, Uuid::now_v7(), 30)
        .await?;
    let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider),
    );
    let observed = |amount| {
        json!({
            "id":"re_before_restore","status":"succeeded","amount":amount,
            "currency":"pln","payment_intent":pi(&order),
            "metadata":{"oteryn_refund":booking.request_id}
        })
    };
    remote
        .state
        .lock()
        .map_err(|_| "remote fixture lock")?
        .successful_refund = Some(observed(booking.amount.minor_units + 1));
    assert!(matches!(
        dispatch.deliver(job).await,
        Err(Error::Unavailable)
    ));
    remote
        .state
        .lock()
        .map_err(|_| "remote fixture lock")?
        .successful_refund = Some(observed(booking.amount.minor_units));
    dispatch.deliver(job).await?;
    h.assert_state(&order, OrderState::Paid, 70).await?;
    let actions: Vec<String> =
        sqlx::query_scalar("SELECT action FROM audit_log WHERE request_id=$1 ORDER BY action")
            .bind(booking.request_id)
            .fetch_all(&h.pool)
            .await?;
    assert_eq!(
        actions,
        [
            "coin_purchase.refund_dispatched",
            "coin_purchase.refund_queued"
        ]
    );

    // Simulate a crash after settlement and before acknowledging the last lease.
    sqlx::query(
        "UPDATE outbox SET state='dead',attempts=max_attempts,leased_until=NULL WHERE id=$1",
    )
    .bind(job.id)
    .execute(&h.pool)
    .await?;
    remote
        .state
        .lock()
        .map_err(|_| "remote fixture lock")?
        .successful_refund = Some(observed(booking.amount.minor_units + 1));
    dispatch.clean().await?;
    let state: String = sqlx::query_scalar("SELECT state FROM outbox WHERE id=$1")
        .bind(job.id)
        .fetch_one(&h.pool)
        .await?;
    assert_eq!(state, "done");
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
async fn postgres_round_three_open_disputes_gate_booking_and_won_disputes_release_dead_refunds()
-> TestResult {
    use crate::refund_policy::{Dispatch, Refusal};
    use oteryn_db::outbox::Cleanup;

    for already_booked in [false, true] {
        let remote = Arc::new(QualifiedRemote::default());
        let (h, provider) = Harness::qualified(remote.clone()).await?;
        let order = h.new_order().await?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        let timestamp = webhook::now()?;
        h.deliver(
            &charge_capture(&order, "open_capture", timestamp, authenticated_card()),
            StatusCode::OK,
        )
        .await?;
        let booking = if already_booked {
            Some(
                h.coins
                    .refund_order(h.payer, order.order_id, Uuid::now_v7(), 30)
                    .await?,
            )
        } else {
            None
        };
        let mut open = partial_reversal(&order, "active_dispute", true, timestamp, true);
        open["type"] = json!("charge.dispute.created");
        open["data"]["object"]["status"] = json!("needs_response");
        h.deliver(&open, StatusCode::OK).await?;
        let dispatch =
            Dispatch::for_checkout(h.pool.clone(), provider.environment.clone(), Some(provider));
        if let Some(booking) = &booking {
            let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
            assert_eq!(jobs.len(), 1);
            assert!(matches!(
                dispatch.deliver(&jobs[0]).await,
                Err(Error::Unavailable)
            ));
            sqlx::query("UPDATE outbox SET state='dead',attempts=max_attempts,leased_until=NULL WHERE id=$1")
                .bind(jobs[0].id).execute(&h.pool).await?;
            assert!(dispatch.clean().await.is_err());
            let held: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM wallet_incoming_capacity WHERE id=$1)",
            )
            .bind(booking.request_id)
            .fetch_one(&h.pool)
            .await?;
            assert!(held);
        } else {
            assert!(matches!(
                h.coins
                    .refund_order(h.payer, order.order_id, Uuid::now_v7(), 30)
                    .await,
                Err(Refusal::UnavailablePurchase)
            ));
        }
        let mut won = open;
        won["id"] = json!("evt_dispute_won");
        won["type"] = json!("charge.dispute.closed");
        won["data"]["object"]["status"] = json!("won");
        h.deliver(&won, StatusCode::OK).await?;
        if let Some(booking) = booking {
            sqlx::query("UPDATE outbox SET run_after=now() WHERE kind=$1")
                .bind(crate::refund_policy::JOB_KIND)
                .execute(&h.pool)
                .await?;
            dispatch.clean().await?;
            h.assert_state(&order, OrderState::Paid, 100).await?;
            let restored: bool = sqlx::query_scalar(
                "SELECT NOT EXISTS (SELECT FROM wallet_incoming_capacity WHERE id=$1)
                   AND EXISTS (SELECT FROM audit_log WHERE request_id=$1 AND action='coin_purchase.refund_refused')",
            ).bind(booking.request_id).fetch_one(&h.pool).await?;
            assert!(restored);
            assert!(
                remote
                    .state
                    .lock()
                    .map_err(|_| "remote fixture lock")?
                    .refunds
                    .is_empty()
            );
        } else {
            h.coins
                .refund_order(h.payer, order.order_id, Uuid::now_v7(), 30)
                .await?;
        }
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_round_three_distinct_proved_disputes_share_the_capture_cap() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    let timestamp = webhook::now()?;
    h.deliver(
        &charge_capture(
            &order,
            "multi_dispute_capture",
            timestamp,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    for (name, amount, outcome, balance) in [
        ("first_proved", 125, "applied", 75),
        ("over_cap", 400, "rejected", 75),
        ("second_proved", 125, "applied", 50),
        ("last_proved", 249, "applied", 0),
    ] {
        let mut loss = partial_reversal(&order, name, true, timestamp, true);
        loss["data"]["object"]["id"] = json!(format!("dp_{name}"));
        loss["data"]["object"]["amount"] = json!(amount);
        loss["data"]["object"]["balance_transactions"] = json!([{
            "id":format!("txn_{name}"),"currency":"pln","reporting_category":"dispute",
            "amount":-amount,"fee":75,"net":-amount-75
        }]);
        h.deliver(&loss, StatusCode::ACCEPTED).await?;
        h.run_recovery(&provider).await?;
        assert_eq!(h.journal_status(&format!("evt_{name}")).await?, outcome);
        h.assert_state(
            &order,
            if balance == 0 {
                OrderState::Chargeback
            } else {
                OrderState::Paid
            },
            balance,
        )
        .await?;
    }
    let deltas: Vec<i64> = sqlx::query_scalar(
        "SELECT coins FROM coin_capture_reversals WHERE order_id=$1 ORDER BY created_at",
    )
    .bind(order.order_id)
    .fetch_all(&h.pool)
    .await?;
    assert_eq!(deltas, [25, 25, 50]);
    h.close().await
}

#[tokio::test]
async fn postgres_stripe_checkout_retries_verified_credit_after_wallet_space_is_freed() -> TestResult
{
    use axum::http::header;
    use oteryn_wallet::MAX_BALANCE;

    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    let ledger = TestCoinHost(h.pool.clone()).ledger();
    let unpaid = h.new_order().await?;
    ledger
        .adjust(Uuid::now_v7(), h.payer, MAX_BALANCE, h.payer, "fill wallet")
        .await?;
    let capture = charge_capture(
        &order,
        "retry_credit",
        webhook::now()? - 10,
        authenticated_card(),
    );
    h.deliver(&capture, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_retry_credit").await?, "applied");
    h.assert_state(&order, OrderState::Processing, MAX_BALANCE)
        .await?;
    let held = h.coins.order(h.payer, order.request_id).await?;
    assert!(held.review_required && held.receipt_id.is_none());
    assert!(held.checkout_url.is_none());
    assert!(h.coins.balance(h.payer).await?.review_required);

    let owner = crate::account::test_session_cookie(&h.pool, h.payer).await?;
    let stranger_id = Uuid::now_v7();
    let stranger = crate::account::test_session_cookie(&h.pool, stranger_id).await?;
    // Credit retries recheck that the browser session is still authorized.
    sqlx::query(
        "UPDATE web_sessions s SET authorization_generation=a.native_security_generation
         FROM accounts a WHERE a.id=s.account_id AND s.account_id=ANY($1)",
    )
    .bind([h.payer, stranger_id])
    .execute(&h.pool)
    .await?;
    let stranger_csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(stranger_id)
            .fetch_one(&h.pool)
            .await?;
    let account = crate::account::router(
        h.pool.clone(),
        crate::account::Flags {
            panel_premium_payments: true,
        },
    );
    let app = crate::coin_http::router(h.pool.clone(), Some(h.service(&provider)?))
        .merge(account.clone());
    let disabled = crate::coin_http::router(h.pool.clone(), None).merge(account);
    let mut other_environment = provider.clone();
    other_environment.environment = "stripe:preprod".into();
    let restored = crate::coin_http::router(h.pool.clone(), Some(h.service(&other_environment)?));
    let checkout = checkout_path(order.order_id);
    let get = |path: &str| {
        Request::get(path)
            .header(header::COOKIE, &owner)
            .body(Body::empty())
    };
    let post = |path: &str, cookie: &str, csrf: &str, action: &str| {
        Request::post(path)
            .header(header::COOKIE, cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("sec-fetch-site", "same-origin")
            .body(Body::from(format!("action={action}&_csrf={csrf}")))
    };
    let read = async |app: &Router, path: &str, status| -> TestResult<String> {
        let response = app.clone().oneshot(get(path)?).await?;
        assert_eq!(response.status(), status, "{path}");
        Ok(String::from_utf8(
            to_bytes(response.into_body(), 65536).await?.to_vec(),
        )?)
    };
    fn form_token(html: &str) -> TestResult<&str> {
        html.split_once("name=\"_csrf\" value=\"")
            .and_then(|(_, field)| field.split_once('"'))
            .map(|(token, _)| token)
            .ok_or_else(|| "missing checkout form CSRF token".into())
    }

    for (lang, label, pending) in [
        ("en", "Retry adding coins", "Processing"),
        ("pl", "Ponów dodawanie monet", "W trakcie przetwarzania"),
    ] {
        let path = format!("{checkout}?lang={lang}");
        assert!(
            !read(&disabled, &path, StatusCode::SERVICE_UNAVAILABLE)
                .await?
                .contains("retry_credit")
        );
        let history = format!("/{lang}/panel/payments");
        assert!(
            !read(&disabled, &history, StatusCode::OK)
                .await?
                .contains(&checkout)
        );
        let html = read(&app, &path, StatusCode::OK).await?;
        assert!(html.contains(&format!("<html lang=\"{lang}\">")));
        assert!(html.contains(&format!("data-payment-state>{pending}</dd>")));
        assert!(
            html.contains("value=\"retry_credit\""),
            "missing Stripe retry form in {lang}"
        );
        assert!(html.contains(label));
        assert!(!html.contains("value=\"pay\""));
        let csrf = form_token(&html)?;
        let response = app
            .clone()
            .oneshot(post(&path, &owner, csrf, "retry_credit")?)
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let restored_page = read(&restored, &path, StatusCode::OK).await?;
        assert!(!restored_page.contains("retry_credit"));
    }

    ledger
        .adjust(Uuid::now_v7(), h.payer, -200, h.payer, "free wallet space")
        .await?;
    let path = format!("{checkout}?lang=pl");
    let html = read(&app, &path, StatusCode::OK).await?;
    assert!(html.contains("value=\"retry_credit\""));
    let csrf = form_token(&html)?;
    for (router, cookie, token, action, status) in [
        (
            &disabled,
            owner.as_str(),
            csrf,
            "retry_credit",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            &restored,
            &owner,
            csrf,
            "retry_credit",
            StatusCode::NOT_FOUND,
        ),
        (
            &app,
            &owner,
            "invalid",
            "retry_credit",
            StatusCode::FORBIDDEN,
        ),
        (
            &app,
            &stranger,
            &stranger_csrf,
            "retry_credit",
            StatusCode::NOT_FOUND,
        ),
        (&app, &owner, csrf, "unknown", StatusCode::BAD_REQUEST),
        (&app, &owner, csrf, "pay", StatusCode::FORBIDDEN),
    ] {
        let response = router
            .clone()
            .oneshot(post(&path, cookie, token, action)?)
            .await?;
        assert_eq!(response.status(), status, "{action}");
    }
    h.assert_state(&order, OrderState::Processing, MAX_BALANCE - 200)
        .await?;
    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(post(&path, &owner, csrf, "retry_credit")?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], path);
    }

    assert_eq!(h.deliver(&capture, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Paid, MAX_BALANCE - 100)
        .await?;
    let balance = h.coins.balance(h.payer).await?;
    assert!(!balance.review_required);
    let paid = h.coins.order(h.payer, order.request_id).await?;
    assert!(!paid.review_required);
    assert_eq!(paid.revision, held.revision + 1);
    let receipt = paid.receipt_id.ok_or("missing receipt")?;
    assert!(
        h.coins
            .catalogue(h.payer, None)
            .await?
            .recent_orders
            .contains(&paid)
    );
    let (invoices, credits, lots, audits): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM invoices WHERE intent_id=o.payment_intent_id),
                (SELECT count(*) FROM wallet_entries WHERE operation_id=o.payment_intent_id AND available_delta=100),
                (SELECT count(*) FROM wallet_purchase_lots WHERE purchase_id=o.id AND credited=100),
                (SELECT count(*) FROM audit_log WHERE request_id=o.request_id AND actor=o.payer_account_id
                 AND action='coin_purchase.payment_reconciled')
         FROM coin_purchase_orders o WHERE id=$1",
    ).bind(order.order_id).fetch_one(&h.pool).await?;
    assert_eq!((invoices, credits, lots, audits), (1, 1, 1, 1));
    for (lang, paid) in [("en", "Paid"), ("pl", "Opłacona")] {
        let path = format!("{checkout}?lang={lang}");
        let html = read(&app, &path, StatusCode::OK).await?;
        assert!(html.contains(&format!("data-payment-state>{paid}</dd>")));
        assert!(!html.contains("retry_credit"));
        let receipt_path = format!("/{lang}/panel/payments/receipts/{receipt}");
        let history = format!("/{lang}/panel/payments");
        assert!(
            read(&app, &history, StatusCode::OK)
                .await?
                .contains(&receipt_path)
        );
        read(&app, &receipt_path, StatusCode::OK).await?;
    }

    // An older checkout review row can exist without a verified payment.
    sqlx::query(
        "UPDATE coin_purchase_orders
         SET state='processing',review_required=true,checkout_url=NULL,code=$2
         WHERE id=$1",
    )
    .bind(unpaid.order_id)
    .bind(crate::coin::REVIEW_CODE)
    .execute(&h.pool)
    .await?;
    let unpaid_path = format!("{}?stripe_return=success", checkout_path(unpaid.order_id));
    let html = read(&app, &unpaid_path, StatusCode::OK).await?;
    assert!(html.contains("This order requires staff review."));
    assert!(!html.contains("retry_credit"));
    assert_eq!(
        app.oneshot(post(&unpaid_path, &owner, csrf, "retry_credit")?)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    h.assert_state(&unpaid, OrderState::Processing, MAX_BALANCE - 100)
        .await?;
    h.close().await
}

#[tokio::test]
async fn postgres_round_three_checkout_limits_the_refund_to_its_exact_lot() -> TestResult {
    let (h, _) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(
            &order,
            "lot_form_capture",
            webhook::now()?,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    let cookie = crate::account::test_session_cookie(&h.pool, h.payer).await?;
    let app = crate::coin_http::router(h.pool.clone(), Some(h.coins.clone()));
    let page = |app: Router| {
        let request = Request::get(checkout_path(order.order_id))
            .header("cookie", &cookie)
            .body(Body::empty());
        async move {
            let response = app.oneshot(request?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            Ok::<_, Box<dyn std::error::Error>>(String::from_utf8(
                to_bytes(response.into_body(), 65536).await?.to_vec(),
            )?)
        }
    };
    assert!(page(app.clone()).await?.contains("max=\"100\""));
    for (remaining, visible) in [(20, true), (0, false)] {
        sqlx::query("UPDATE wallet_purchase_lots SET remaining=$2 WHERE purchase_id=$1")
            .bind(order.order_id)
            .bind(remaining)
            .execute(&h.pool)
            .await?;
        let html = page(app.clone()).await?;
        assert_eq!(html.contains("name=\"refund_request\""), visible);
        if visible {
            assert!(html.contains("max=\"20\""));
        }
        assert!(matches!(
            h.coins.refund_order(h.payer, order.order_id, Uuid::now_v7(), remaining+1).await,
            Err(crate::refund_policy::Refusal::ExceedsUnspent { available }) if available == remaining
        ));
    }
    h.close().await
}

#[tokio::test]
async fn postgres_round_two_refund_job_waits_for_its_provider_environment() -> TestResult {
    use oteryn_db::outbox::{CoinRefundScope, claim_with_coin_refund_scope};

    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote {
        sandbox: true,
        ..Default::default()
    }))
    .await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, false).await?;
    let mut capture = charge_capture(
        &order,
        "scope_capture",
        webhook::now()?,
        authenticated_card(),
    );
    capture["livemode"] = json!(false);
    h.deliver(&capture, StatusCode::OK).await?;
    let refund = h
        .coins
        .refund_order(h.payer, order.order_id, Uuid::now_v7(), 100)
        .await?;
    let budget = std::time::Duration::from_secs(5);
    assert!(
        claim_with_coin_refund_scope(
            &h.pool,
            5,
            60,
            budget,
            &[],
            Some(&CoinRefundScope {
                environment: "testing".into(),
                merchant: None
            })
        )
        .await?
        .is_empty()
    );
    assert!(
        claim_with_coin_refund_scope(
            &h.pool,
            5,
            60,
            budget,
            &[],
            Some(&CoinRefundScope {
                environment: provider.environment.clone(),
                merchant: Some("acct_other".into())
            })
        )
        .await?
        .is_empty()
    );
    let attempts: i32 =
        sqlx::query_scalar("SELECT attempts FROM outbox WHERE kind=$1 AND idempotency_key=$2")
            .bind(crate::refund_policy::JOB_KIND)
            .bind(order.order_id.to_string())
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(attempts, 0);
    let jobs = claim_with_coin_refund_scope(
        &h.pool,
        5,
        60,
        budget,
        &[],
        Some(&CoinRefundScope {
            environment: provider.environment.clone(),
            merchant: provider.merchant().map(str::to_owned),
        }),
    )
    .await?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].attempts, 1);
    assert_eq!(
        serde_json::from_str::<crate::refund_policy::Refund>(&jobs[0].payload)?,
        refund
    );
    crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider),
    )
    .deliver(&jobs[0])
    .await?;
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    h.close().await
}

#[tokio::test]
async fn round_three_stripe_workers_service_existing_orders_without_a_catalogue() -> TestResult {
    use crate::{order_expiry::OrderExpiry, refund_policy::Dispatch};

    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let dir = std::env::temp_dir().join(format!("stripe-pause-{}", Uuid::now_v7()));
    std::fs::create_dir(&dir)?;
    let key = dir.join("key");
    let webhook = dir.join("webhook");
    std::fs::write(&key, KEY)?;
    std::fs::write(&webhook, SECRET)?;
    let mut vars = BTreeMap::from([
        ("OTERYN_ENV", "production".to_owned()),
        ("OTERYN_PUBLIC_ORIGIN", ORIGIN.into()),
        ("OTERYN_PAYMENTS_ENABLED", "true".into()),
        ("OTERYN_STRIPE_ENABLED", "true".into()),
        ("OTERYN_REFUNDS_ENABLED", "true".into()),
        ("OTERYN_STRIPE_MERCHANT_ACCOUNT", MERCHANT.into()),
        ("OTERYN_STRIPE_SECRET_KEY_FILE", key.display().to_string()),
        (
            "OTERYN_STRIPE_WEBHOOK_SECRET_FILE",
            webhook.display().to_string(),
        ),
    ]);
    let lookup = |name: &str| vars.get(name).cloned();
    assert!(StripeProvider::configured_checkout(pool.clone(), lookup).is_none());
    assert_eq!(
        Dispatch::configured(pool.clone(), lookup)
            .ok_or("refund worker")?
            .claim_scope()
            .environment,
        "stripe:production"
    );
    assert!(Dispatch::configured_recovery(pool.clone(), lookup).is_some());
    assert!(OrderExpiry::configured(pool.clone(), lookup).is_some());
    assert!(Reconciliation::configured(pool.clone(), lookup).is_some());

    vars.remove("OTERYN_REFUNDS_ENABLED");
    let lookup = |name: &str| vars.get(name).cloned();
    assert!(Dispatch::configured(pool.clone(), lookup).is_none());
    assert!(Dispatch::configured_recovery(pool.clone(), lookup).is_some());

    vars.remove("OTERYN_STRIPE_ENABLED");
    let lookup = |name: &str| vars.get(name).cloned();
    assert!(Dispatch::configured_recovery(pool.clone(), lookup).is_none());
    assert!(OrderExpiry::configured(pool.clone(), lookup).is_none());
    assert!(Reconciliation::configured(pool, lookup).is_none());
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test]
async fn round_three_stripe_pln_catalogue_requires_provider_minimum() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let dir = std::env::temp_dir().join(format!("stripe-minimum-{}", Uuid::now_v7()));
    std::fs::create_dir(&dir)?;
    let key = dir.join("key");
    let webhook = dir.join("webhook");
    std::fs::write(&key, "sk_test_checkout_transport_fixture")?;
    std::fs::write(&webhook, SECRET)?;
    let mut vars = BTreeMap::from([
        ("OTERYN_ENV", "testing".to_owned()),
        ("OTERYN_PUBLIC_ORIGIN", ORIGIN.into()),
        ("OTERYN_PAYMENTS_ENABLED", "true".into()),
        ("OTERYN_STRIPE_ENABLED", "true".into()),
        ("OTERYN_STRIPE_MERCHANT_ACCOUNT", MERCHANT.into()),
        ("OTERYN_STRIPE_SECRET_KEY_FILE", key.display().to_string()),
        (
            "OTERYN_STRIPE_WEBHOOK_SECRET_FILE",
            webhook.display().to_string(),
        ),
    ]);
    for (minor, offered) in [(1, false), (199, false), (200, true)] {
        vars.insert(
            "PORTAL_COIN_PACKAGES",
            PACKAGE.replace("499", &minor.to_string()),
        );
        let lookup = |name: &str| vars.get(name).cloned();
        assert_eq!(
            StripeProvider::configured_checkout(pool.clone(), lookup).is_some(),
            offered,
            "{minor} PLN minor units"
        );
        let (settings, _) = StripeProvider::configured_coin_purchases(pool.clone(), lookup)
            .ok_or("existing order status remains available")?;
        assert_eq!(settings.packages.len(), usize::from(offered));
        assert!(StripeProvider::configured_settlement(pool.clone(), lookup).is_some());
    }
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test]
async fn postgres_round_three_underpriced_stripe_quote_cannot_be_consumed() -> TestResult {
    let (h, _) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let catalogue = h.coins.catalogue(h.payer, None).await?;
    let package = catalogue.packages.first().ok_or("package")?;
    let request = CoinOrderRequest {
        request_id: Uuid::now_v7(),
        package_id: package.id,
        quote_id: package.quote_id,
        character_id: None,
    };
    sqlx::query("UPDATE coin_purchase_quotes SET minor_units=199 WHERE id=$1")
        .bind(request.quote_id)
        .execute(&h.pool)
        .await?;
    assert!(matches!(
        h.coins.create_order(h.payer, &request).await,
        Err(CoinError::Conflict)
    ));
    let consumed: bool =
        sqlx::query_scalar("SELECT consumed_at IS NOT NULL FROM coin_purchase_quotes WHERE id=$1")
            .bind(request.quote_id)
            .fetch_one(&h.pool)
            .await?;
    assert!(!consumed);
    h.new_order().await?;
    h.close().await
}

#[tokio::test]
async fn postgres_round_three_fx_adjusted_dispute_recovers_only_captured_principal() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    let timestamp = webhook::now()?;
    let capture = charge_capture(&order, "fx_capture", timestamp, authenticated_card());
    h.deliver(&capture, StatusCode::OK).await?;

    let mut wrong_currency = partial_reversal(&order, "fx_wrong_currency", true, timestamp, true);
    wrong_currency["data"]["object"]["currency"] = json!("eur");
    wrong_currency["data"]["object"]["amount"] = json!(510);
    h.deliver(&wrong_currency, StatusCode::UNPROCESSABLE_ENTITY)
        .await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;

    let mut loss = partial_reversal(&order, "fx_loss", true, timestamp, true);
    loss["data"]["object"]["amount"] = json!(510);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    let wallet = TestCoinHost(h.pool.clone()).ledger();
    let mut tx = h.pool.begin().await?;
    let reserved = wallet.reserve_in(&mut tx, Uuid::now_v7(), h.payer, 1).await;
    assert!(
        matches!(
            reserved,
            Err(oteryn_wallet::Error::Refused(
                oteryn_wallet::Refusal::PurchaseEvidenceRequired
            ))
        ),
        "{reserved:?}"
    );
    tx.rollback().await?;
    h.run_recovery(&provider).await?;
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    assert_eq!(h.deliver(&loss, StatusCode::OK).await?["replay"], true);
    let recorded: (i64, i64, i64) = sqlx::query_as(
        "SELECT d.minor_units,r.minor_units,r.coins FROM stripe_dispute_revisions d
         JOIN coin_capture_reversals r USING(order_id) WHERE d.event_id='evt_fx_loss'",
    )
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(recorded, (510, 510, 100));
    h.close().await
}

#[tokio::test]
async fn postgres_round_three_mixed_pre_credit_reversal_is_terminal_without_an_invoice()
-> TestResult {
    let (mut h, mut provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    h.enable_dispute_reinstatement(&mut provider)?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    let timestamp = webhook::now()? - 10;
    let refund = partial_reversal(&order, "held_partial_refund", false, timestamp, true);
    h.deliver(&refund, StatusCode::ACCEPTED).await?;
    let capture = charge_capture(&order, "held_capture", timestamp, authenticated_card());
    h.deliver(&capture, StatusCode::OK).await?;
    h.assert_state(&order, OrderState::Processing, 0).await?;
    h.run_recovery(&provider).await?;
    h.assert_state(&order, OrderState::Processing, 0).await?;

    let mut loss = partial_reversal(&order, "held_partial_loss", true, timestamp, true);
    loss["data"]["object"]["amount"] = json!(374);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    h.assert_state(&order, OrderState::Processing, 0).await?;
    assert!(matches!(
        h.coins.reconcile(h.payer, order.request_id).await,
        Err(CoinError::Conflict)
    ));

    loss["id"] = json!("evt_held_proven_loss");
    loss["data"]["object"]["balance_transactions"] = json!([{
        "id":"txn_held_loss","currency":"pln","reporting_category":"dispute",
        "amount":-374,"fee":75,"net":-449
    }]);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    for _ in 0..2 {
        h.run_recovery(&provider).await?;
    }
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    assert_eq!(h.deliver(&loss, StatusCode::OK).await?["replay"], true);
    let stored: (String, Option<Uuid>, bool, i64) = sqlx::query_as(
        "SELECT i.state,o.receipt_id,o.review_required,
                (SELECT count(*) FROM invoices WHERE intent_id=i.id)
         FROM coin_purchase_orders o JOIN payment_intents i ON i.id=o.payment_intent_id
         WHERE o.id=$1",
    )
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(stored, ("chargeback".into(), None, false, 0));
    assert!(matches!(
        h.coins.reconcile(h.payer, order.request_id).await,
        Err(CoinError::Conflict)
    ));
    // A win removes only the dispute. Payer retry must remain available for
    // the cleared capture, with the independent partial refund still withheld.
    let now = webhook::now()?;
    let mut win = qualified_dispute(&order, "held_win", "won", now - 1);
    win["data"]["object"]["amount"] = json!(374);
    h.deliver(&win, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    let reopened = h.coins.order(h.payer, order.request_id).await?;
    assert_eq!(reopened.state, OrderState::Processing);
    assert!(reopened.review_required);
    // The earlier unproved loss gets its scheduled retry after the win and
    // becomes terminal without changing the reopened order.
    sqlx::query(
        "UPDATE stripe_verified_events SET retry_at=now() WHERE event_id='evt_held_partial_loss'",
    )
    .execute(&h.pool)
    .await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_held_partial_loss").await?, "ignored");
    let credited = h.coins.reconcile(h.payer, order.request_id).await?;
    assert_eq!(credited.state, OrderState::Paid);
    h.assert_state(&order, OrderState::Paid, 75).await?;
    h.close().await
}

fn qualified_dispute(order: &CoinOrder, id: &str, status: &str, timestamp: i64) -> Value {
    let kind = if status == "needs_response" {
        "created"
    } else {
        "closed"
    };
    let mut signed = qualified_event(dispute(order, id, kind, status), timestamp);
    signed["data"]["object"]["charge"] = json!(format!("ch_{}", order.order_id.simple()));
    signed["data"]["object"]["reason"] = json!("fraudulent");
    signed
}

#[tokio::test]
async fn postgres_dispute_win_defaults_off_and_acknowledges_without_reinstatement() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    let now = webhook::now()?;
    h.deliver(
        &charge_capture(
            &order,
            "disabled_win_capture",
            now - 10,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    let mut tx = h.pool.begin().await?;
    TestCoinHost(h.pool.clone())
        .ledger()
        .adjust_in(
            &mut tx,
            Uuid::now_v7(),
            h.payer,
            -70,
            h.payer,
            "fixture coin use",
        )
        .await?;
    tx.commit().await?;
    let loss = qualified_dispute(&order, "disabled_win_loss", "lost", now - 4);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    let before = h.coins.order(h.payer, order.request_id).await?;
    assert!(before.review_required);
    let win = qualified_dispute(&order, "disabled_win", "won", now - 1);
    assert_eq!(h.deliver(&win, StatusCode::OK).await?["outcome"], "ignored");
    h.run_recovery(&provider).await?;
    assert_eq!(h.deliver(&win, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    let after = h.coins.order(h.payer, order.request_id).await?;
    assert_eq!(after, before);
    let mut conn = h.pool.acquire().await?;
    assert_eq!(
        oteryn_wallet::outstanding_debt(&mut conn, h.payer).await?,
        70
    );
    let evidence: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM stripe_dispute_revisions WHERE order_id=$1 AND status='won'),
                (SELECT count(*) FROM stripe_dispute_reinstatements WHERE order_id=$1) +
                (SELECT count(*) FROM stripe_dispute_credit_compensations WHERE order_id=$1)",
    )
    .bind(order.order_id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(evidence, (1, 0));
    drop(conn);
    h.close().await
}

#[tokio::test]
async fn postgres_late_win_restores_coins_withheld_at_delivery_once() -> TestResult {
    let (mut h, mut provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    h.enable_dispute_reinstatement(&mut provider)?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    let now = webhook::now()?;
    let loss = partial_reversal(&order, "withheld_loss", true, now - 4, true);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    h.deliver(
        &charge_capture(&order, "withheld_capture", now - 10, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    h.run_recovery(&provider).await?;
    h.assert_state(&order, OrderState::Processing, 0).await?;
    assert_eq!(
        h.coins.reconcile(h.payer, order.request_id).await?.state,
        OrderState::Paid
    );
    h.assert_state(&order, OrderState::Paid, 75).await?;

    let mut win = qualified_dispute(&order, "withheld_win", "won", now - 1);
    win["data"]["object"]["amount"] = json!(125);
    h.deliver(&win, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;
    assert_eq!(h.deliver(&win, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Paid, 100).await?;
    let evidence: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT credited, restored_withheld,
                (SELECT coins FROM coin_capture_reversals WHERE order_id=$1 AND phase='lost'),
                (SELECT coins FROM stripe_dispute_credit_compensations WHERE order_id=$1)
         FROM wallet_purchase_lots WHERE purchase_id=$1",
    )
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(evidence, (75, 25, 0, 25));
    h.close().await
}

#[tokio::test]
async fn postgres_late_win_restores_wallet_debit_and_waives_only_its_debt() -> TestResult {
    for (spent, refunded) in [(0_i64, 0), (70, 0), (0, 25)] {
        let (mut h, mut provider) =
            Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
        h.enable_dispute_reinstatement(&mut provider)?;
        let order = h.new_order().await?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        let now = webhook::now()?;
        h.deliver(
            &charge_capture(&order, "late_win_capture", now - 10, authenticated_card()),
            StatusCode::OK,
        )
        .await?;
        if spent > 0 {
            let mut tx = h.pool.begin().await?;
            TestCoinHost(h.pool.clone())
                .ledger()
                .adjust_in(
                    &mut tx,
                    Uuid::now_v7(),
                    h.payer,
                    -spent,
                    h.payer,
                    "fixture coin use",
                )
                .await?;
            tx.commit().await?;
        }
        let loss = qualified_dispute(&order, "late_win_loss", "lost", now - 4);
        h.deliver(&loss, StatusCode::ACCEPTED).await?;
        h.run_recovery(&provider).await?;
        h.assert_state(&order, OrderState::Chargeback, 0).await?;
        let mut conn = h.pool.acquire().await?;
        assert_eq!(
            oteryn_wallet::outstanding_debt(&mut conn, h.payer).await?,
            spent
        );
        drop(conn);

        if refunded > 0 {
            h.deliver(
                &partial_reversal(&order, "late_win_refund", false, now - 3, true),
                StatusCode::OK,
            )
            .await?;
        }

        let win = qualified_dispute(&order, "late_win", "won", now - 1);
        h.deliver(&win, StatusCode::ACCEPTED).await?;
        h.run_recovery(&provider).await?;
        h.assert_state(&order, OrderState::Paid, 100 - spent - refunded)
            .await?;
        assert_eq!(h.deliver(&win, StatusCode::OK).await?["replay"], true);
        let mut conn = h.pool.acquire().await?;
        assert_eq!(
            oteryn_wallet::outstanding_debt(&mut conn, h.payer).await?,
            0
        );
        let restored: i64 =
            sqlx::query_scalar("SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1")
                .bind(order.order_id)
                .fetch_one(&mut *conn)
                .await?;
        assert_eq!(restored, 100 - spent - refunded);
        drop(conn);
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_open_dispute_refuses_new_refund_and_recovers_legacy_booking() -> TestResult {
    use crate::refund_policy::{Dispatch, Refusal};
    use oteryn_db::outbox::Cleanup;

    let remote = Arc::new(QualifiedRemote {
        refund_conflict: true,
        ..Default::default()
    });
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    let legacy = h.new_order().await?;
    let now = webhook::now()?;
    for (order, capture) in [(&order, "open_capture"), (&legacy, "legacy_capture")] {
        h.start(order).await?;
        bind_qualified_order(&h, order, true).await?;
        h.deliver(
            &charge_capture(order, capture, now - 10, authenticated_card()),
            StatusCode::OK,
        )
        .await?;
    }
    let booking = h
        .coins
        .refund_order(h.payer, legacy.order_id, Uuid::now_v7(), 40)
        .await?;
    let jobs = oteryn_db::outbox::claim(&h.pool, 1, 60).await?;
    let dispatch =
        Dispatch::for_checkout(h.pool.clone(), provider.environment.clone(), Some(provider));
    // An old provider attempt left no refund object and had no payout disposition.
    sqlx::query(
        "INSERT INTO audit_log (action,target,request_id,before,after,created_at)
         VALUES ('coin_purchase.refund_attempted',$1,$2,'null','{\"tagged\":true}',now()-interval '25 hours')",
    ).bind(legacy.order_id.to_string()).bind(booking.request_id).execute(&h.pool).await?;
    sqlx::query(
        "UPDATE outbox SET state='dead', attempts=max_attempts, leased_until=NULL WHERE id=$1",
    )
    .bind(jobs[0].id)
    .execute(&h.pool)
    .await?;
    for (order, id) in [(&order, "open_dispute"), (&legacy, "legacy_dispute")] {
        h.deliver(
            &qualified_dispute(order, id, "needs_response", now - 5),
            StatusCode::OK,
        )
        .await?;
    }
    assert!(matches!(
        h.coins
            .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
            .await,
        Err(Refusal::UnavailablePurchase)
    ));
    assert!(dispatch.clean().await.is_err());
    h.assert_state(&legacy, OrderState::Paid, 160).await?;
    sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
        .bind(jobs[0].id)
        .execute(&h.pool)
        .await?;
    h.deliver(
        &qualified_dispute(&legacy, "legacy_won", "won", now - 1),
        StatusCode::OK,
    )
    .await?;
    dispatch.clean().await?;
    h.assert_state(&legacy, OrderState::Paid, 200).await?;
    assert!(
        remote
            .state
            .lock()
            .map_err(|_| "mock poisoned")?
            .refunds
            .is_empty(),
    );
    h.close().await
}

#[tokio::test]
async fn postgres_settled_refund_recovers_after_final_lease_expires() -> TestResult {
    use crate::refund_policy::Dispatch;
    use oteryn_db::outbox::Cleanup;

    let remote = Arc::new(QualifiedRemote::default());
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(
            &order,
            "lease_capture",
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
    let jobs = oteryn_db::outbox::claim(&h.pool, 1, 60).await?;
    let mut wrong_provider = provider.clone();
    wrong_provider.merchant = Some("acct_foreign".into());
    let wrong = Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(wrong_provider),
    );
    let dispatch =
        Dispatch::for_checkout(h.pool.clone(), provider.environment.clone(), Some(provider));
    dispatch.deliver(&jobs[0]).await?;
    sqlx::query("UPDATE outbox SET attempts=max_attempts,leased_until=now()-interval '1 second' WHERE id=$1")
        .bind(jobs[0].id).execute(&h.pool).await?;
    assert!(oteryn_db::outbox::claim(&h.pool, 1, 60).await?.is_empty());
    let state = || {
        sqlx::query_scalar::<_, String>("SELECT state FROM outbox WHERE id=$1")
            .bind(jobs[0].id)
            .fetch_one(&h.pool)
    };
    assert_eq!(state().await?, "dead");
    wrong.clean().await?;
    assert_eq!(state().await?, "dead");
    dispatch.clean().await?;
    assert_eq!(state().await?, "done");
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "mock poisoned")?
            .refunds
            .len(),
        1
    );
    let restored_capacity: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$1)")
            .bind(booking.request_id)
            .fetch_one(&h.pool)
            .await?;
    assert!(!restored_capacity);
    h.close().await
}

#[test]
fn stripe_setup_guide_documents_capture_and_matching_qualification() {
    let guide = include_str!("../../../../docs/payments-stripe.md");
    for required in [
        "charge.succeeded",
        "charge.captured",
        "OTERYN_STRIPE_MERCHANT_ACCOUNT",
        "OTERYN_COIN_MATURITY_ENABLED",
        "PAYMENT_PROVIDER_QUALIFICATION.md#stripe-evidence-and-recovery-rehearsal",
    ] {
        assert!(guide.contains(required), "missing {required}");
    }
}

#[tokio::test]
async fn postgres_stripe_exhausted_undispatched_refund_settles_original_booking() -> TestResult {
    use oteryn_db::outbox::{self, Cleanup};

    let remote = Arc::new(QualifiedRemote::default());
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(
            &order,
            "exhausted_before_dispatch",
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
    h.assert_state(&order, OrderState::Paid, 60).await?;

    sqlx::query("UPDATE outbox SET attempts=max_attempts-1 WHERE kind=$1")
        .bind(crate::refund_policy::JOB_KIND)
        .execute(&h.pool)
        .await?;
    let jobs = outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    sqlx::query("UPDATE outbox SET leased_until=now() WHERE id=$1")
        .bind(job.id)
        .execute(&h.pool)
        .await?;
    assert!(outbox::claim(&h.pool, 5, 60).await?.is_empty());

    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider),
    );
    let recovery = dispatch.clone().recovery(true);
    let disabled = dispatch.recovery(false);

    sqlx::query(
        "UPDATE outbox SET payload=jsonb_set(payload,'{amount,minor_units}','198') WHERE id=$1",
    )
    .bind(job.id)
    .execute(&h.pool)
    .await?;
    assert_eq!(recovery.clean().await, Err(Error::InvalidInput.to_string()));
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refund_reads,
        0,
    );
    sqlx::query("UPDATE outbox SET payload=$2,run_after=now() WHERE id=$1")
        .bind(job.id)
        .bind(serde_json::from_str::<Value>(&job.payload)?)
        .execute(&h.pool)
        .await?;

    assert_eq!(disabled.clean().await, Err(Error::Unavailable.to_string()));
    {
        let state = remote.state.lock().map_err(|_| "remote fixture lock")?;
        assert!(state.refunds.is_empty());
        assert_eq!(state.refund_reads, 1);
    }
    sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
        .bind(job.id)
        .execute(&h.pool)
        .await?;
    let (left, right) = tokio::join!(recovery.clean(), recovery.clean());
    assert_eq!((left, right), (Ok(()), Ok(())), "recovering the dead job");
    recovery.clean().await?;
    h.assert_state(&order, OrderState::Paid, 60).await?;
    let state: (String, i32, bool, i64, i64) = sqlx::query_as(
        "SELECT state,attempts,
                EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$2),
                (SELECT count(*) FROM audit_log WHERE request_id=$2 AND action='coin_purchase.refund_attempted'),
                (SELECT count(*) FROM audit_log WHERE request_id=$2 AND action='coin_purchase.refund_dispatched')
         FROM outbox WHERE id=$1",
    )
    .bind(job.id)
    .bind(booking.request_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(state, ("done".into(), job.attempts, false, 1, 1));
    {
        let state = remote.state.lock().map_err(|_| "remote fixture lock")?;
        assert_eq!(state.refunds, [(format!("refund:{}", booking.intent), 199)]);
        assert_eq!(state.refund_tag, Some(booking.request_id.to_string()));
        // The read-only pass checked once. The first POST needs a fresh
        // provider history read to prevent duplicating a refund after restore.
        assert_eq!(state.refund_reads, 2);
    }
    h.close().await
}

fn checkout_login_fixture(pool: PgPool, payer: Uuid) -> Router {
    use axum::{Extension, middleware, routing::get};
    use oteryn_web::session::{BrowserSession, PrivilegeChange, SessionLayer};

    let sessions = SessionLayer::new(pool.clone());
    Router::new()
        .route(
            "/fixture-session",
            get(
                move |Extension(session): Extension<BrowserSession>| async move {
                    let result = async {
                        let generation = sqlx::query_scalar(
                            "SELECT native_security_generation FROM accounts WHERE id=$1",
                        )
                        .bind(payer)
                        .fetch_one(&pool)
                        .await?;
                        oteryn_web::session::rotate(
                            &session,
                            PrivilegeChange::AuthorizedLogin(payer, generation),
                        )
                        .await
                    }
                    .await;
                    result
                        .map(|_| StatusCode::OK)
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
                },
            ),
        )
        .route_layer(middleware::from_fn_with_state(
            sessions,
            oteryn_web::session::middleware,
        ))
}

#[tokio::test]
async fn player_refund_surfaces_and_booking_require_the_active_stripe_merchant() -> TestResult {
    use crate::refund_policy::Dispatch;
    use axum::Extension;

    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(
            &order,
            "merchant_bound_capture",
            webhook::now()?,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;

    let router = |provider: &StripeProvider| -> TestResult<Router> {
        let refunds = Dispatch::for_checkout(
            h.pool.clone(),
            provider.environment.clone(),
            Some(provider.clone()),
        );
        Ok(
            crate::coin_http::router(h.pool.clone(), Some(h.service(provider)?))
                .merge(crate::account::panel_router(h.pool.clone(), Some(refunds)))
                .merge(checkout_login_fixture(h.pool.clone(), h.payer))
                .layer(Extension(oteryn_web::csrf::CsrfConfig {
                    trusted_origins: vec![ORIGIN.into()],
                    ..Default::default()
                })),
        )
    };
    let current = router(&provider)?;
    let login = current
        .clone()
        .oneshot(Request::get("/fixture-session").body(Body::empty())?)
        .await?;
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = login.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?;
    let path = checkout_path(order.order_id);
    let get = async |app: &Router, path: &str| -> TestResult<String> {
        let response = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header("cookie", cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        Ok(String::from_utf8(
            to_bytes(response.into_body(), 65536).await?.to_vec(),
        )?)
    };
    assert!(get(&current, "/en/panel/payments").await?.contains(&path));
    let checkout = get(&current, &path).await?;
    assert!(checkout.contains("name=\"refund_request\""));
    let csrf = checkout
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|tail| tail.split('"').next())
        .ok_or("checkout CSRF")?;
    let request_id = Uuid::now_v7();
    let post = || {
        Request::post(&path)
            .header("host", "oteryn.example")
            .header("origin", ORIGIN)
            .header("cookie", cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&action=refund&coins=40&refund_request={request_id}"
            )))
    };

    let mut rotated = provider.clone();
    rotated.merchant = Some("acct_rotated".into());
    let rotated = router(&rotated)?;
    assert!(!get(&rotated, "/en/panel/payments").await?.contains(&path));
    assert!(
        !get(&rotated, &path)
            .await?
            .contains("name=\"refund_request\"")
    );
    assert_eq!(
        rotated.oneshot(post()?).await?.status(),
        StatusCode::NOT_FOUND
    );
    let book: (bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT FROM wallet_operations WHERE id=$1),
                EXISTS(SELECT FROM outbox WHERE kind=$2 AND idempotency_key=$3)",
    )
    .bind(request_id)
    .bind(crate::refund_policy::JOB_KIND)
    .bind(order.order_id.to_string())
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(book, (false, false));

    assert_eq!(
        current.oneshot(post()?).await?.status(),
        StatusCode::SEE_OTHER
    );
    let booked: i64 = sqlx::query_scalar("SELECT amount FROM wallet_operations WHERE id=$1")
        .bind(request_id)
        .fetch_one(&h.pool)
        .await?;
    assert_eq!(booked, -40);
    h.close().await
}

async fn seed_mature_trust_history(h: &Harness) -> TestResult {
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

    Ok(())
}

#[tokio::test]
async fn postgres_stripe_pending_dispute_rechecks_trust_for_another_purchase() -> TestResult {
    let (h, _) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    seed_mature_trust_history(&h).await?;
    let prior = h.new_order().await?;
    let trusted = h.new_order().await?;
    let held = h.new_order().await?;
    let now = webhook::now()?;

    let capture = async |order: &CoinOrder, name: &str| -> TestResult<i16> {
        h.start(order).await?;
        bind_qualified_order(&h, order, true).await?;
        let snapshot: bool = sqlx::query_scalar(
            "UPDATE coin_purchase_quotes q
             SET maturity_policy=jsonb_set(q.maturity_policy,'{trust_methods}',$2)
             FROM coin_purchase_orders o WHERE o.quote_id=q.id AND o.id=$1
             RETURNING (q.maturity_policy->>'trusted_at_quote')::bool",
        )
        .bind(order.order_id)
        .bind(json!(["stripe:card:pl:3ds_authenticated"]))
        .fetch_one(&h.pool)
        .await?;
        assert!(snapshot);
        h.deliver(
            &charge_capture(order, name, now, authenticated_card()),
            StatusCode::OK,
        )
        .await?;
        Ok(
            sqlx::query_scalar("SELECT hold_days FROM wallet_purchase_lots WHERE purchase_id=$1")
                .bind(order.order_id)
                .fetch_one(&h.pool)
                .await?,
        )
    };
    assert_eq!(capture(&prior, "pending_dispute_prior").await?, 0);

    let mut notice = qualified_event(
        dispute(&prior, "pending_wrong_capture", "created", "needs_response"),
        now,
    );
    notice["data"]["object"]["reason"] = json!("fraudulent");
    notice["data"]["object"]["charge"] = json!("ch_wrong");
    // Shared reads remain possible while application cannot write a revision.
    let mut stalled = h.pool.begin().await?;
    sqlx::query("LOCK TABLE stripe_dispute_revisions IN SHARE MODE")
        .execute(&mut *stalled)
        .await?;
    h.deliver(&notice, StatusCode::SERVICE_UNAVAILABLE).await?;
    assert_eq!(
        h.journal_status("evt_pending_wrong_capture").await?,
        "pending"
    );
    assert_eq!(capture(&trusted, "pending_dispute_unbound").await?, 0);

    notice["id"] = json!("evt_pending_bound_dispute");
    notice["data"]["object"]["charge"] = json!(format!("ch_{}", prior.order_id.simple()));
    h.deliver(&notice, StatusCode::SERVICE_UNAVAILABLE).await?;
    assert_eq!(
        h.journal_status("evt_pending_bound_dispute").await?,
        "pending"
    );
    assert_eq!(capture(&held, "pending_dispute_other").await?, 30);
    stalled.rollback().await?;
    h.close().await
}

#[tokio::test]
async fn postgres_reconciliation_separates_refund_principal_from_dispute_loss() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    struct Statements {
        charge: Value,
        dispute: Value,
    }

    impl Transport for Statements {
        fn send(&self, request: Request<String>) -> Reply<'_> {
            Box::pin(async move {
                assert_eq!(request.method(), "GET");
                let list = |data| json!({"data": data, "has_more": false});
                let reply = match request.uri().path() {
                    "/v1/account" => json!({"id": MERCHANT}),
                    "/v1/charges" => list(vec![self.charge.clone()]),
                    "/v1/disputes" => list(vec![self.dispute.clone()]),
                    "/v1/refunds" => list(vec![json!({
                        "id":"re_residual", "charge":self.charge["id"], "status":"succeeded"
                    })]),
                    "/v1/payouts" => list(vec![]),
                    _ => return Err(Error::InvalidInput),
                };
                serde_json::to_vec(&reply).map_err(|_| Error::InvalidInput)
            })
        }
    }

    let (h, mut provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    let timestamp = webhook::now()? - 7200;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    let mut loss = partial_reversal(&order, "early_proven_loss", true, timestamp, true);
    loss["data"]["object"]["balance_transactions"] = json!([{
        "id":"txn_early_loss","currency":"pln","reporting_category":"dispute",
        "amount":-125,"fee":75,"net":-200
    }]);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    h.deliver(
        &charge_capture(
            &order,
            "after_early_proven_loss",
            timestamp,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    h.run_recovery(&provider).await?;
    assert_eq!(
        h.coins.reconcile(h.payer, order.request_id).await?.state,
        OrderState::Paid
    );
    h.assert_state(&order, OrderState::Paid, 75).await?;

    let mut refund = partial_reversal(&order, "residual_cash_refund", false, timestamp + 1, true);
    refund["data"]["object"]["amount_refunded"] = json!(374);
    h.deliver(&refund, StatusCode::OK).await?;
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    let summary: (String, bool) =
        sqlx::query_as("SELECT kind,partial FROM coin_purchase_reversals WHERE order_id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(summary, ("refund".into(), false));

    let charge = format!("ch_{}", order.order_id.simple());
    let mut dispute = loss["data"]["object"].clone();
    dispute["livemode"] = json!(true);
    provider.transport = Arc::new(Statements {
        charge: json!({
            "id":charge, "payment_intent":pi(&order), "currency":"pln",
            "status":"succeeded", "captured":true, "livemode":true,
            "amount_captured":499, "amount_refunded":374
        }),
        dispute,
    });
    Reconciliation(provider).clean().await?;
    let observations: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM payment_reconciliation_runs),
                (SELECT count(*) FROM payment_reconciliation_discrepancies)",
    )
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(observations, (1, 0));
    h.close().await
}

#[tokio::test]
async fn postgres_paused_stripe_refunds_read_back_pending_and_expired_leases() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    for expired in [false, true] {
        let remote = Arc::new(QualifiedRemote {
            lose_refund_response: true,
            external_refund_amount: Some(100),
            ..Default::default()
        });
        let (h, provider) = Harness::qualified(remote.clone()).await?;
        let order = h.new_order().await?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        h.deliver(
            &charge_capture(
                &order,
                "paused_refund_capture",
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
        let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
        assert_eq!(jobs.len(), 1);
        let job = &jobs[0];
        let dispatch = crate::refund_policy::Dispatch::for_checkout(
            h.pool.clone(),
            provider.environment.clone(),
            Some(provider),
        );
        assert!(matches!(
            dispatch.deliver(job).await,
            Err(Error::Unavailable)
        ));
        remote.external_refunded.store(true, Ordering::SeqCst);
        let recovery = dispatch.recovery(false);
        recovery.clean().await?;
        let job_state = || {
            sqlx::query_scalar::<_, String>("SELECT state FROM outbox WHERE id=$1")
                .bind(job.id)
                .fetch_one(&h.pool)
        };
        assert_eq!(job_state().await?, "running");

        sqlx::query(
            "UPDATE outbox SET state=CASE WHEN $2 THEN 'running' ELSE 'pending' END,
              leased_until=CASE WHEN $2 THEN now()-interval '1 second' END
             WHERE id=$1",
        )
        .bind(job.id)
        .bind(expired)
        .execute(&h.pool)
        .await?;
        recovery.clean().await?;
        recovery.clean().await?;
        assert_eq!(job_state().await?, "done");
        let settled: (i64, bool) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='coin_purchase.refund_dispatched'),
                    EXISTS (SELECT FROM wallet_incoming_capacity WHERE id=$1)",
        ).bind(booking.request_id).fetch_one(&h.pool).await?;
        assert_eq!(settled, (1, false));
        assert_eq!(
            remote
                .state
                .lock()
                .map_err(|_| "remote fixture lock")?
                .refunds
                .len(),
            1
        );
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_aged_stripe_capture_recovers_after_binding_repair() -> TestResult {
    let remote = Arc::new(QualifiedRemote::default());
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    sqlx::query("UPDATE stripe_checkouts SET payment_intent=NULL WHERE order_id=$1")
        .bind(order.order_id)
        .execute(&h.pool)
        .await?;
    remote
        .state
        .lock()
        .map_err(|_| "remote fixture lock")?
        .sessions
        .clear();
    let timestamp = webhook::now()?;
    let capture = charge_capture(&order, "aged_capture", timestamp, authenticated_card());
    h.deliver(&capture, StatusCode::ACCEPTED).await?;
    sqlx::query(
        "UPDATE stripe_verified_events SET received_at=now()-interval '8 days',retry_at=now()
         WHERE event_id='evt_aged_capture'",
    )
    .execute(&h.pool)
    .await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_aged_capture").await?, "review");
    bind_qualified_order(&h, &order, true).await?;

    let mut mismatch = capture.clone();
    mismatch["data"]["object"]["payment_method_details"]["card"]["country"] = json!("DE");
    h.deliver(&mismatch, StatusCode::CONFLICT).await?;
    sqlx::query(
        "UPDATE stripe_verified_events SET retry_at=now() WHERE event_id='evt_aged_capture'",
    )
    .execute(&h.pool)
    .await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_aged_capture").await?, "applied");
    assert_eq!(h.deliver(&capture, StatusCode::OK).await?["replay"], true);
    let captured: i64 =
        sqlx::query_scalar("SELECT minor_units FROM stripe_capture_evidence WHERE order_id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(captured, 499);
    h.close().await
}

#[tokio::test]
async fn postgres_dead_stripe_refund_replays_only_within_original_window() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    for expired in [false, true] {
        let remote = Arc::new(QualifiedRemote {
            lose_first_refund_before_commit: true,
            ..Default::default()
        });
        let (h, provider) = Harness::qualified(remote.clone()).await?;
        let order = h.new_order().await?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        h.deliver(
            &charge_capture(
                &order,
                "retry_capture",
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
        let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
        assert_eq!(jobs.len(), 1);
        let job = &jobs[0];
        let dispatch = crate::refund_policy::Dispatch::for_checkout(
            h.pool.clone(),
            provider.environment.clone(),
            Some(provider),
        );
        if expired {
            sqlx::query(
                "INSERT INTO audit_log(action,target,before,after,request_id,created_at)
                 VALUES('coin_purchase.refund_attempted',$1,'null',jsonb_build_object('tagged',true),$2,
                        clock_timestamp()-interval '24 hours')",
            )
            .bind(order.order_id.to_string())
            .bind(booking.request_id)
            .execute(&h.pool)
            .await?;
        } else {
            assert!(matches!(
                dispatch.deliver(job).await,
                Err(Error::Unavailable)
            ));
        }
        sqlx::query(
            "UPDATE outbox SET state='dead',attempts=max_attempts,leased_until=NULL WHERE id=$1",
        )
        .bind(job.id)
        .execute(&h.pool)
        .await?;
        dispatch.clean().await?;
        let (state, reserved, reason): (String, bool, Option<String>) = sqlx::query_as(
            "SELECT state,EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$2),last_error
             FROM outbox WHERE id=$1",
        )
        .bind(job.id)
        .bind(booking.request_id)
        .fetch_one(&h.pool)
        .await?;
        if expired {
            assert_eq!((state.as_str(), reserved), ("dead", true));
            assert_eq!(
                reason.as_deref(),
                Some("Stripe refund unconfirmed after idempotency window")
            );
            assert!(
                remote
                    .state
                    .lock()
                    .map_err(|_| "remote fixture lock")?
                    .refunds
                    .is_empty()
            );
        } else {
            assert_eq!((state.as_str(), reserved), ("done", false));
            {
                let state = remote.state.lock().map_err(|_| "remote fixture lock")?;
                assert_eq!(
                    state.refunds,
                    vec![(format!("refund:{}", booking.intent), 199); 2]
                );
                assert_eq!(state.refund_bodies[0], state.refund_bodies[1]);
            }
            h.assert_state(&order, OrderState::Paid, 60).await?;
        }
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_reviewed_stripe_capture_resumes_after_checkout_binding() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    // A signed capture arrives before a hosted session has been bound.
    let capture = charge_capture(
        &order,
        "late_binding",
        webhook::now()?,
        authenticated_card(),
    );
    h.deliver(&capture, StatusCode::ACCEPTED).await?;
    sqlx::query(
        "UPDATE stripe_verified_events SET received_at=clock_timestamp()-interval '8 days'
         WHERE event_id='evt_late_binding'",
    )
    .execute(&h.pool)
    .await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_late_binding").await?, "review");
    let mut conflicting = capture.clone();
    conflicting["data"]["object"]["id"] = json!("ch_other");
    h.deliver(&conflicting, StatusCode::CONFLICT).await?;

    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    sqlx::query(
        "UPDATE stripe_verified_events SET retry_at=now() WHERE event_id='evt_late_binding'",
    )
    .execute(&h.pool)
    .await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_late_binding").await?, "applied");
    assert_eq!(h.deliver(&capture, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Paid, 100).await?;
    let second = h.new_order().await?;
    h.start(&second).await?;
    let paid = qualified_event(
        session(&second, "paid_late_capture", "completed", "paid"),
        webhook::now()?,
    );
    h.deliver(&paid, StatusCode::ACCEPTED).await?;
    sqlx::query(
        "UPDATE stripe_verified_events SET received_at=clock_timestamp()-interval '8 days',retry_at=now()
         WHERE event_id='evt_paid_late_capture'",
    ).execute(&h.pool).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_paid_late_capture").await?, "review");
    h.assert_state(&second, OrderState::Processing, 100).await?;

    let mut captured = charge_capture(
        &second,
        "separate_capture",
        webhook::now()?,
        authenticated_card(),
    );
    captured["type"] = json!("charge.captured");
    h.deliver(&captured, StatusCode::OK).await?;
    sqlx::query(
        "UPDATE stripe_verified_events SET retry_at=now() WHERE event_id='evt_paid_late_capture'",
    )
    .execute(&h.pool)
    .await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_paid_late_capture").await?, "applied");
    let reconciled = h.coins.reconcile(h.payer, second.request_id).await?;
    assert_eq!(reconciled.state, OrderState::Paid);
    h.assert_state(&second, OrderState::Paid, 200).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_checkout_configuration_fences_quote_and_order_creation() -> TestResult {
    let (h, _) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let dir = std::env::temp_dir().join(format!("stripe-checkout-config-{}", Uuid::now_v7()));
    std::fs::create_dir(&dir)?;
    let key = dir.join("key");
    let webhook = dir.join("webhook");
    std::fs::write(&key, KEY)?;
    std::fs::write(&webhook, SECRET)?;
    let vars = BTreeMap::from([
        ("OTERYN_STRIPE_ENABLED", "true".into()),
        ("OTERYN_STRIPE_MERCHANT_ACCOUNT", MERCHANT.into()),
        ("OTERYN_ENV", "production".into()),
        ("OTERYN_PUBLIC_ORIGIN", ORIGIN.into()),
        ("PORTAL_COIN_PACKAGES", PACKAGE.into()),
        ("OTERYN_STRIPE_SECRET_KEY_FILE", key.display().to_string()),
        (
            "OTERYN_STRIPE_WEBHOOK_SECRET_FILE",
            webhook.display().to_string(),
        ),
        ("OTERYN_PAYMENTS_ENABLED", "true".into()),
        ("OTERYN_COIN_MATURITY_ENABLED", "true".into()),
    ]);

    let (_, provider) = StripeProvider::configured(h.pool.clone(), |key| vars.get(key).cloned())
        .ok_or("valid provider")?;
    let ready = h.service(&provider)?;
    let catalogue = ready.catalogue(h.payer, None).await?;
    let package = catalogue.packages.first().ok_or("valid quote")?;
    let input = CoinOrderRequest {
        request_id: Uuid::now_v7(),
        package_id: package.id,
        quote_id: package.quote_id,
        character_id: None,
    };
    for missing in ["OTERYN_PAYMENTS_ENABLED", "OTERYN_COIN_MATURITY_ENABLED"] {
        let (_, provider) = StripeProvider::configured(h.pool.clone(), |key| {
            vars.get(key).filter(|_| key != missing).cloned()
        })
        .ok_or("existing webhook and recovery still configured")?;
        let incomplete = h.service(&provider)?;
        assert!(matches!(
            incomplete.catalogue(h.payer, None).await,
            Err(CoinError::Unavailable)
        ));
        assert!(matches!(
            incomplete.create_order(h.payer, &input).await,
            Err(CoinError::Unavailable)
        ));
    }
    let order = ready.create_order(h.payer, &input).await?;
    assert_eq!(order.state, OrderState::AwaitingPayment);
    std::fs::remove_dir_all(dir)?;
    h.close().await
}

#[tokio::test]
async fn stripe_setup_subscribes_to_both_capture_events() -> TestResult {
    let setup = include_str!("../../../../docs/payments-stripe.md");
    let capture_kinds = ["charge.succeeded", "charge.captured"];
    for kind in capture_kinds {
        assert!(
            setup.contains(&format!("- `{kind}`")),
            "missing Stripe subscription: {kind}"
        );
    }

    let (h, _) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    let now = webhook::now()?;
    let checkout = qualified_event(session(&order, "setup_paid", "completed", "paid"), now);
    h.deliver(&checkout, StatusCode::ACCEPTED).await?;
    h.assert_state(&order, OrderState::AwaitingPayment, 0)
        .await?;
    let mut invalid = charge_capture(&order, "setup_short_capture", now, authenticated_card());
    invalid["data"]["object"]["amount_captured"] = json!(1);
    h.deliver(&invalid, StatusCode::BAD_REQUEST).await?;
    for (index, kind) in capture_kinds.into_iter().enumerate() {
        let mut capture = charge_capture(
            &order,
            &format!("setup_capture_{index}"),
            now,
            authenticated_card(),
        );
        capture["type"] = json!(kind);
        h.deliver(&capture, StatusCode::OK).await?;
        h.assert_state(&order, OrderState::Paid, 100).await?;
    }
    h.close().await
}

#[tokio::test]
async fn postgres_expired_creation_key_closes_original_session_from_signed_expiry() -> TestResult {
    let remote = Arc::new(QualifiedRemote {
        fail_first: Some(Timeout::AfterCommit),
        ..Default::default()
    });
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    assert!(matches!(
        h.coins.checkout(h.payer, order.order_id).await,
        Err(CoinError::Unavailable)
    ));
    sqlx::query("UPDATE stripe_checkout_requests SET created_at=now()-interval '25 hours'")
        .execute(&h.pool)
        .await?;
    sqlx::query("UPDATE coin_purchase_orders SET created_at=now()-interval '25 hours'")
        .execute(&h.pool)
        .await?;
    h.run_recovery(&provider).await?;
    h.assert_state(&order, OrderState::Processing, 0).await?;
    let expiry = qualified_event(
        session(&order, "lost_session_expired", "expired", "unpaid"),
        webhook::now()?,
    );
    let mut wrong = expiry.clone();
    wrong["id"] = json!("evt_wrong_unbound_expiry");
    wrong["data"]["object"]["amount_total"] = json!(498);
    h.deliver(&wrong, StatusCode::UNPROCESSABLE_ENTITY).await?;
    h.assert_state(&order, OrderState::Processing, 0).await?;
    assert_eq!(
        h.deliver(&expiry, StatusCode::OK).await?["outcome"],
        "applied"
    );
    assert_eq!(h.deliver(&expiry, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Failed, 0).await?;
    let cancelled = h.coins.checkout(h.payer, order.order_id).await?;
    assert_eq!(cancelled.display_state(), "cancelled");
    assert_eq!(cancelled.checkout_url, None);
    assert!(!cancelled.review_required);
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "fixture lock")?
            .requests
            .len(),
        1
    );
    h.close().await
}

/// A journaled full loss closes the held order before credit, as in
/// postgres_full_stripe_loss_closes_held_capture_until_won; a partial one
/// leaves it in review.
async fn assert_held_loss(h: &Harness, order: &CoinOrder, full: bool) -> TestResult {
    if !full {
        return h.assert_state(order, OrderState::Processing, 0).await;
    }
    h.assert_state(order, OrderState::Chargeback, 0).await?;
    let closed = h.coins.order(h.payer, order.request_id).await?;
    assert_eq!(closed.code, "COIN_ORDER_CHARGEBACK_BEFORE_CREDIT");
    assert!(!closed.review_required && closed.receipt_id.is_none());
    Ok(())
}

#[tokio::test]
async fn postgres_verified_win_retires_only_the_matching_precredit_dispute_loss() -> TestResult {
    for (minor, deliver_before_win) in [(499, false), (125, false), (125, true)] {
        let (mut h, mut provider) =
            Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
        h.enable_dispute_reinstatement(&mut provider)?;
        let order = h.new_order().await?;
        let timestamp = webhook::now()? - 10;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        let mut loss = partial_reversal(&order, "held_dispute_lost", true, timestamp + 1, true);
        loss["data"]["object"]["amount"] = json!(minor);
        let mut opened = loss.clone();
        opened["id"] = json!("evt_held_dispute_opened");
        opened["type"] = json!("charge.dispute.created");
        opened["created"] = json!(timestamp - 1);
        opened["data"]["object"]["status"] = json!("needs_response");
        h.deliver(&opened, StatusCode::OK).await?;
        h.deliver(
            &charge_capture(
                &order,
                "held_dispute_capture",
                timestamp,
                authenticated_card(),
            ),
            StatusCode::OK,
        )
        .await?;
        h.assert_state(&order, OrderState::Processing, 0).await?;
        h.deliver(&loss, StatusCode::ACCEPTED).await?;
        h.run_recovery(&provider).await?;
        assert_eq!(h.journal_status("evt_held_dispute_lost").await?, "applied");
        let full = minor == order.price.minor_units;
        assert_held_loss(&h, &order, full).await?;

        if deliver_before_win {
            assert_eq!(
                h.coins.reconcile(h.payer, order.request_id).await?.state,
                OrderState::Paid
            );
            h.assert_state(&order, OrderState::Paid, 75).await?;
        }
        let mut win = loss.clone();
        win["id"] = json!("evt_held_dispute_won");
        win["type"] = json!("charge.dispute.funds_reinstated");
        win["created"] = json!(timestamp + 2);
        win["data"]["object"]["status"] = json!("won");
        let mut wrong = win.clone();
        wrong["id"] = json!("evt_wrong_dispute_won");
        wrong["data"]["object"]["charge"] = json!("ch_wrong");
        h.deliver(&wrong, StatusCode::UNPROCESSABLE_ENTITY).await?;
        if deliver_before_win {
            h.assert_state(&order, OrderState::Paid, 75).await?;
        } else {
            assert_held_loss(&h, &order, full).await?;
        }

        // A win over a journaled loss waits for recovery.
        if deliver_before_win || full {
            h.deliver(&win, StatusCode::ACCEPTED).await?;
            assert_eq!(h.journal_status("evt_held_dispute_won").await?, "pending");
            h.run_recovery(&provider).await?;
        } else {
            assert_eq!(h.deliver(&win, StatusCode::OK).await?["outcome"], "applied");
        }
        assert_eq!(h.journal_status("evt_held_dispute_won").await?, "applied");
        assert_eq!(h.deliver(&win, StatusCode::OK).await?["replay"], true);
        assert_eq!(
            h.coins.reconcile(h.payer, order.request_id).await?.state,
            OrderState::Paid
        );
        h.assert_state(&order, OrderState::Paid, 100).await?;
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_precredit_dispute_win_requeues_ignored_full_refund() -> TestResult {
    precredit_dispute_win_requeues_ignored_full_refund(false).await
}

#[tokio::test]
async fn postgres_historical_precredit_dispute_win_requeues_ignored_full_refund() -> TestResult {
    precredit_dispute_win_requeues_ignored_full_refund(true).await
}

async fn precredit_dispute_win_requeues_ignored_full_refund(historical: bool) -> TestResult {
    // The historical database predates both data repairs: the retry of
    // pre-credit wins (20261220120200) and the held-loss journal (20261220214832).
    let schema = if historical {
        Schema::Without(&[20261220120200, 20261220214832])
    } else {
        Schema::Latest
    };
    let (mut h, mut provider) =
        Harness::qualified_at(Arc::new(QualifiedRemote::default()), schema).await?;
    if !historical {
        h.enable_dispute_reinstatement(&mut provider)?;
    }
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    let now = webhook::now()?;
    h.deliver(
        &charge_capture(
            &order,
            "held_refund_capture",
            now - 10,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    let loss = qualified_dispute(&order, "held_refund_loss", "lost", now - 5);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    if historical {
        // Earlier releases fenced the held loss as a native chargeback
        // reversal and kept the order in review.
        record_native_held_loss(&h, &order, "evt_held_refund_loss").await?;
    } else {
        h.run_recovery(&provider).await?;
    }
    assert_eq!(h.journal_status("evt_held_refund_loss").await?, "applied");
    let held = h.coins.order(h.payer, order.request_id).await?;
    if historical {
        assert_eq!(held.state, OrderState::Processing);
        assert!(held.review_required && held.receipt_id.is_none());
    } else {
        // The journaled full loss closes the held order before credit, as in
        // postgres_full_stripe_loss_closes_held_capture_until_won.
        assert_eq!(held.state, OrderState::Chargeback);
        assert_eq!(held.code, "COIN_ORDER_CHARGEBACK_BEFORE_CREDIT");
        assert!(!held.review_required && held.receipt_id.is_none());
    }

    let mut refund = partial_reversal(&order, "held_refund", false, now - 2, true);
    refund["data"]["object"]["amount_refunded"] = json!(499);
    h.deliver(&refund, StatusCode::OK).await?;
    assert_eq!(h.journal_status("evt_held_refund").await?, "ignored");

    let win = qualified_dispute(&order, "held_refund_win", "won", now - 1);
    if historical {
        h.deliver(&win, StatusCode::OK).await?;
        assert_eq!(h.journal_status("evt_held_refund_win").await?, "ignored");
        h.enable_dispute_reinstatement(&mut provider)?;
        oteryn_db::migrate(&h.pool).await?;
        assert_eq!(h.journal_status("evt_held_refund_win").await?, "pending");
    } else {
        // A win over a journaled loss waits for recovery.
        h.deliver(&win, StatusCode::ACCEPTED).await?;
    }
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_held_refund_win").await?, "applied");
    assert_eq!(h.journal_status("evt_held_refund").await?, "pending");

    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    assert!(matches!(
        h.coins.reconcile(h.payer, order.request_id).await,
        Err(CoinError::Conflict)
    ));
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_held_refund").await?, "applied");
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    assert_eq!(
        h.coins.order(h.payer, order.request_id).await?.receipt_id,
        None
    );
    assert!(matches!(
        h.coins.reconcile(h.payer, order.request_id).await,
        Err(CoinError::Conflict)
    ));
    assert_eq!(h.deliver(&refund, StatusCode::OK).await?["replay"], true);
    h.close().await
}

fn proved_loss(order: &CoinOrder, name: &str, timestamp: i64, minor: i64) -> Value {
    let mut loss = partial_reversal(order, name, true, timestamp, true);
    loss["data"]["object"]["amount"] = json!(minor);
    loss["data"]["object"]["balance_transactions"] = json!([{
        "id":format!("txn_{name}"),"currency":"pln","reporting_category":"dispute",
        "amount":-minor,"fee":75,"net":-minor-75
    }]);
    loss
}

#[tokio::test]
async fn postgres_cumulative_dispute_rounding_with_and_without_withholding() -> TestResult {
    for withheld in [false, true] {
        let (mut h, mut provider) =
            Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
        h.enable_dispute_reinstatement(&mut provider)?;
        let order = h.new_order().await?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        let now = webhook::now()?;
        let capture = charge_capture(&order, "round_capture", now - 10, authenticated_card());
        let first = proved_loss(&order, "round_first", now - 5, 124);
        if !withheld {
            h.deliver(&capture, StatusCode::OK).await?;
        }
        h.deliver(&first, StatusCode::ACCEPTED).await?;
        if withheld {
            h.deliver(&capture, StatusCode::OK).await?;
        }
        h.run_recovery(&provider).await?;
        if withheld {
            h.coins.reconcile(h.payer, order.request_id).await?;
        }
        h.assert_state(&order, OrderState::Paid, 76).await?;
        let mut second = proved_loss(&order, "round_second", now - 4, 124);
        second["data"]["object"]["id"] = json!("dp_second");
        h.deliver(&second, StatusCode::ACCEPTED).await?;
        h.run_recovery(&provider).await?;
        h.assert_state(&order, OrderState::Paid, 51).await?;
        let mut win = qualified_dispute(&order, "round_win", "won", now - 2);
        win["data"]["object"]["amount"] = json!(124);
        h.deliver(&win, StatusCode::ACCEPTED).await?;
        h.run_recovery(&provider).await?;
        h.assert_state(&order, OrderState::Paid, 76).await?;
        win["id"] = json!("evt_round_second_win");
        win["data"]["object"]["id"] = json!("dp_second");
        h.deliver(&win, StatusCode::ACCEPTED).await?;
        h.run_recovery(&provider).await?;
        h.assert_state(&order, OrderState::Paid, 100).await?;
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_full_dispute_supersedes_undispatched_refund() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let remote = Arc::new(QualifiedRemote::default());
    let (mut h, mut provider) = Harness::qualified(remote.clone()).await?;
    h.enable_dispute_reinstatement(&mut provider)?;
    let order = h.new_order().await?;
    let timestamp = webhook::now()?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(&order, "reserved_capture", timestamp, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    let booking = h
        .coins
        .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
        .await?;
    let mut wrong_capture = proved_loss(&order, "wrong_capture", timestamp, 499);
    wrong_capture["data"]["object"]["id"] = json!("dp_wrong_capture");
    wrong_capture["data"]["object"]["charge"] = json!("ch_unrelated");
    h.deliver(&wrong_capture, StatusCode::ACCEPTED).await?;
    h.deliver(&wrong_capture, StatusCode::OK).await?;
    h.assert_state(&order, OrderState::Paid, 60).await?;
    let loss = proved_loss(&order, "reserved_loss", timestamp, 499);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    h.deliver(&loss, StatusCode::OK).await?;
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    assert_eq!(h.deliver(&loss, StatusCode::OK).await?["replay"], true);
    let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
    assert_eq!(jobs.len(), 1);
    crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider.clone()),
    )
    .deliver(&jobs[0])
    .await?;
    let capacity: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$1)")
            .bind(booking.request_id)
            .fetch_one(&h.pool)
            .await?;
    assert!(!capacity);
    assert!(
        remote
            .state
            .lock()
            .map_err(|_| "remote state")?
            .refunds
            .is_empty()
    );
    let win = qualified_dispute(&order, "reserved_win", "won", timestamp + 1);
    h.deliver(&win, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;
    assert_eq!(h.deliver(&win, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Paid, 100).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_dispute_settles_attempted_refund_without_payout() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    for full in [true, false] {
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
            &charge_capture(&order, "attempted_capture", timestamp, authenticated_card()),
            StatusCode::OK,
        )
        .await?;
        let booking = h
            .coins
            .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
            .await?;
        let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
        assert_eq!(jobs.len(), 1);
        let dispatch = crate::refund_policy::Dispatch::for_checkout(
            h.pool.clone(),
            provider.environment.clone(),
            Some(provider),
        );
        // A transient POST failure and an empty list alone cannot settle the booking.
        assert!(matches!(
            dispatch.deliver(&jobs[0]).await,
            Err(Error::Unavailable)
        ));
        h.assert_state(&order, OrderState::Paid, 60).await?;
        let loss = proved_loss(
            &order,
            "attempted_loss",
            timestamp,
            if full { 499 } else { 125 },
        );
        h.deliver(&loss, StatusCode::ACCEPTED).await?;
        // For partial losses the empty list is still inconclusive. The retry
        // must receive the explicit refusal before disposing of the booking.
        if !full {
            assert!(matches!(
                dispatch.deliver(&jobs[0]).await,
                Err(Error::Unavailable)
            ));
            h.assert_state(&order, OrderState::Paid, 60).await?;
            remote.charge_disputed.store(true, Ordering::SeqCst);
            sqlx::raw_sql(
                "CREATE FUNCTION fixture_reject_loss() RETURNS trigger LANGUAGE plpgsql
                 AS 'BEGIN RAISE EXCEPTION ''fixture journal failure''; END';
                 CREATE TRIGGER fixture_reject_loss BEFORE INSERT ON coin_capture_reversals
                 FOR EACH ROW EXECUTE FUNCTION fixture_reject_loss();",
            )
            .execute(&h.pool)
            .await?;
            assert!(matches!(
                dispatch.deliver(&jobs[0]).await,
                Err(Error::Database(_))
            ));
            h.assert_state(&order, OrderState::Paid, 60).await?;
            sqlx::query("DROP TRIGGER fixture_reject_loss ON coin_capture_reversals")
                .execute(&h.pool)
                .await?;
            // The signed replay uses the retained refusal without another POST.
            h.deliver(&loss, StatusCode::OK).await?;
        } else {
            dispatch.deliver(&jobs[0]).await?;
        }
        let (state, balance, action, posts) = if full {
            (
                OrderState::Chargeback,
                0,
                "coin_purchase.refund_superseded",
                1,
            )
        } else {
            (OrderState::Paid, 75, "coin_purchase.refund_refused", 3)
        };
        h.assert_state(&order, state, balance).await?;
        let disposition: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM audit_log WHERE request_id=$1 AND action=$2),
                    (SELECT count(*) FROM wallet_incoming_capacity WHERE id=$1)",
        )
        .bind(booking.request_id)
        .bind(action)
        .fetch_one(&h.pool)
        .await?;
        assert_eq!(disposition, (1, 0));
        assert_eq!(h.deliver(&loss, StatusCode::OK).await?["replay"], true);
        dispatch.deliver(&jobs[0]).await?;
        assert_eq!(
            remote
                .state
                .lock()
                .map_err(|_| "remote state")?
                .refunds
                .len(),
            posts
        );
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_combined_precredit_losses_terminalize_payment_intent() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (h, _) = Harness::qualified_at(
        Arc::new(QualifiedRemote::default()),
        Schema::Without(&[20261202160900]),
    )
    .await?;
    let order = h.new_order().await?;
    let timestamp = webhook::now()?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    let refund = partial_reversal(&order, "mixed_refund", false, timestamp, true);
    let loss = proved_loss(&order, "mixed_loss", timestamp, 374);
    h.deliver(&refund, StatusCode::ACCEPTED).await?;
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    h.deliver(
        &charge_capture(&order, "mixed_capture", timestamp, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    h.assert_state(&order, OrderState::Processing, 0).await?;
    h.deliver(&refund, StatusCode::OK).await?;
    h.deliver(&loss, StatusCode::OK).await?;
    let state: String = sqlx::query_scalar(
        "SELECT p.state FROM payment_intents p JOIN coin_purchase_orders o ON o.payment_intent_id=p.id WHERE o.id=$1",
    ).bind(order.order_id).fetch_one(&h.pool).await?;
    assert_eq!(state, "chargeback");
    for notice in [&refund, &loss] {
        assert_eq!(h.deliver(notice, StatusCode::OK).await?["replay"], true);
    }
    assert!(matches!(
        h.coins.reconcile(h.payer, order.request_id).await,
        Err(CoinError::Conflict)
    ));
    h.assert_state(&order, OrderState::Chargeback, 0).await?;

    // Reproduce the held order and retained intent that the old runtime would have left.
    sqlx::query("UPDATE coin_purchase_orders SET state='processing',code=$1,review_required=true WHERE id=$2")
        .bind(crate::coin::REVERSAL_REVIEW_CODE)
        .bind(order.order_id)
        .execute(&h.pool)
        .await?;
    sqlx::query("UPDATE payment_intents SET state='succeeded' WHERE provider_reference=$1")
        .bind(format!("cs_{}", order.order_id.simple()))
        .execute(&h.pool)
        .await?;
    oteryn_db::migrate(&h.pool).await?;
    let repaired: String = sqlx::query_scalar(
        "SELECT p.state FROM payment_intents p JOIN coin_purchase_orders o ON o.payment_intent_id=p.id WHERE o.id=$1",
    ).bind(order.order_id).fetch_one(&h.pool).await?;
    assert_eq!(repaired, "chargeback");
    h.assert_state(&order, OrderState::Processing, 0).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_payment_history_links_only_to_matching_refund_checkout() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(
            &order,
            "history_capture",
            webhook::now()?,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    let response = checkout_login_fixture(h.pool.clone(), h.payer)
        .oneshot(Request::get("/fixture-session").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("session cookie")?;
    let path = checkout_path(order.order_id);
    let mut other = provider.clone();
    other.environment = "stripe:preprod".into();
    for (service, link, status) in [
        (None, false, StatusCode::SERVICE_UNAVAILABLE),
        (Some(h.service(&other)?), false, StatusCode::OK),
        (Some(h.coins.clone()), true, StatusCode::OK),
    ] {
        let history = crate::account::router(
            h.pool.clone(),
            crate::account::Flags {
                panel_premium_payments: true,
            },
        );
        let app = crate::coin_http::router_with_account(h.pool.clone(), service, history);
        for lang in ["en", "pl"] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(format!("/{lang}/panel/payments"))
                        .header("cookie", cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            assert_eq!(html.contains(&path), link);
            let href = html
                .split("href=\"")
                .skip(1)
                .filter_map(|part| part.split_once('"'))
                .map(|(url, _)| url)
                .find(|url| url.starts_with(&path));
            let expected = format!("{path}?lang={lang}");
            assert_eq!(href, link.then_some(expected.as_str()));
            for target in std::iter::once(path.as_str()).chain(href) {
                let response = app
                    .clone()
                    .oneshot(
                        Request::get(target)
                            .header("cookie", cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), status);
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
                assert_eq!(html.contains("name=\"refund_request\""), link);
            }
        }
    }
    h.close().await
}

async fn captured_refund_harness(
    remote: Arc<QualifiedRemote>,
) -> TestResult<(Harness, StripeProvider, CoinOrder)> {
    let (h, provider) = Harness::qualified(remote).await?;
    let order = capture_refund_order(&h).await?;
    Ok((h, provider, order))
}

async fn capture_refund_order(h: &Harness) -> TestResult<CoinOrder> {
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(h, &order, true).await?;
    h.deliver(
        &charge_capture(
            &order,
            "refund_capture",
            webhook::now()?,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    Ok(order)
}

#[tokio::test]
async fn postgres_refund_booking_requires_the_active_stripe_merchant() -> TestResult {
    let (h, mut provider, order) = captured_refund_harness(Arc::default()).await?;
    provider.merchant = Some("acct_other_merchant".into());
    let wrong_merchant = h.service(&provider)?;
    let request = Uuid::now_v7();
    assert_eq!(
        wrong_merchant
            .refund_order(h.payer, order.order_id, request, 40)
            .await,
        Err(crate::refund_policy::Refusal::UnavailablePurchase),
    );
    h.assert_state(&order, OrderState::Paid, 100).await?;
    assert!(oteryn_db::outbox::claim(&h.pool, 5, 60).await?.is_empty());
    h.coins
        .refund_order(h.payer, order.order_id, request, 40)
        .await?;
    h.assert_state(&order, OrderState::Paid, 60).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_refund_booking_and_delivery_wait_for_a_rotated_stripe_key() -> TestResult {
    use crate::refund_policy::{Delivery, Dispatch, Refusal};

    let remote = Arc::new(QualifiedRemote::default());
    let (h, provider, order) = captured_refund_harness(remote.clone()).await?;
    let mut rotated = provider.clone();
    rotated.transport = Arc::new(QualifiedRemote {
        merchant: Some("acct_other"),
        ..Default::default()
    });
    let wrong_key = h.service(&rotated)?;
    assert_eq!(
        h.coins.refundable_coins(h.payer, order.order_id).await?,
        100
    );
    assert_eq!(
        wrong_key.refundable_coins(h.payer, order.order_id).await?,
        0
    );
    let request = Uuid::now_v7();
    assert_eq!(
        wrong_key
            .refund_order(h.payer, order.order_id, request, 40)
            .await,
        Err(Refusal::UnavailablePurchase),
    );
    h.assert_state(&order, OrderState::Paid, 100).await?;
    assert!(oteryn_db::outbox::claim(&h.pool, 5, 60).await?.is_empty());

    let booking = h
        .coins
        .refund_order(h.payer, order.order_id, request, 40)
        .await?;
    let job = oteryn_db::outbox::claim(&h.pool, 1, 60).await?.remove(0);
    let deferred =
        Dispatch::for_checkout(h.pool.clone(), provider.environment.clone(), Some(rotated));
    assert_eq!(deferred.deliver_job(&job).await?, Delivery::Deferred);
    let attempted: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM audit_log WHERE request_id=$1 AND action='coin_purchase.refund_attempted')",
    )
    .bind(booking.request_id)
    .fetch_one(&h.pool)
    .await?;
    assert!(!attempted);
    assert!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds
            .is_empty()
    );
    let dispatch =
        Dispatch::for_checkout(h.pool.clone(), provider.environment.clone(), Some(provider));
    assert_eq!(dispatch.deliver_job(&job).await?, Delivery::Complete);
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds
            .len(),
        1
    );
    h.assert_state(&order, OrderState::Paid, 60).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_refund_preview_skips_the_merchant_lookup_that_booking_requires() -> TestResult {
    use crate::refund_policy::{Dispatch, Refusal};

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    for pre_credit in [false, true] {
        let remote = Arc::new(QualifiedRemote::default());
        let (h, provider) = Harness::qualified(remote.clone()).await?;
        let order = h.new_order().await?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        if pre_credit {
            sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
                .bind(h.payer)
                .execute(&h.pool)
                .await?;
        }
        h.deliver(
            &charge_capture(
                &order,
                "preview_capture",
                webhook::now()?,
                authenticated_card(),
            ),
            StatusCode::OK,
        )
        .await?;
        let intent: Uuid =
            sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
                .bind(order.order_id)
                .fetch_one(&h.pool)
                .await?;
        let dispatch = Dispatch::for_checkout(
            h.pool.clone(),
            provider.environment.clone(),
            Some(provider.clone()),
        );
        let mut tx = h.pool.begin().await?;
        let reachable = dispatch.preview_in(&mut tx, intent, None).await?;
        tx.rollback().await?;
        assert_eq!(reachable.coins == 0, pre_credit);

        // An unreachable account lookup and a key of another merchant both
        // leave the preview intact and refuse the booking.
        remote
            .refund_account_unavailable
            .store(true, Ordering::SeqCst);
        let mut rotated = provider.clone();
        rotated.transport = Arc::new(QualifiedRemote {
            merchant: Some("acct_other"),
            ..Default::default()
        });
        let wrong_key =
            Dispatch::for_checkout(h.pool.clone(), provider.environment.clone(), Some(rotated));
        for (checked, refusal) in [
            (&dispatch, Refusal::Unavailable),
            (&wrong_key, Refusal::UnavailablePurchase),
        ] {
            let mut tx = h.pool.begin().await?;
            assert_eq!(checked.preview_in(&mut tx, intent, None).await?, reachable);
            assert_eq!(
                checked
                    .queue_in(&mut tx, intent, Uuid::now_v7(), None, Uuid::now_v7(), None)
                    .await,
                Err(refusal),
            );
            tx.rollback().await?;
        }

        remote
            .refund_account_unavailable
            .store(false, Ordering::SeqCst);
        let request = Uuid::now_v7();
        let mut tx = h.pool.begin().await?;
        let booked = dispatch
            .queue_in(&mut tx, intent, request, None, Uuid::now_v7(), None)
            .await?;
        tx.commit().await?;
        assert_eq!(
            (booked.request_id, booked.coins, booked.amount),
            (request, reachable.coins, reachable.amount)
        );
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_refund_readback_when_disabled_respects_live_leases() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    for state in ["pending", "running", "dead"] {
        let remote = Arc::new(QualifiedRemote {
            lose_refund_response: true,
            ..Default::default()
        });
        let (h, provider, order) = captured_refund_harness(remote.clone()).await?;
        h.coins
            .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
            .await?;
        let job = oteryn_db::outbox::claim(&h.pool, 1, 60).await?.remove(0);
        let dispatch = crate::refund_policy::Dispatch::for_checkout(
            h.pool.clone(),
            provider.environment.clone(),
            Some(provider),
        );
        assert!(dispatch.deliver(&job).await.is_err());
        let recovery = dispatch.recovery(false);
        sqlx::query(
            "UPDATE outbox SET state=$2, leased_until=CASE WHEN $2='running'
                THEN now()+interval '1 minute' END, run_after=now() WHERE id=$1",
        )
        .bind(job.id)
        .bind(state)
        .execute(&h.pool)
        .await?;
        if state == "pending" {
            assert!(recovery.clean().await.is_err());
            assert_eq!(
                remote
                    .state
                    .lock()
                    .map_err(|_| "remote fixture lock")?
                    .refunds
                    .len(),
                1
            );
            sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
                .bind(job.id)
                .execute(&h.pool)
                .await?;
        }
        remote.show_saved_refund.store(true, Ordering::SeqCst);
        if state == "running" {
            recovery.clean().await?;
            let actual: String = sqlx::query_scalar("SELECT state FROM outbox WHERE id=$1")
                .bind(job.id)
                .fetch_one(&h.pool)
                .await?;
            assert_eq!(actual, "running");
            sqlx::query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE id=$1")
                .bind(job.id)
                .execute(&h.pool)
                .await?;
        }
        recovery.clean().await?;
        let actual: String = sqlx::query_scalar("SELECT state FROM outbox WHERE id=$1")
            .bind(job.id)
            .fetch_one(&h.pool)
            .await?;
        assert_eq!(actual, "done", "recovery from {state}");
        assert_eq!(
            remote
                .state
                .lock()
                .map_err(|_| "remote fixture lock")?
                .refunds
                .len(),
            1
        );
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_refund_retries_dead_job_inside_the_original_stripe_key_window() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    for (attempted, expired) in [(true, false), (false, false), (true, true)] {
        let remote = Arc::new(QualifiedRemote {
            external_refund_amount: Some(199),
            ..Default::default()
        });
        let (h, provider, order) = captured_refund_harness(remote.clone()).await?;
        let booking = h
            .coins
            .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
            .await?;
        let job = oteryn_db::outbox::claim(&h.pool, 1, 60).await?.remove(0);
        let dispatch = crate::refund_policy::Dispatch::for_checkout(
            h.pool.clone(),
            provider.environment.clone(),
            Some(provider),
        );
        if expired {
            sqlx::query(
                "INSERT INTO audit_log(action,target,request_id,before,after,created_at)
                         VALUES('coin_purchase.refund_attempted',$1,$2,'null',
                                '{}',clock_timestamp()-interval '24 hours')",
            )
            .bind(order.order_id.to_string())
            .bind(booking.request_id)
            .execute(&h.pool)
            .await?;
            remote.external_refunded.store(true, Ordering::SeqCst);
        } else if attempted {
            remote
                .refund_account_unavailable
                .store(true, Ordering::SeqCst);
            assert!(dispatch.deliver(&job).await.is_err());
            remote
                .refund_account_unavailable
                .store(false, Ordering::SeqCst);
        }
        assert!(
            remote
                .state
                .lock()
                .map_err(|_| "remote fixture lock")?
                .refunds
                .is_empty()
        );
        sqlx::query(
            "UPDATE outbox SET state='dead',attempts=max_attempts,leased_until=NULL WHERE id=$1",
        )
        .bind(job.id)
        .execute(&h.pool)
        .await?;
        let result = dispatch.recovery(true).clean().await;
        let actual: String = sqlx::query_scalar("SELECT state FROM outbox WHERE id=$1")
            .bind(job.id)
            .fetch_one(&h.pool)
            .await?;
        let refunds = remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds
            .clone();
        if expired {
            assert!(result.is_err());
            assert_eq!(actual, "dead");
            assert!(refunds.is_empty());
        } else {
            result?;
            assert_eq!(actual, "done");
            assert_eq!(refunds, [(format!("refund:{}", booking.intent), 199)]);
            assert_eq!(
                remote
                    .state
                    .lock()
                    .map_err(|_| "remote fixture lock")?
                    .refund_tag,
                Some(booking.request_id.to_string()),
            );
        }
        let capacity_held: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$1)")
                .bind(booking.request_id)
                .fetch_one(&h.pool)
                .await?;
        assert_eq!(capacity_held, expired);
        h.assert_state(&order, OrderState::Paid, 60).await?;
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_full_capture_refund_combines_prior_clawback_and_exact_lot_payout() -> TestResult {
    let (h, provider) =
        Harness::qualified_at(Arc::default(), Schema::Without(&[20261202162108])).await?;
    let order = capture_refund_order(&h).await?;
    let timestamp = webhook::now()?;
    let notice = |id, cumulative| {
        let mut notice = partial_reversal(&order, id, false, timestamp, true);
        notice["data"]["object"]["amount_refunded"] = json!(cumulative);
        notice
    };
    h.deliver(&notice("earlier_clawback", 250), StatusCode::OK)
        .await?;
    h.assert_state(&order, OrderState::Paid, 50).await?;
    assert_eq!(
        h.coins
            .refund_order(h.payer, order.order_id, Uuid::now_v7(), 51)
            .await,
        Err(crate::refund_policy::Refusal::ExceedsUnspent { available: 50 }),
    );
    let booking = h
        .coins
        .refund_order(h.payer, order.order_id, Uuid::now_v7(), 50)
        .await?;
    assert_eq!(booking.amount.minor_units, 249);
    let job = oteryn_db::outbox::claim(&h.pool, 1, 60).await?.remove(0);
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider),
    );
    dispatch.deliver(&job).await?;
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    h.deliver(&notice("all_refunded", 499), StatusCode::OK)
        .await?;

    // Restore the old projection while retaining the actual payout evidence.
    sqlx::query("UPDATE payment_intents SET state='succeeded' WHERE id=$1")
        .bind(booking.intent)
        .execute(&h.pool)
        .await?;
    sqlx::query("UPDATE coin_purchase_orders SET state='paid',code='COIN_ORDER_PARTIALLY_REFUNDED' WHERE id=$1")
        .bind(order.order_id).execute(&h.pool).await?;
    oteryn_db::migrate(&h.pool).await?;
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    let (intent, clawbacks): (String, i64) = sqlx::query_as(
        "SELECT state, (SELECT sum(coins)::bigint FROM coin_capture_reversals WHERE order_id=$2)
         FROM payment_intents WHERE id=$1",
    )
    .bind(booking.intent)
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!((intent.as_str(), clawbacks), ("refunded", 50));
    h.close().await
}

#[tokio::test]
async fn postgres_settled_refund_recovery_checks_tampering_after_final_lease() -> TestResult {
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
async fn postgres_browser_stripe_checkout_rechecks_session_after_order_lock() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (h, _) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    let path = checkout_path(order.order_id);
    for revoke in [true, false] {
        let (_, cookie) = checkout_browser(&h.pool, h.coins.clone(), h.payer).await?;
        let app = crate::coin_http::router_with_login(h.pool.clone(), Some(h.coins.clone()), true);
        let (_, token) = cookie.split_once('=').ok_or("session cookie")?;
        let csrf: String = sqlx::query_scalar(
            "SELECT csrf_token FROM web_sessions WHERE id_hash=sha256(convert_to($1,'UTF8'))",
        )
        .bind(token)
        .fetch_one(&h.pool)
        .await?;
        let mut blocker = h.pool.begin().await?;
        sqlx::query("SELECT id FROM coin_purchase_orders WHERE id=$1 FOR UPDATE")
            .bind(order.order_id)
            .execute(&mut *blocker)
            .await?;
        let response = crate::coin_http::post_during_lock_wait(
            &h.pool,
            blocker,
            &app,
            &path,
            &cookie,
            format!("action=stripe&_csrf={csrf}"),
            revoke,
        )
        .await?;
        let (reserved, bound): (bool, bool) = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM stripe_checkout_requests WHERE order_id=$1),
                    EXISTS(SELECT 1 FROM payment_intents WHERE id=$1)",
        )
        .bind(order.order_id)
        .fetch_one(&h.pool)
        .await?;
        assert_eq!((reserved, bound), (!revoke, !revoke));
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let expected = if revoke {
            "/en/login".to_owned()
        } else {
            format!(
                "https://checkout.stripe.com/c/pay/{}",
                order.order_id.simple()
            )
        };
        assert_eq!(response.headers()["location"], expected);
    }
    h.close().await
}

#[tokio::test]
async fn postgres_superseded_pending_loss_releases_bazaar_wait() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    seed_mature_trust_history(&h).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    sqlx::query(
        "UPDATE coin_purchase_quotes q
         SET maturity_policy=jsonb_set(q.maturity_policy,'{trust_methods}',$2)
         FROM coin_purchase_orders o WHERE o.quote_id=q.id AND o.id=$1",
    )
    .bind(order.order_id)
    .bind(json!(["stripe:card:pl:3ds_authenticated"]))
    .execute(&h.pool)
    .await?;
    bind_qualified_order(&h, &order, true).await?;
    let now = webhook::now()?;
    h.deliver(
        &charge_capture(&order, "wait_capture", now - 3, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    let mut tx = h.pool.begin().await?;
    let seller = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
        VALUES ($1,$2,now(),'unused','active','en')",
    )
    .bind(seller)
    .bind(format!("{seller}@example.invalid"))
    .execute(&mut *tx)
    .await?;
    let listing = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at,
             leader,leader_max,reservation,tibia_funding,mature_coin_funding)
         VALUES($1,$2,'character','auction','coins',4,false,'awaiting_delivery',now(),$3,4,$1,true,true)"
    ).bind(listing).bind(seller).bind(h.payer).execute(&mut *tx).await?;
    async fn reserve(
        tx: &mut sqlx::PgConnection,
        listing: Uuid,
        payer: Uuid,
        amount: i64,
    ) -> TestResult {
        let operation = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id)
            VALUES($1,'reserve',$2,$3,$4)",
        )
        .bind(operation)
        .bind(payer)
        .bind(amount)
        .bind(listing)
        .execute(&mut *tx)
        .await?;
        oteryn_wallet::bazaar_funding::reserve_in(tx, operation, (listing, payer), amount).await?;
        Ok(())
    }
    reserve(&mut tx, listing, h.payer, 4).await?;
    sqlx::query("INSERT INTO bazaar_coin_holds(id,account_id,amount) VALUES($1,$2,4)")
        .bind(listing)
        .bind(h.payer)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO bazaar_game_outbox(operation_id,issuance_key,listing_id,actor_id,command,
             source_revision,intent,binding_digest,projection_epoch,recovery_generation)
         VALUES($1,'pending-loss-fixture',$2,$3,'BindBazaarCharacterTransfer',1,$4,repeat('a',64),1,1)",
    ).bind(Uuid::now_v7()).bind(listing).bind(h.payer)
     .bind(json!({"purpose":"BAZAAR_SETTLEMENT"}).to_string()).execute(&mut *tx).await?;
    tx.commit().await?;
    let loss = qualified_dispute(&order, "wait_loss", "lost", now - 2);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    let waits = || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM bazaar_reversal_waits WHERE order_id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
    };
    assert_eq!(waits().await?, 1);
    h.deliver(
        &qualified_dispute(&order, "wait_win", "won", now - 1),
        StatusCode::OK,
    )
    .await?;
    h.run_recovery(&provider).await?;
    h.deliver(&loss, StatusCode::OK).await?;
    assert_eq!(h.journal_status("evt_wait_loss").await?, "ignored");
    assert_eq!(waits().await?, 0);
    let mut stale = loss.clone();
    stale["id"] = json!("evt_wait_late_loss");
    h.deliver(&stale, StatusCode::ACCEPTED).await?;
    h.deliver(&stale, StatusCode::OK).await?;
    assert_eq!(h.journal_status("evt_wait_late_loss").await?, "ignored");
    assert_eq!(h.deliver(&stale, StatusCode::OK).await?["replay"], true);
    assert_eq!(waits().await?, 0);
    let mut tx = h.pool.begin().await?;
    reserve(&mut tx, Uuid::now_v7(), h.payer, 1).await?;
    tx.rollback().await?;
    h.close().await
}

#[tokio::test]
async fn postgres_money_lane_reversal_sweep() -> TestResult {
    use crate::coin::{CoinEvent, EventState};
    use crate::coin_store::{CapturePhase, withheld_capture_coins};
    use crate::provider_webhook::Outcome;
    let (mut h, mut provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    h.enable_dispute_reinstatement(&mut provider)?;
    let order = capture_refund_order(&h).await?;
    let (intent_id, provider_reference): (Uuid, String) = sqlx::query_as(
        "SELECT i.id,i.provider_reference FROM payment_intents i JOIN coin_purchase_orders o
         ON o.payment_intent_id=i.id WHERE o.id=$1",
    )
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?;
    let mut event = CoinEvent {
        intent_id,
        provider_reference,
        event_id: String::new(),
        state: EventState::Chargeback,
        amount: crate::Amount {
            minor_units: 1,
            currency: order.price.currency.clone(),
        },
    };
    // Every surviving principal, including the empty and full capture.
    for minor in 0..=499 {
        let mut tx = h.pool.begin().await?;
        for (name, amount, phase) in [
            ("first", 499 - minor, CapturePhase::Lost("dp_first", true)),
            ("second", minor, CapturePhase::Lost("du_second", true)),
            ("win", 499 - minor, CapturePhase::Won("dp_first")),
        ] {
            if amount == 0 {
                continue;
            }
            event.event_id = format!("evt_{name}");
            event.amount.minor_units = amount;
            sqlx::query(
                "INSERT INTO stripe_events(event_id,body_sha256,outcome) VALUES($1,$2,'pending')",
            )
            .bind(&event.event_id)
            .bind(&[0_u8; 32][..])
            .execute(&mut *tx)
            .await?;
            assert!(
                matches!(
                    h.coins.capture_reversal_in(&mut tx, &event, phase).await?,
                    Some(Outcome::Applied)
                ),
                "{name} {minor}"
            );
        }
        let withheld = withheld_capture_coins(&mut tx, order.order_id, 499, 100).await?;
        let remaining: i64 =
            sqlx::query_scalar("SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1")
                .bind(order.order_id)
                .fetch_one(&mut *tx)
                .await?;
        assert_eq!(withheld, minor * 100 / 499, "{minor}");
        assert_eq!(remaining, 100 - withheld, "{minor}");
        tx.rollback().await?;
    }
    h.close().await
}

#[tokio::test]
async fn postgres_money_lane_refund_boundaries_and_replay_races() -> TestResult {
    use crate::refund_policy::Refusal;
    let (mut h, mut provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    h.enable_dispute_reinstatement(&mut provider)?;
    let order = capture_refund_order(&h).await?;
    let other = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
        VALUES ($1,$2,now(),'unused','active','en')",
    )
    .bind(other)
    .bind(format!("{other}@example.invalid"))
    .execute(&h.pool)
    .await?;
    let key = Uuid::now_v7();
    assert_eq!(
        h.coins.refund_order(other, order.order_id, key, 1).await,
        Err(Refusal::UnavailablePurchase)
    );
    let intent: Uuid =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    let dispatch = h
        .coins
        .refund_dispatch_for_order()
        .ok_or("missing dispatch")?;
    for coins in 0..=101 {
        let mut tx = h.pool.begin().await?;
        let result = dispatch
            .queue_in(&mut tx, intent, key, Some(coins), h.payer, Some(h.payer))
            .await;
        match coins {
            0 => assert_eq!(result, Err(Refusal::InvalidAmount)),
            101 => assert_eq!(result, Err(Refusal::ExceedsUnspent { available: 100 })),
            _ => {
                let refund = result?;
                assert_eq!(refund.amount.minor_units, coins * 499 / 100);
                assert_eq!(refund.amount.currency, "PLN");
                let remaining: i64 = sqlx::query_scalar(
                    "SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1",
                )
                .bind(order.order_id)
                .fetch_one(&mut *tx)
                .await?;
                assert_eq!(remaining, 100 - coins);
            }
        }
        tx.rollback().await?;
    }
    let book = || h.coins.refund_order(h.payer, order.order_id, key, 40);
    let (left, right) = tokio::join!(book(), book());
    let booked = left?;
    assert_eq!(right?, booked);
    h.assert_state(&order, OrderState::Paid, 60).await?;
    let now = webhook::now()?;
    let loss = proved_loss(&order, "race_loss", now - 2, 499);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    let (retry, applied) = tokio::join!(book(), h.deliver(&loss, StatusCode::OK));
    applied?;
    assert_eq!(retry?, booked);
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    assert_eq!(
        h.coins.refund_order(h.payer, order.order_id, key, 1).await,
        Err(Refusal::AlreadyRequested)
    );
    let win = qualified_dispute(&order, "race_win", "won", now - 1);
    h.deliver(&win, StatusCode::ACCEPTED).await?;
    let (retry, late, won) = tokio::join!(
        book(),
        h.deliver(&loss, StatusCode::OK),
        h.deliver(&win, StatusCode::OK)
    );
    assert_eq!(retry?, booked);
    assert_eq!(late?["replay"], true);
    won?;
    h.assert_state(&order, OrderState::Paid, 100).await?;
    assert_eq!(oteryn_db::outbox::claim(&h.pool, 5, 60).await?.len(), 1);
    h.close().await
}

#[tokio::test]
async fn postgres_dispute_carry_spent_and_repaid() -> TestResult {
    for (spent, repaid, reverse, units) in [
        (100, 0, false, 124),
        (100, 49, false, 124),
        (76, 0, false, 124),
        (70, 0, false, 124),
        (70, 10, false, 124),
        (100, 0, true, 124),
        (100, 0, false, 125),
    ] {
        let (mut h, mut provider) =
            Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
        h.enable_dispute_reinstatement(&mut provider)?;
        let order = capture_refund_order(&h).await?;
        let ledger = TestCoinHost(h.pool.clone()).ledger();
        let mut tx = h.pool.begin().await?;
        ledger
            .adjust_in(
                &mut tx,
                Uuid::now_v7(),
                h.payer,
                -spent,
                h.payer,
                "fixture spend",
            )
            .await?;
        tx.commit().await?;
        let now = webhook::now()?;
        let mut ids = ["dp_first", "du_second"];
        for id in ids {
            let mut loss = proved_loss(&order, id, now - 4, units);
            loss["data"]["object"]["id"] = json!(id);
            h.deliver(&loss, StatusCode::ACCEPTED).await?;
            h.run_recovery(&provider).await?;
        }
        let debt = || async {
            oteryn_wallet::outstanding_debt(&mut *h.pool.acquire().await?, h.payer).await
        };
        assert_eq!(debt().await?, units * 200 / 499 - (100 - spent));
        if repaid > 0 {
            let mut tx = h.pool.begin().await?;
            ledger
                .adjust_in(
                    &mut tx,
                    Uuid::now_v7(),
                    h.payer,
                    repaid,
                    h.payer,
                    "fixture repayment",
                )
                .await?;
            tx.commit().await?;
            assert_eq!(debt().await?, units * 200 / 499 - (100 - spent) - repaid);
        }
        if reverse {
            ids.reverse();
        }
        for (n, id) in ids.into_iter().enumerate() {
            let name = format!("win_{id}");
            let mut win = qualified_dispute(&order, &name, "won", now - 1);
            win["data"]["object"]["id"] = json!(id);
            win["data"]["object"]["amount"] = json!(units);
            h.deliver(&win, StatusCode::ACCEPTED).await?;
            h.run_recovery(&provider).await?;
            assert_eq!(h.journal_status(&format!("evt_{name}")).await?, "applied");
            assert_eq!(h.deliver(&win, StatusCode::OK).await?["replay"], true);
            let net = 100 - spent + repaid - if n == 0 { units * 100 / 499 } else { 0 };
            assert_eq!(debt().await?, (-net).max(0));
            h.assert_state(&order, OrderState::Paid, net.max(0)).await?;
        }
        h.close().await?;
    }
    Ok(())
}

async fn refund_collision_orders(h: &Harness) -> TestResult<(CoinOrder, CoinOrder, Uuid)> {
    let credited = h.new_order().await?;
    let uncredited = h.new_order().await?;
    for order in [&credited, &uncredited] {
        h.start(order).await?;
        bind_qualified_order(h, order, true).await?;
        if order.order_id == uncredited.order_id {
            sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
                .bind(h.payer)
                .execute(&h.pool)
                .await?;
        }
        h.deliver(
            &charge_capture(
                order,
                &format!("capture_{}", order.order_id.simple()),
                webhook::now()? - 31 * 86400,
                authenticated_card(),
            ),
            StatusCode::OK,
        )
        .await?;
    }
    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    h.assert_state(&credited, OrderState::Paid, 100).await?;
    h.assert_state(&uncredited, OrderState::Processing, 100)
        .await?;
    let uncredited_intent =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(uncredited.order_id)
            .fetch_one(&h.pool)
            .await?;
    Ok((credited, uncredited, uncredited_intent))
}

#[tokio::test]
async fn postgres_cross_purchase_refund_key_is_refused_in_both_booking_orders() -> TestResult {
    use crate::refund_policy::{Dispatch, JOB_KIND, Refusal};

    for staff_first in [false, true] {
        let remote = Arc::new(QualifiedRemote::default());
        let (h, stripe) = Harness::qualified(remote.clone()).await?;
        let (credited, uncredited, intent) = refund_collision_orders(&h).await?;
        let (app, cookie) = checkout_browser(&h.pool, h.coins.clone(), h.payer).await?;
        let lang = if staff_first { "pl" } else { "en" };
        let path = format!("{}?lang={lang}", checkout_path(credited.order_id));
        let get = || {
            Request::get(&path)
                .header("cookie", &cookie)
                .body(Body::empty())
        };
        let page = app.clone().oneshot(get()?).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(page.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains("name=\"refund_request\""));
        let csrf = html
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|field| field.split('"').next())
            .ok_or("checkout CSRF field")?;
        let post = |request| {
            Request::post(&path)
                .header("host", "oteryn.example")
                .header("origin", ORIGIN)
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&action=refund&coins=40&refund_request={request}"
                )))
        };
        let request = Uuid::now_v7();
        let dispatch =
            Dispatch::for_checkout(h.pool.clone(), stripe.environment.clone(), Some(stripe));
        let actor = Uuid::now_v7();
        let mut tx = h.pool.begin().await?;
        if staff_first {
            dispatch
                .queue_in(&mut tx, intent, request, None, actor, None)
                .await?;
            tx.commit().await?;
            let refused = app.clone().oneshot(post(request)?).await?;
            assert_eq!(refused.status(), StatusCode::CONFLICT);
            let body = String::from_utf8(to_bytes(refused.into_body(), 4096).await?.to_vec())?;
            assert!(body.contains("Złożono już wniosek o zwrot za ten zakup."));
        } else {
            assert_eq!(
                app.clone().oneshot(post(request)?).await?.status(),
                StatusCode::SEE_OTHER
            );
            assert_eq!(
                dispatch
                    .queue_in(&mut tx, intent, request, None, actor, None)
                    .await,
                Err(Refusal::AlreadyRequested)
            );
            tx.rollback().await?;
        }
        let jobs = oteryn_db::outbox::claim(&h.pool, 5, 60).await?;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].kind, JOB_KIND);
        dispatch.deliver(&jobs[0]).await?;
        assert!(oteryn_db::outbox::finish(&h.pool, &jobs[0], None, false).await?);
        dispatch.deliver(&jobs[0]).await?;
        let balance = if staff_first { 100 } else { 60 };
        h.assert_state(&credited, OrderState::Paid, balance).await?;
        h.assert_state(
            &uncredited,
            if staff_first {
                OrderState::Refunded
            } else {
                OrderState::Processing
            },
            balance,
        )
        .await?;
        let bindings: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM stripe_pre_credit_refunds WHERE request_id=$1),
                    (SELECT count(*) FROM wallet_operations WHERE id=$1),
                    (SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='coin_purchase.refund_queued')",
        )
        .bind(request)
        .fetch_one(&h.pool)
        .await?;
        assert_eq!(
            bindings,
            (i64::from(staff_first), i64::from(!staff_first), 1)
        );
        assert_eq!(
            remote
                .state
                .lock()
                .map_err(|_| "remote fixture lock")?
                .refunds
                .len(),
            1
        );
        if !staff_first {
            let detail = app.oneshot(get()?).await?;
            let detail = String::from_utf8(to_bytes(detail.into_body(), 65536).await?.to_vec())?;
            assert!(detail.contains("Partially refunded"));
            let panel = crate::account::router(
                h.pool.clone(),
                crate::account::Flags {
                    panel_premium_payments: true,
                },
            );
            for (lang, state) in [
                ("en", "Partially refunded"),
                ("pl", "Zwrócono część płatności"),
            ] {
                let page = panel
                    .clone()
                    .oneshot(
                        Request::get(format!("/{lang}/panel/payments"))
                            .header("cookie", &cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(page.status(), StatusCode::OK);
                let body = String::from_utf8(to_bytes(page.into_body(), 65536).await?.to_vec())?;
                assert!(body.contains(state));
                let credited = h.coins.order(h.payer, credited.request_id).await?;
                let receipt = credited.receipt_id.ok_or("credited order's receipt")?;
                let receipt_path = format!("/{lang}/panel/payments/receipts/{receipt}");
                assert!(body.contains(&receipt_path));
                let page = panel
                    .clone()
                    .oneshot(
                        Request::get(receipt_path)
                            .header("cookie", &cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(page.status(), StatusCode::OK);
            }
        }
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_legacy_refund_collision_cannot_suppress_or_acknowledge_wallet_recovery()
-> TestResult {
    use crate::refund_policy::{Dispatch, JOB_KIND};
    use oteryn_db::outbox::Cleanup;

    for (foreign_payout, coins) in [(false, 40), (true, 40), (true, 100)] {
        let remote = Arc::new(QualifiedRemote::default());
        let (h, stripe) = Harness::qualified(remote.clone()).await?;
        let (credited, uncredited, uncredited_intent) = refund_collision_orders(&h).await?;
        let request = Uuid::now_v7();
        let booking = h
            .coins
            .refund_order(h.payer, credited.order_id, request, coins)
            .await?;
        // Reproduce a pre-fix booking and its audit evidence under the same
        // UUID on the other order. Older attempts may have no tagged field.
        let mut tx = h.pool.begin().await?;
        sqlx::query(
            "INSERT INTO stripe_pre_credit_refunds(order_id,request_id,outcome) VALUES($1,$2,$3)",
        )
        .bind(uncredited.order_id)
        .bind(request)
        .bind(foreign_payout.then_some("paid"))
        .execute(&mut *tx)
        .await?;
        crate::coin_store::audit_order(
            &mut tx,
            None,
            "coin_purchase.refund_attempted",
            &uncredited.order_id.to_string(),
            request,
            Value::Null,
            json!({}),
        )
        .await?;
        if foreign_payout {
            crate::coin_store::audit_order(
                &mut tx,
                None,
                "coin_purchase.refund_dispatched",
                &uncredited.order_id.to_string(),
                request,
                Value::Null,
                json!({"coins":0,"pre_credit":true,"amount":{"minor_units":499,"currency":"PLN"}}),
            )
            .await?;
            sqlx::query("UPDATE payment_intents SET state='refunded' WHERE id=$1")
                .bind(uncredited_intent)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "UPDATE coin_purchase_orders SET state='refunded',review_required=false,
                    code='COIN_ORDER_REFUNDED_BEFORE_CREDIT' WHERE id=$1",
            )
            .bind(uncredited.order_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query("INSERT INTO coin_purchase_reversals
                    (id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome)
                    VALUES ($1,$2,$3,'refund','stripe',$4,100,0,'fenced')")
                .bind(request).bind(uncredited.order_id).bind(h.payer)
                .bind(format!("refund-policy:{request}")).execute(&mut *tx).await?;
        }
        let job: Uuid = sqlx::query_scalar(
            "UPDATE outbox SET state='dead',attempts=max_attempts
             WHERE kind=$1 AND idempotency_key=$2 RETURNING id",
        )
        .bind(JOB_KIND)
        .bind(credited.order_id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;

        let as_of = time::OffsetDateTime::now_utc();
        if foreign_payout {
            sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,'fixture',true)")
                .bind(h.payer).execute(&h.pool).await?;
            let mut db = h.pool.acquire().await?;
            assert!(oteryn_wallet::purchase_trust_in(&mut db, h.payer, as_of, 0, 1).await?);
        }

        let worker =
            Dispatch::for_checkout(h.pool.clone(), stripe.environment.clone(), Some(stripe));
        worker.clone().recovery(true).clean().await?;
        let settled: (String, bool, i64) = sqlx::query_as(
            "SELECT state, NOT EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$2),
                    (SELECT count(*) FROM audit_log WHERE request_id=$2 AND target=$3
                      AND action='coin_purchase.refund_dispatched')
             FROM outbox WHERE id=$1",
        )
        .bind(job)
        .bind(request)
        .bind(credited.order_id.to_string())
        .fetch_one(&h.pool)
        .await?;
        assert_eq!(settled, ("done".into(), true, 1));
        assert_eq!(
            remote
                .state
                .lock()
                .map_err(|_| "remote fixture lock")?
                .refunds,
            [(
                format!("refund:{}", booking.intent),
                booking.amount.minor_units
            )]
        );
        let order = h.coins.order(h.payer, credited.request_id).await?;
        let (state, code) = if coins == 100 {
            (OrderState::Refunded, "COIN_ORDER_REFUNDED")
        } else {
            (OrderState::Paid, "COIN_ORDER_PARTIALLY_REFUNDED")
        };
        assert_eq!(order.code, code);
        h.assert_state(&credited, state, 100 - coins).await?;
        if coins == 100 {
            let reversals: Vec<(Uuid, i64)> = sqlx::query_as(
                "SELECT order_id,debited FROM coin_purchase_reversals
                 WHERE order_id=ANY($1) ORDER BY debited",
            )
            .bind(vec![credited.order_id, uncredited.order_id])
            .fetch_all(&h.pool)
            .await?;
            assert_eq!(
                reversals,
                [(uncredited.order_id, 0), (credited.order_id, 100)]
            );
        }
        if foreign_payout {
            let mut db = h.pool.acquire().await?;
            assert!(!oteryn_wallet::purchase_trust_in(&mut db, h.payer, as_of, 0, 1).await?);
            let rows = sqlx::query(include_str!("reconciliation/local.sql"))
                .bind("stripe:production")
                .bind(MERCHANT)
                .bind(as_of - time::Duration::hours(1))
                .bind(time::OffsetDateTime::now_utc())
                .bind(Vec::<String>::new())
                .bind(Vec::<String>::new())
                .bind(Vec::<String>::new())
                .bind(1000_i64)
                .bind(Option::<String>::None)
                .bind(Option::<String>::None)
                .fetch_all(&mut *db)
                .await?;
            let row = rows
                .iter()
                .find(|row| {
                    row.get::<Uuid, _>("order_id") == credited.order_id
                        && row.get::<String, _>("kind") == "refund"
                })
                .ok_or("credited order reconciliation evidence")?;
            assert_eq!(row.get::<i64, _>("amount"), booking.amount.minor_units);
        }
        h.close().await?;
    }
    Ok(())
}

async fn trusted_stripe_payer(
    locale: &str,
    schema: Schema,
) -> TestResult<(Harness, StripeProvider, CoinOrder)> {
    let (h, provider) = Harness::qualified_at(Arc::new(QualifiedRemote::default()), schema).await?;
    sqlx::query("UPDATE accounts SET created_at=now()-interval '100 days',locale=$2 WHERE id=$1")
        .bind(h.payer)
        .bind(locale)
        .execute(&h.pool)
        .await?;
    sqlx::query(
        "INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,'fixture',true)",
    )
    .bind(h.payer)
    .execute(&h.pool)
    .await?;
    let timestamp = webhook::now()? - 31 * 86400;
    let mut previous = None;
    for index in 0..3 {
        let order = h.new_order().await?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        h.deliver(
            &charge_capture(
                &order,
                &format!("prior_{index}"),
                timestamp,
                authenticated_card(),
            ),
            StatusCode::OK,
        )
        .await?;
        previous = Some(order);
    }
    Ok((h, provider, previous.ok_or("prior purchase")?))
}

async fn quote_trust(h: &Harness, quote: Uuid) -> TestResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT (maturity_policy->>'trusted_at_quote')::bool FROM coin_purchase_quotes WHERE id=$1",
    )
    .bind(quote)
    .fetch_one(&h.pool)
    .await?)
}

async fn start_trusted_stripe_order(h: &Harness) -> TestResult<CoinOrder> {
    let order = h.new_order().await?;
    assert!(quote_trust(h, order.quote_id).await?);
    // Model an approved method without changing process-wide deployment settings.
    sqlx::query(
        "UPDATE coin_purchase_quotes SET maturity_policy=jsonb_set(maturity_policy,'{trust_methods}',$2)
         WHERE id=$1",
    )
    .bind(order.quote_id)
    .bind(json!(["stripe:card:pl:3ds_authenticated"]))
    .execute(&h.pool)
    .await?;
    h.start(&order).await?;
    Ok(order)
}

fn earlier_dispute(order: &CoinOrder, kind: &str, status: &str, timestamp: i64) -> Value {
    let mut notice = qualified_event(dispute(order, "pending_trust", kind, status), timestamp);
    notice["data"]["object"]["charge"] = json!(format!("ch_{}", order.order_id.simple()));
    notice["data"]["object"]["reason"] = json!("fraudulent");
    notice["data"]["object"]["amount"] = json!(100);
    notice
}

async fn stall_dispute_application(h: &Harness) -> TestResult {
    sqlx::raw_sql(
        "CREATE FUNCTION stall_dispute_application() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'fixture stalls dispute application'; END $$;
         CREATE TRIGGER stall_dispute_application BEFORE INSERT ON stripe_dispute_revisions
         FOR EACH ROW WHEN (NEW.event_id='evt_pending_trust')
         EXECUTE FUNCTION stall_dispute_application()",
    )
    .execute(&h.pool)
    .await?;
    Ok(())
}

async fn durable_hold(h: &Harness, order: &CoinOrder) -> TestResult<(i16, bool)> {
    Ok(sqlx::query_as(
        "SELECT hold_days,matures_at=purchased_at+hold_days*interval '24 hours'
         FROM wallet_purchase_lots WHERE purchase_id=$1",
    )
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?)
}

#[tokio::test]
async fn postgres_pending_earlier_dispute_holds_webhook_credit_through_worker_recovery()
-> TestResult {
    let (h, provider, previous) = trusted_stripe_payer("en", Schema::Latest).await?;
    let control = start_trusted_stripe_order(&h).await?;
    let order = start_trusted_stripe_order(&h).await?;
    bind_qualified_order(&h, &control, true).await?;
    bind_qualified_order(&h, &order, true).await?;
    let timestamp = webhook::now()?;
    let notice = earlier_dispute(&previous, "created", "needs_response", timestamp);

    let unsigned = h
        .app
        .clone()
        .oneshot(Request::post(PATH).body(Body::from(serde_json::to_vec(&notice)?))?)
        .await?;
    assert_eq!(unsigned.status(), StatusCode::UNAUTHORIZED);
    let mut mismatch = notice.clone();
    mismatch["id"] = json!("evt_wrong_dispute_currency");
    mismatch["data"]["object"]["currency"] = json!("eur");
    h.deliver(&mismatch, StatusCode::UNPROCESSABLE_ENTITY)
        .await?;
    h.deliver(
        &charge_capture(&control, "clean_trust", timestamp, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    assert_eq!(durable_hold(&h, &control).await?, (0, true));

    stall_dispute_application(&h).await?;
    h.deliver(&notice, StatusCode::SERVICE_UNAVAILABLE).await?;
    assert_eq!(h.journal_status("evt_pending_trust").await?, "pending");
    let revisions: i64 = sqlx::query_scalar("SELECT count(*) FROM stripe_dispute_revisions")
        .fetch_one(&h.pool)
        .await?;
    assert_eq!(revisions, 0);
    assert_eq!(revisions, 0);
    // Simulate a leased event retained across a worker restart, past the inbox's
    // age threshold. Its evidence must be effective throughout the lease.
    sqlx::query(
        "UPDATE stripe_verified_events SET retry_at=now()+interval '1 hour',
         received_at=now()-interval '8 days' WHERE event_id='evt_pending_trust'",
    )
    .execute(&h.pool)
    .await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_pending_trust").await?, "pending");
    let capture = charge_capture(
        &order,
        "credit_while_pending",
        timestamp,
        authenticated_card(),
    );
    h.deliver(&capture, StatusCode::OK).await?;
    h.assert_state(&order, OrderState::Paid, 500).await?;
    assert_eq!(durable_hold(&h, &order).await?, (30, true));
    assert_eq!(h.deliver(&capture, StatusCode::OK).await?["replay"], true);
    assert_eq!(h.coins.balance(h.payer).await?.transferable_coins, 400);
    let owner = oteryn_wallet::view::read_balance(&h.pool, h.payer).await?;
    assert_eq!((owner.transferable, owner.pending), (400, 100));
    let store = TestCoinHost(h.pool.clone())
        .ledger()
        .store_balance(h.payer)
        .await?;
    assert_eq!((store.transferable, store.pending), (400, 100));
    assert_eq!(store.pending_by_maturity, owner.pending_by_maturity);
    let mut snapshot = h.pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *snapshot)
        .await?;
    let staff = oteryn_wallet::admin_view::read_in(&mut snapshot, h.payer, None)
        .await?
        .ok_or("staff wallet snapshot")?;
    let new_lot = staff
        .lots
        .iter()
        .find(|lot| lot.purchase_id == order.order_id)
        .ok_or("new lot in staff wallet snapshot")?;
    assert_eq!(owner.pending_by_maturity, [(new_lot.matures_at, 100)]);
    assert_eq!(new_lot.remaining, 100);
    snapshot.commit().await?;

    sqlx::query("DROP TRIGGER stall_dispute_application ON stripe_dispute_revisions")
        .execute(&h.pool)
        .await?;
    sqlx::query(
        "UPDATE stripe_verified_events SET retry_at=now() WHERE event_id='evt_pending_trust'",
    )
    .execute(&h.pool)
    .await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_pending_trust").await?, "ignored");
    assert_eq!(h.deliver(&notice, StatusCode::OK).await?["replay"], true);
    let phases: Vec<String> = sqlx::query_scalar("SELECT status FROM stripe_dispute_revisions")
        .fetch_all(&h.pool)
        .await?;
    assert_eq!(phases, ["open"]);
    assert_eq!(durable_hold(&h, &order).await?, (30, true));
    h.close().await
}

#[tokio::test]
async fn postgres_pending_earlier_loss_holds_recovered_capture_credit() -> TestResult {
    let (h, provider, previous) = trusted_stripe_payer("en", Schema::Latest).await?;
    let order = start_trusted_stripe_order(&h).await?;
    let timestamp = webhook::now()?;
    let capture = charge_capture(
        &order,
        "recover_while_disputed",
        timestamp,
        authenticated_card(),
    );
    h.deliver(&capture, StatusCode::ACCEPTED).await?;
    h.assert_state(&order, OrderState::AwaitingPayment, 300)
        .await?;
    stall_dispute_application(&h).await?;
    let notice = earlier_dispute(&previous, "closed", "lost", timestamp);
    h.deliver(&notice, StatusCode::SERVICE_UNAVAILABLE).await?;
    sqlx::query("UPDATE stripe_verified_events SET retry_at=now()+interval '1 hour' WHERE event_id='evt_pending_trust'")
        .execute(&h.pool)
        .await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_pending_trust").await?, "pending");
    assert_eq!(
        h.journal_status("evt_recover_while_disputed").await?,
        "applied"
    );
    h.assert_state(&order, OrderState::Paid, 400).await?;
    assert_eq!(durable_hold(&h, &order).await?, (30, true));
    assert_eq!(h.deliver(&capture, StatusCode::OK).await?["replay"], true);
    h.close().await
}

#[tokio::test]
async fn postgres_reviewed_earlier_dispute_downgrades_game_quotes_after_migration() -> TestResult {
    let (h, provider, _) = trusted_stripe_payer("pl", Schema::Without(&[20261218160020])).await?;
    let previous = h.new_order().await?;
    let prior = h.coins.catalogue(h.payer, None).await?;
    let package = prior.packages.first().ok_or("package fixture")?;
    assert!(quote_trust(&h, package.quote_id).await?);

    let notice = earlier_dispute(&previous, "closed", "won", webhook::now()?);
    h.deliver(&notice, StatusCode::ACCEPTED).await?;
    sqlx::query(
        "UPDATE stripe_verified_events SET received_at=now()-interval '8 days'
         WHERE event_id='evt_pending_trust'",
    )
    .execute(&h.pool)
    .await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_pending_trust").await?, "review");
    oteryn_db::migrate(&h.pool).await?;
    // A late binding makes the retained notice attributable even
    // before a charge capture is recorded.
    h.start(&previous).await?;
    bind_qualified_order(&h, &previous, true).await?;
    let game = h.coins.catalogue(h.payer, None).await?;
    let game_quote = game.packages.first().ok_or("package fixture")?.quote_id;
    assert!(!quote_trust(&h, game_quote).await?);

    let stripe_routes = crate::coin_http::router(h.pool.clone(), Some(h.coins.clone()));
    let disabled_routes = crate::coin_http::router(h.pool.clone(), None);
    for locale in ["pl", "en"] {
        for router in [&stripe_routes, &disabled_routes] {
            let response = router
                .clone()
                .oneshot(
                    Request::get(format!("/{locale}/panel/payments/coin-checkout"))
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }
    let response = disabled_routes
        .oneshot(
            Request::get("/api/v1/native-account/coin-purchases/catalogue").body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    h.close().await
}

#[tokio::test]
async fn postgres_pending_earlier_inquiry_holds_payer_reconcile_credit() -> TestResult {
    let (h, provider, previous) = trusted_stripe_payer("pl", Schema::Latest).await?;
    let order = start_trusted_stripe_order(&h).await?;
    bind_qualified_order(&h, &order, true).await?;
    let timestamp = webhook::now()?;
    // A pending refund on this order forces the signed capture onto the real
    // payer reconcile path. Its worker will apply it before reconciliation.
    let refund = partial_reversal(&order, "reconcile_trust_refund", false, timestamp, true);
    h.deliver(&refund, StatusCode::ACCEPTED).await?;
    h.deliver(
        &charge_capture(
            &order,
            "reconcile_trust_capture",
            timestamp,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    h.assert_state(&order, OrderState::Processing, 300).await?;
    assert!(matches!(
        h.coins.reconcile(h.payer, order.request_id).await,
        Err(CoinError::Conflict)
    ));
    h.run_recovery(&provider).await?;
    assert_eq!(
        h.journal_status("evt_reconcile_trust_refund").await?,
        "applied"
    );

    stall_dispute_application(&h).await?;
    let notice = earlier_dispute(&previous, "created", "warning_needs_response", timestamp);
    h.deliver(&notice, StatusCode::SERVICE_UNAVAILABLE).await?;
    assert!(matches!(
        h.coins.reconcile(Uuid::now_v7(), order.request_id).await,
        Err(CoinError::NotFound)
    ));
    let restarted = h.service(&provider)?;
    let reconciled = restarted.reconcile(h.payer, order.request_id).await?;
    assert_eq!(reconciled.state, OrderState::Paid);
    h.assert_state(&order, OrderState::Paid, 375).await?;
    assert_eq!(durable_hold(&h, &order).await?, (30, true));
    let replay = restarted.reconcile(h.payer, order.request_id).await?;
    assert_eq!(replay.state, OrderState::Paid);
    assert!(reconciled.receipt_id.is_some());
    assert_eq!(replay.receipt_id, reconciled.receipt_id);
    h.assert_state(&order, OrderState::Paid, 375).await?;
    h.close().await
}

#[tokio::test]
async fn postgres_operator_closes_expired_stripe_refund_without_reposting() -> TestResult {
    expired_stripe_refund_disposition(false).await
}

#[tokio::test]
async fn postgres_operator_closes_expired_pre_credit_refund_and_unblocks_credit() -> TestResult {
    expired_stripe_refund_disposition(true).await
}

async fn expired_stripe_refund_disposition(pre_credit: bool) -> TestResult {
    use crate::refund_policy::{Dispatch, JOB_KIND, UNPAID_CODE};
    use oteryn_db::outbox::{self, Cleanup};

    let remote = Arc::new(QualifiedRemote::default());
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    if pre_credit {
        sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
            .bind(h.payer)
            .execute(&h.pool)
            .await?;
    }
    h.deliver(
        &charge_capture(
            &order,
            "operator_capture",
            webhook::now()?,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;

    let actor = Uuid::now_v7();
    let intent: Uuid =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    let worker = || {
        Dispatch::for_checkout(
            h.pool.clone(),
            provider.environment.clone(),
            Some(provider.clone()),
        )
    };
    let booking = if pre_credit {
        let mut tx = h.pool.begin().await?;
        let refund = worker()
            .queue_in(&mut tx, intent, Uuid::now_v7(), None, actor, None)
            .await?;
        tx.commit().await?;
        sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
            .bind(h.payer)
            .execute(&h.pool)
            .await?;
        refund
    } else {
        h.coins
            .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
            .await?
    };
    sqlx::query("UPDATE outbox SET max_attempts=1 WHERE kind=$1 AND idempotency_key=$2")
        .bind(JOB_KIND)
        .bind(order.order_id.to_string())
        .execute(&h.pool)
        .await?;
    let jobs = outbox::claim(&h.pool, 5, 60).await?;
    let [job] = jobs.as_slice() else {
        return Err("expected a single booked refund".into());
    };
    assert!(worker().verify_expired_unpaid(job.id).await.is_err());

    // A restored historic attempt can have the pre-tagging audit shape.
    sqlx::query(
        "INSERT INTO audit_log(action,target,request_id,before,after,created_at)
             VALUES ('coin_purchase.refund_attempted',$1,$2,'null','{}',now()-interval '25 hours')",
    )
    .bind(order.order_id.to_string())
    .bind(booking.request_id)
    .execute(&h.pool)
    .await?;
    assert!(worker().verify_expired_unpaid(job.id).await.is_err()); // live lease
    assert!(worker().deliver(job).await.is_err());
    assert!(outbox::finish(&h.pool, job, Some("test delivery exhausted"), false).await?);
    let separate_pool = PgPoolOptions::new()
        .connect_with(
            (*h.pool.connect_options())
                .clone()
                .options([("search_path", h.schema.as_str())]),
        )
        .await?;
    let operator = || {
        Dispatch::for_checkout(
            separate_pool.clone(),
            provider.environment.clone(),
            Some(provider.clone()),
        )
    };
    sqlx::query("UPDATE outbox SET run_after=clock_timestamp() WHERE id=$1")
        .bind(job.id)
        .execute(&h.pool)
        .await?;
    // The worker never reposts after the idempotency window or settles the
    // booking without provider evidence; the job stays dead for an operator.
    worker().recovery(true).clean().await?;
    let state: String = sqlx::query_scalar("SELECT state FROM outbox WHERE id=$1")
        .bind(job.id)
        .fetch_one(&h.pool)
        .await?;
    assert_eq!(state, "dead");

    // A pending Stripe refund with no tag still prevents returning coins.
    remote
        .state
        .lock()
        .map_err(|_| "remote fixture lock")?
        .successful_refund = Some(json!({
        "id":"re_pending", "status":"pending", "amount":1, "currency":"pln",
        "payment_intent":pi(&order), "metadata":{},
    }));
    assert!(operator().verify_expired_unpaid(job.id).await.is_err());
    remote
        .state
        .lock()
        .map_err(|_| "remote fixture lock")?
        .successful_refund = None;

    let dispatch = operator();
    let evidence = "case-operator-fixture";
    let proof = dispatch.verify_expired_unpaid(job.id).await?;
    let mut tx = separate_pool.begin().await?;
    assert!(matches!(
        dispatch
            .close_expired_unpaid_in(&mut tx, proof, h.payer, evidence)
            .await,
        Err(Error::AccountDenied)
    ));
    tx.rollback().await?;

    // A signed loss that entered the journal after readback takes precedence.
    let proof = dispatch.verify_expired_unpaid(job.id).await?;
    let mut tx = separate_pool.begin().await?;
    sqlx::query(
        "INSERT INTO stripe_verified_events(environment,merchant,event_id,kind,body_sha256,effect)
         VALUES($1,$2,'evt_concurrent_refund','charge.refunded',decode(repeat('ab',32),'hex'),$3)",
    )
    .bind(&provider.environment)
    .bind(MERCHANT)
    .bind(json!({
        "payment_intent": pi(&order),
        "action": {"Refund": {"capture": format!("ch_{}", order.order_id.simple())}}
    }))
    .execute(&mut *tx)
    .await?;
    assert!(matches!(
        dispatch
            .close_expired_unpaid_in(&mut tx, proof, actor, evidence)
            .await,
        Err(Error::IllegalTransition)
    ));
    tx.rollback().await?;

    // A rolled back settlement remains retryable, even from a separate pool.
    let proof = dispatch.verify_expired_unpaid(job.id).await?;
    let mut tx = separate_pool.begin().await?;
    dispatch
        .close_expired_unpaid_in(&mut tx, proof, actor, evidence)
        .await?;
    tx.rollback().await?;
    assert_eq!(
        h.coins.order(h.payer, order.request_id).await?.code,
        crate::refund_policy::QUEUED_CODE
    );

    let commit = |dispatch: Dispatch| {
        let pool = separate_pool.clone();
        async move {
            let proof = dispatch.verify_expired_unpaid(job.id).await?;
            let mut tx = pool.begin().await?;
            dispatch
                .close_expired_unpaid_in(&mut tx, proof, actor, evidence)
                .await?;
            tx.commit().await?;
            Ok::<(), Error>(())
        }
    };
    // Both operator invocations converge to one disposition.
    let (first, second) = tokio::join!(commit(operator()), commit(operator()));
    first?;
    second?;
    let proof = dispatch.verify_expired_unpaid(job.id).await?;
    let mut tx = separate_pool.begin().await?;
    assert!(matches!(
        dispatch
            .close_expired_unpaid_in(&mut tx, proof, actor, "different-case")
            .await,
        Err(Error::IllegalTransition)
    ));
    tx.rollback().await?;
    // Restoring the old dead-job row must not undo the retained disposition.
    sqlx::query("UPDATE outbox SET state='dead',run_after=now() WHERE id=$1")
        .bind(job.id)
        .execute(&h.pool)
        .await?;
    worker().recovery(true).clean().await?;
    worker().deliver(job).await?; // stale in-memory delivery after restart

    let durable: (String, i32, Option<String>, bool, i64, i64, String) = sqlx::query_as(
            "SELECT j.state,j.attempts,j.last_error,
                    EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$2),
                    (SELECT count(*) FROM wallet_operations
                     WHERE reference_id=$2 AND reason='coin-purchase-refund-return'),
                    (SELECT count(*) FROM audit_log WHERE request_id=$2
                     AND action='coin_purchase.expired_refund_closed_unpaid' AND actor=$3
                     AND after->>'evidence_reference'=$4),
                    o.code
             FROM outbox j JOIN coin_purchase_orders o ON o.id::text=j.idempotency_key WHERE j.id=$1",
        )
        .bind(job.id).bind(booking.request_id).bind(actor).bind(evidence).fetch_one(&h.pool).await?;
    assert_eq!(
        durable,
        (
            "done".into(),
            1,
            None,
            false,
            i64::from(!pre_credit),
            1,
            UNPAID_CODE.into()
        )
    );
    assert!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds
            .is_empty()
    );

    h.assert_state(
        &order,
        if pre_credit {
            OrderState::Processing
        } else {
            OrderState::Paid
        },
        if pre_credit { 0 } else { 100 },
    )
    .await?;
    let remaining: Option<i64> = sqlx::query_scalar(
        "SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1 AND account_id=$2",
    )
    .bind(order.order_id)
    .bind(h.payer)
    .fetch_optional(&h.pool)
    .await?;
    assert_eq!(remaining, (!pre_credit).then_some(100));
    let catalogue = h.coins.catalogue(h.payer, None).await?;
    assert_eq!(
        catalogue.recent_orders.first().map(|row| row.code.as_str()),
        Some(UNPAID_CODE)
    );
    let cookie = crate::account::test_session_cookie(&h.pool, h.payer).await?;
    let checkout = crate::coin_http::router(h.pool.clone(), Some(h.coins.clone()));
    let flags = crate::account::Flags {
        panel_premium_payments: true,
    };
    let history_with_refunds = crate::account::router_with_refunds(
        h.pool.clone(),
        flags,
        Some(crate::refund_policy::Dispatch::for_checkout(
            h.pool.clone(),
            provider.environment.clone(),
            Some(provider.clone()),
        )),
    );
    let history_without_refunds = crate::account::router_with_refunds(h.pool.clone(), flags, None);
    for (lang, label) in [
        ("pl", "Zwrot zamknięto bez wypłaty."),
        ("en", "Refund closed without a payout."),
    ] {
        let detail = format!("{}?lang={lang}", checkout_path(order.order_id));
        let history_path = format!("/{lang}/panel/payments");
        for (app, path) in [
            (checkout.clone(), detail.clone()),
            (history_with_refunds.clone(), history_path.clone()),
            (history_without_refunds.clone(), history_path),
        ] {
            let response = app
                .oneshot(
                    Request::get(path)
                        .header("cookie", &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            assert!(html.contains(label));
            assert!(!html.contains("name=\"refund_request\""));
            assert!(!html.contains(&format!("href=\"{detail}\"")));
        }
    }
    // The real owner download includes the order and Wallet outcome while
    // keeping the operator's evidence reference private.
    use oteryn_identity::export::{ExportConfig, stream_download};
    use sha2::{Digest, Sha256};
    let (_, token) = cookie.split_once('=').ok_or("browser session cookie")?;
    let config = ExportConfig { enabled: true };
    assert!(matches!(
        stream_download(&h.pool, &config, token).await,
        Err(StatusCode::FORBIDDEN)
    ));
    let session_hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '5 minutes' WHERE id_hash=$1")
        .bind(&session_hash[..])
        .execute(&h.pool)
        .await?;
    let body = stream_download(&h.pool, &config, token)
        .await
        .map_err(|status| status.to_string())?;
    let snapshot = to_bytes(body, 1_048_576).await?;
    assert!(!std::str::from_utf8(&snapshot)?.contains(evidence));
    let exported: Value = serde_json::from_slice(&snapshot)?;
    assert_eq!(exported["coin_purchase_orders"][0]["code"], UNPAID_CODE);
    assert_eq!(
        exported["wallet_incoming_capacity"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );
    if pre_credit {
        let current = h.coins.reconcile(h.payer, order.request_id).await?;
        assert_eq!(current.state, OrderState::Paid);
        h.assert_state(&order, OrderState::Paid, 100).await?;
    }
    separate_pool.close().await;
    h.close().await
}

#[tokio::test]
async fn postgres_stripe_checkout_shows_status_and_only_offers_eligible_payment() -> TestResult {
    let remote = Arc::new(QualifiedRemote::default());
    let (h, mut provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    let legacy = h.new_order().await?;
    // An order written before the maturity-policy cutover has a NULL quote policy.
    sqlx::query("UPDATE coin_purchase_quotes SET maturity_policy=NULL WHERE id=$1")
        .bind(legacy.quote_id)
        .execute(&h.pool)
        .await?;
    provider.merchant = Some("acct_replacement".into());
    let restarted = h.service(&provider)?;

    for (coins, order, reason) in [
        (h.coins.clone(), &order, None),
        (h.coins.clone(), &legacy, Some("purchase_requote_required")),
        (restarted, &order, Some("purchase_requote_required")),
        (h.coins.clone(), &order, Some("coin_purchase_hold")),
    ] {
        if reason == Some("coin_purchase_hold") {
            oteryn_db::test_support::coin_chargeback_hold(&h.pool, h.payer).await?;
        }
        let (app, cookie) = checkout_browser(&h.pool, coins, h.payer).await?;
        let (_, session) = cookie.split_once('=').ok_or("session cookie")?;
        let csrf: String = sqlx::query_scalar(
            "SELECT csrf_token FROM web_sessions WHERE account_id=$1 AND id_hash=sha256(convert_to($2,'UTF8'))",
        )
        .bind(h.payer)
        .bind(session)
        .fetch_one(&h.pool)
        .await?;
        for (lang, status, continue_label) in [
            ("en", "Awaiting payment", "Continue to Stripe"),
            ("pl", "Oczekuje na płatność", "Przejdź do Stripe"),
        ] {
            let path = format!("{}?lang={lang}", checkout_path(order.order_id));
            let get = |path: &str| {
                Request::get(path)
                    .header("cookie", &cookie)
                    .body(Body::empty())
            };
            let post = |token: &str, action: &str| {
                Request::post(&path)
                    .header("origin", ORIGIN)
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={token}&action={action}")))
            };
            let assert_page = |html: &str, offered| {
                assert!(html.contains(&format!("<html lang=\"{lang}\">")));
                assert!(html.contains(&format!("data-payment-state>{status}</dd>")));
                assert_eq!(html.contains(continue_label), offered, "{lang}: {reason:?}");
                assert_eq!(html.contains("name=\"action\" value=\"stripe\""), offered);
            };
            let page = app.clone().oneshot(get(&path)?).await?;
            assert_eq!(page.status(), StatusCode::OK);
            let html = to_bytes(page.into_body(), 65536).await?;
            assert_page(std::str::from_utf8(&html)?, reason.is_none());

            if reason.is_none() {
                for (token, action, refusal) in [
                    ("invalid", "stripe", StatusCode::FORBIDDEN),
                    (csrf.as_str(), "unknown", StatusCode::BAD_REQUEST),
                ] {
                    let response = app.clone().oneshot(post(token, action)?).await?;
                    assert_eq!(response.status(), refusal);
                }
                for returned in ["success", "cancel"] {
                    let url = format!("{path}&stripe_return={returned}");
                    let page = app.clone().oneshot(get(&url)?).await?;
                    assert_eq!(page.status(), StatusCode::OK);
                    let html = to_bytes(page.into_body(), 65536).await?;
                    assert_page(std::str::from_utf8(&html)?, false);
                }
            }
            let response = app.clone().oneshot(post(&csrf, "stripe")?).await?;
            if reason.is_some() {
                assert_eq!(response.status(), StatusCode::CONFLICT);
                let html = to_bytes(response.into_body(), 65536).await?;
                assert_page(std::str::from_utf8(&html)?, false);
            } else {
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                assert_eq!(
                    response.headers()["location"].to_str()?,
                    format!(
                        "https://checkout.stripe.com/c/pay/{}",
                        order.order_id.simple()
                    )
                );
            }
        }
        let refusals: Vec<String> = sqlx::query_scalar(
            "SELECT after->>'reason' FROM audit_log WHERE action='coin_purchase.payment_refused'
             AND request_id=$1 AND after->>'stage'='checkout' ORDER BY id",
        )
        .bind(order.order_id)
        .fetch_all(&h.pool)
        .await?;
        if let Some(reason) = reason {
            assert_eq!(refusals.iter().filter(|entry| *entry == reason).count(), 2);
        } else {
            assert!(refusals.is_empty());
        }
        assert_eq!(
            h.coins.order(h.payer, order.request_id).await?.state,
            OrderState::AwaitingPayment
        );
    }

    let bindings: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        "SELECT r.order_id,r.merchant,r.status,i.provider_reference
         FROM stripe_checkout_requests r JOIN payment_intents i ON i.id=r.request_key",
    )
    .fetch_all(&h.pool)
    .await?;
    assert_eq!(
        bindings,
        [(
            order.order_id,
            MERCHANT.into(),
            "bound".into(),
            format!("cs_{}", order.order_id.simple())
        )]
    );
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .requests
            .len(),
        1
    );
    assert_eq!(h.coins.balance(h.payer).await?.available_coins, 0);
    h.close().await
}

#[tokio::test]
async fn postgres_exhausted_native_refund_is_visible_to_the_browser_payer() -> TestResult {
    let (h, _provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(
            &order,
            "exhausted",
            webhook::now()? - 5,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    sqlx::query("UPDATE coin_purchase_orders SET code=$2 WHERE id=$1")
        .bind(order.order_id)
        .bind(crate::refund_policy::QUEUED_CODE)
        .execute(&h.pool)
        .await?;
    sqlx::query(
        "INSERT INTO outbox (kind,payload,idempotency_key,state,attempts,max_attempts)
         SELECT 'payments.coin_refund',
                jsonb_build_object('order',o.id::text,'intent',o.payment_intent_id::text),
                o.id::text,'pending',0,3
         FROM coin_purchase_orders o WHERE o.id=$1",
    )
    .bind(order.order_id)
    .execute(&h.pool)
    .await?;
    let codes =
        |orders: Vec<CoinOrder>| -> Vec<String> { orders.into_iter().map(|o| o.code).collect() };
    let queued = crate::refund_policy::QUEUED_CODE.to_owned();
    let exhausted = crate::refund_policy::EXHAUSTED_CODE.to_owned();
    // A refund still being delivered stays queued everywhere.
    assert_eq!(
        codes(h.coins.order_history(h.payer, true, None).await?.0),
        [queued.as_str()]
    );
    assert_eq!(
        h.coins
            .checkout_status(h.payer, order.order_id)
            .await?
            .order
            .code,
        queued
    );
    sqlx::query(
        "UPDATE outbox SET state='dead',attempts=max_attempts
         WHERE kind='payments.coin_refund' AND idempotency_key=$1::text",
    )
    .bind(order.order_id)
    .execute(&h.pool)
    .await?;
    let shown = h
        .coins
        .checkout_status(h.payer, order.order_id)
        .await?
        .order;
    assert_eq!(shown.code, exhausted);
    assert_eq!(shown.display_state(), "coin-refund-exhausted");
    assert_eq!(
        codes(h.coins.order_history(h.payer, true, None).await?.0),
        [exhausted]
    );
    // The native client contract keeps its frozen code set.
    assert_eq!(
        codes(h.coins.order_history(h.payer, false, None).await?.0),
        [queued]
    );
    h.close().await
}

#[tokio::test]
async fn postgres_chargeback_after_closed_held_capture_moves_the_order() -> TestResult {
    for live in [true, false] {
        let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote {
            sandbox: !live,
            ..QualifiedRemote::default()
        }))
        .await?;
        let order = h.new_order().await?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, live).await?;
        let timestamp = webhook::now()?;
        let mut refund = partial_reversal(&order, "closed_hold_refund", false, timestamp, live);
        refund["data"]["object"]["amount_refunded"] = json!(499);
        h.deliver(&refund, StatusCode::ACCEPTED).await?;
        let mut capture = charge_capture(
            &order,
            "closed_hold_capture",
            timestamp,
            authenticated_card(),
        );
        capture["livemode"] = json!(live);
        h.deliver(&capture, StatusCode::OK).await?;
        h.run_recovery(&provider).await?;
        let closed = h.coins.order(h.payer, order.request_id).await?;
        assert_eq!(closed.code, "COIN_ORDER_REFUNDED_BEFORE_CREDIT");

        let mut lost = qualified_dispute(&order, "closed_hold_loss", "lost", timestamp);
        lost["data"]["object"]["amount"] = json!(499);
        lost["livemode"] = json!(live);
        lost["data"]["object"]["balance_transactions"] = json!([{
            "id":"txn_closed_hold","currency":"pln","reporting_category":"dispute",
            "amount":-499,"fee":0,"net":-499
        }]);
        h.deliver(&lost, StatusCode::ACCEPTED).await?;
        h.run_recovery(&provider).await?;
        assert_eq!(h.journal_status("evt_closed_hold_loss").await?, "applied");
        let charged = h.coins.order(h.payer, order.request_id).await?;
        assert_eq!(charged.state, OrderState::Chargeback);
        assert_eq!(charged.code, "COIN_ORDER_CHARGEBACK_BEFORE_CREDIT");
        assert_eq!(charged.revision, closed.revision + 1);
        assert_eq!(charged.receipt_id, None);
        let intent: String = sqlx::query_scalar(
            "SELECT i.state FROM payment_intents i
             JOIN coin_purchase_orders o ON o.payment_intent_id=i.id WHERE o.id=$1",
        )
        .bind(order.order_id)
        .fetch_one(&h.pool)
        .await?;
        assert_eq!(intent, "chargeback");
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_reviewed_dispute_event_still_blocks_refund() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    let now = webhook::now()?;
    // The dispute arrives before its checkout is bound and expires into review.
    let mut open = qualified_dispute(&order, "reviewed_open", "needs_response", now - 20);
    open["data"]["object"]["amount"] = json!(125);
    h.deliver(&open, StatusCode::ACCEPTED).await?;
    sqlx::query(
        "UPDATE stripe_verified_events SET outcome='review' WHERE event_id='evt_reviewed_open'",
    )
    .execute(&h.pool)
    .await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(&order, "reviewed_capture", now - 30, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    let revisions: i64 = sqlx::query_scalar("SELECT count(*) FROM stripe_dispute_revisions")
        .fetch_one(&h.pool)
        .await?;
    assert_eq!(revisions, 0);
    let intent: Uuid =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    let dispatch = crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider.clone()),
    );
    let mut tx = h.pool.begin().await?;
    let preview = dispatch.preview_in(&mut tx, intent, None).await;
    assert!(matches!(
        preview,
        Err(crate::refund_policy::Refusal::UnavailablePurchase)
    ));
    tx.rollback().await?;
    h.close().await
}

#[tokio::test]
async fn postgres_late_win_restores_linked_seller_lot_for_subsequent_refund() -> TestResult {
    use oteryn_wallet::bazaar_funding;

    let (mut h, mut provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    h.enable_dispute_reinstatement(&mut provider)?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    let now = webhook::now()?;
    h.deliver(
        &charge_capture(
            &order,
            "seller_capture",
            now - 181 * 86_400,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    let seller = Uuid::now_v7();
    let listing = Uuid::now_v7();
    let sale = Uuid::now_v7();
    let capture = Uuid::now_v7();
    let reserve = Uuid::now_v7();
    let mut tx = h.pool.begin().await?;
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
                 VALUES($1,'seller@example.invalid',now(),'fixture','active','pl')",
    )
    .bind(seller)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
        .bind(seller)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at,
                      leader,leader_max,reservation,tibia_funding,mature_coin_funding)
                 VALUES($1,$2,'character','auction','coins',100,false,'completed',now(),$3,100,$1,true,true)")
        .bind(listing).bind(seller).bind(h.payer).execute(&mut *tx).await?;
    sqlx::query(
        "INSERT INTO bazaar_settlements(id,listing_id,buyer,seller,currency,amount,commission,
                      seller_net,reservation,idempotency_key,completed_at)
                 VALUES($1,$2,$3,$4,'coins',100,10,90,$2,'fixture',now())",
    )
    .bind(sale)
    .bind(listing)
    .bind(h.payer)
    .bind(seller)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,counterparty_id,amount,reference_id)
         VALUES($1,'capture',$2,$3,100,$4)",
    )
    .bind(capture)
    .bind(h.payer)
    .bind(seller)
    .bind(sale)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
         VALUES(uuidv7(),$1,$2,-100,0)",
    )
    .bind(capture)
    .bind(h.payer)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE wallet_purchase_lots SET remaining=0 WHERE purchase_id=$1")
        .bind(order.order_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO wallet_lot_allocations(operation_id,position,purchase_id,coins,was_pending)
                 VALUES($1,1,$2,100,false)",
    )
    .bind(capture)
    .bind(order.order_id)
    .execute(&mut *tx)
    .await?;
    bazaar_funding::credit_sale_in(&mut tx, capture, sale, seller, 100, 90).await?;
    tx.commit().await?;

    let ledger = TestCoinHost(h.pool.clone()).ledger();
    let mut tx = h.pool.begin().await?;
    ledger.reserve_in(&mut tx, reserve, seller, 90).await?;
    tx.commit().await?;
    let original = ledger.maturity_balance(seller).await?;
    assert_eq!(original.reserved, 90);
    let loss = qualified_dispute(&order, "seller_loss", "lost", now - 3);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    let mut db = h.pool.acquire().await?;
    assert_eq!(oteryn_wallet::outstanding_debt(&mut db, seller).await?, 90);
    drop(db);
    ledger.release(Uuid::now_v7(), seller, reserve).await?;
    assert_eq!(ledger.maturity_balance(seller).await?.available, 0);

    let win = qualified_dispute(&order, "seller_win", "won", now - 1);
    h.deliver(&win, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.deliver(&win, StatusCode::OK).await?["replay"], true);
    let restored = ledger.maturity_balance(seller).await?;
    assert_eq!(
        (restored.available, restored.pending, restored.transferable),
        (90, 0, 90)
    );
    h.assert_state(&order, OrderState::Paid, 0).await?;
    let remaining: i64 = sqlx::query_scalar(
        "SELECT l.remaining FROM wallet_purchase_lots l
         JOIN wallet_bazaar_sale_allocations a ON a.seller_lot_id=l.purchase_id WHERE a.sale_id=$1",
    )
    .bind(sale)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(remaining, 90);
    let mut full = partial_reversal(&order, "seller_refund", false, now, true);
    full["data"]["object"]["amount_refunded"] = json!(499);
    h.deliver(&full, StatusCode::OK).await?;
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    assert_eq!(ledger.maturity_balance(seller).await?.available, 0);
    let mut db = h.pool.acquire().await?;
    assert_eq!(oteryn_wallet::outstanding_debt(&mut db, seller).await?, 0);
    drop(db);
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
        Err(crate::coin_store::CoinError::Unavailable)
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
    let (browser_history, _) = h.coins.order_history(h.payer, true, None).await?;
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
            .order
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
        Err(crate::coin_store::CoinError::Unavailable)
    ));
    assert!(matches!(
        h.coins.checkout(Uuid::now_v7(), old.order_id).await,
        Err(crate::coin_store::CoinError::NotFound)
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
    let (app, cookie) = checkout_browser(&h.pool, Arc::new(sandbox), h.payer).await?;
    for locale in ["en", "pl"] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/{locale}/panel/payments/coin-checkout"))
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 128 * 1024).await?;
        let html = std::str::from_utf8(&body)?;
        assert!(html.contains(&format!(
            "href=\"{}?lang={locale}\"",
            checkout_path(old.order_id)
        )));
        assert!(!html.contains(&format!(
            "href=\"{}?lang={locale}\"",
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
        Err(crate::coin_store::CoinError::Conflict)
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
async fn postgres_expired_booking_after_win_applies_separate_partial_refund() -> TestResult {
    expired_dispute_booking(Some(125), false).await
}

#[tokio::test]
async fn postgres_expired_booking_releases_when_posted_loss_delays_win_and_refund() -> TestResult {
    expired_dispute_booking(Some(125), true).await
}

async fn expired_dispute_booking(separate_refund: Option<i64>, posted_loss: bool) -> TestResult {
    use crate::refund_policy::{Dispatch, Refusal};
    use oteryn_db::outbox::Cleanup;

    let remote = Arc::new(QualifiedRemote {
        refund_conflict: true,
        external_refunded: AtomicBool::new(separate_refund.is_some()),
        external_refund_amount: separate_refund,
        ..Default::default()
    });
    let (mut h, mut provider) = Harness::qualified(remote.clone()).await?;
    h.enable_dispute_reinstatement(&mut provider)?;
    let order = h.new_order().await?;
    let legacy = h.new_order().await?;
    let now = webhook::now()?;
    for (order, capture) in [(&order, "open_capture"), (&legacy, "legacy_capture")] {
        h.start(order).await?;
        bind_qualified_order(&h, order, true).await?;
        h.deliver(
            &charge_capture(order, capture, now - 10, authenticated_card()),
            StatusCode::OK,
        )
        .await?;
    }
    if posted_loss {
        let mut open = qualified_dispute(&legacy, "legacy_dispute", "needs_response", now - 5);
        open["data"]["object"]["amount"] = json!(125);
        h.deliver(&open, StatusCode::OK).await?;
        let lost = partial_reversal(&legacy, "legacy_lost", true, now - 4, true);
        h.deliver(&lost, StatusCode::ACCEPTED).await?;
        h.run_recovery(&provider).await?;
        h.assert_state(&legacy, OrderState::Paid, 175).await?;
    }
    let booking = h
        .coins
        .refund_order(h.payer, legacy.order_id, Uuid::now_v7(), 40)
        .await?;
    let jobs = oteryn_db::outbox::claim(&h.pool, 1, 60).await?;
    let dispatch = Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider.clone()),
    );
    // An old provider attempt left no refund object and had no payout disposition.
    sqlx::query(
        "INSERT INTO audit_log (action,target,request_id,before,after,created_at)
         VALUES ('coin_purchase.refund_attempted',$1,$2,'null','{\"tagged\":true}',now()-interval '25 hours')",
    ).bind(legacy.order_id.to_string()).bind(booking.request_id).execute(&h.pool).await?;
    sqlx::query(
        "UPDATE outbox SET state='dead', attempts=max_attempts, leased_until=NULL WHERE id=$1",
    )
    .bind(jobs[0].id)
    .execute(&h.pool)
    .await?;
    h.deliver(
        &qualified_dispute(&order, "open_dispute", "needs_response", now - 5),
        StatusCode::OK,
    )
    .await?;
    if !posted_loss {
        h.deliver(
            &qualified_dispute(&legacy, "legacy_dispute", "needs_response", now - 5),
            StatusCode::OK,
        )
        .await?;
    }
    assert!(matches!(
        h.coins
            .refund_order(h.payer, order.order_id, Uuid::now_v7(), 40)
            .await,
        Err(Refusal::UnavailablePurchase)
    ));
    if posted_loss {
        dispatch.clean().await?;
    } else {
        assert!(dispatch.clean().await.is_err());
    }
    h.assert_state(
        &legacy,
        OrderState::Paid,
        if posted_loss { 135 } else { 160 },
    )
    .await?;
    sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
        .bind(jobs[0].id)
        .execute(&h.pool)
        .await?;
    let mut won = qualified_dispute(&legacy, "legacy_won", "won", now - 1);
    if posted_loss {
        won["data"]["object"]["amount"] = json!(125);
    }
    h.deliver(
        &won,
        if posted_loss {
            StatusCode::ACCEPTED
        } else {
            StatusCode::OK
        },
    )
    .await?;
    dispatch.clean().await?;
    if posted_loss {
        assert_eq!(h.journal_status("evt_legacy_won").await?, "pending");
        h.run_recovery(&provider).await?;
        h.run_recovery(&provider).await?;
        assert_eq!(h.journal_status("evt_legacy_won").await?, "applied");
    }
    let expected = if separate_refund.is_some() { 175 } else { 200 };
    h.assert_state(&legacy, OrderState::Paid, expected).await?;
    dispatch.clean().await?;
    h.assert_state(&legacy, OrderState::Paid, expected).await?;
    let (outbox, capacity): (String, bool) = sqlx::query_as(
        "SELECT state,EXISTS(SELECT FROM wallet_incoming_capacity WHERE id=$2) FROM outbox WHERE id=$1",
    ).bind(jobs[0].id).bind(booking.request_id).fetch_one(&h.pool).await?;
    assert_eq!((outbox.as_str(), capacity), ("done", false));
    assert!(
        remote
            .state
            .lock()
            .map_err(|_| "mock poisoned")?
            .refunds
            .is_empty(),
    );
    h.close().await
}

#[tokio::test]
async fn postgres_win_restores_early_withholding_at_original_maturity() -> TestResult {
    for independent_refund in [false, true] {
        let (mut h, mut provider) =
            Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
        h.enable_dispute_reinstatement(&mut provider)?;
        let order = h.new_order().await?;
        h.start(&order).await?;
        bind_qualified_order(&h, &order, true).await?;
        let now = webhook::now()?;
        let mut loss = partial_reversal(&order, "withheld_loss", true, now - 3, true);
        loss["data"]["object"]["balance_transactions"] = json!([{
            "id":"txn_withheld_loss", "currency":"pln", "reporting_category":"dispute",
            "amount":-125, "fee":0, "net":-125,
        }]);
        h.deliver(&loss, StatusCode::ACCEPTED).await?;
        h.deliver(
            &charge_capture(&order, "withheld_capture", now - 4, authenticated_card()),
            StatusCode::OK,
        )
        .await?;
        h.assert_state(&order, OrderState::Processing, 0).await?;
        h.run_recovery(&provider).await?;
        assert!(matches!(
            h.coins.reconcile(Uuid::now_v7(), order.request_id).await,
            Err(CoinError::NotFound)
        ));
        h.coins.reconcile(h.payer, order.request_id).await?;
        h.assert_state(&order, OrderState::Paid, 75).await?;
        let maturity = || {
            sqlx::query_scalar::<_, time::OffsetDateTime>(
                "SELECT matures_at FROM wallet_purchase_lots WHERE purchase_id=$1",
            )
            .bind(order.order_id)
            .fetch_one(&h.pool)
        };
        let original = maturity().await?;
        if independent_refund {
            h.deliver(
                &partial_reversal(&order, "withheld_refund", false, now - 2, true),
                StatusCode::OK,
            )
            .await?;
            h.assert_state(&order, OrderState::Paid, 50).await?;
        }
        let mut win = qualified_dispute(&order, "withheld_win", "won", now - 1);
        win["data"]["object"]["amount"] = json!(126);
        h.deliver(&win, StatusCode::UNPROCESSABLE_ENTITY).await?;
        h.assert_state(
            &order,
            OrderState::Paid,
            if independent_refund { 50 } else { 75 },
        )
        .await?;
        win["id"] = json!("evt_withheld_win_valid");
        win["data"]["object"]["amount"] = json!(125);
        h.deliver(&win, StatusCode::ACCEPTED).await?;
        h.run_recovery(&provider).await?;
        let expected = if independent_refund { 75 } else { 100 };
        h.assert_state(&order, OrderState::Paid, expected).await?;
        assert_eq!(h.deliver(&win, StatusCode::OK).await?["replay"], true);
        assert_eq!(maturity().await?, original);
        let balance = h.coins.balance(h.payer).await?;
        assert_eq!(balance.transferable_coins, 0);
        assert_eq!(balance.available_coins, expected);
        let mut full = partial_reversal(&order, "withheld_final_refund", false, now, true);
        full["data"]["object"]["amount_refunded"] = json!(499);
        h.deliver(&full, StatusCode::OK).await?;
        h.assert_state(&order, OrderState::Refunded, 0).await?;
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_aged_stripe_checkout_closes_from_verified_expiry_after_restart() -> TestResult {
    let remote = Arc::new(QualifiedRemote {
        fail_first: Some(Timeout::AfterCommit),
        ..QualifiedRemote::default()
    });
    let (h, mut worker) =
        Harness::qualified_at(remote.clone(), Schema::Through(20261206103040)).await?;
    let order = h.new_order().await?;
    assert!(matches!(
        h.coins.checkout(h.payer, order.order_id).await,
        Err(CoinError::Unavailable)
    ));
    sqlx::query(
        "UPDATE stripe_checkout_requests SET created_at=now()-interval '23 hours' WHERE order_id=$1",
    )
    .bind(order.order_id)
    .execute(&h.pool)
    .await?;
    sqlx::query(
        "UPDATE coin_purchase_orders SET created_at=now()-interval '23 hours',
             stripe_checkout_started_at=now()-interval '23 hours' WHERE id=$1",
    )
    .bind(order.order_id)
    .execute(&h.pool)
    .await?;
    h.run_recovery(&worker).await?;
    h.assert_state(&order, OrderState::Processing, 0).await?;
    let expiry_worker = crate::order_expiry::OrderExpiry::with_stripe(
        h.pool.clone(),
        worker.environment.clone(),
        worker.clone(),
    );
    assert_eq!(expiry_worker.run().await?, 0);
    let expiry = qualified_event(
        session(&order, "aged_expiry", "expired", "unpaid"),
        webhook::now()?,
    );
    let mut wrong_merchant = expiry.clone();
    wrong_merchant["account"] = json!("acct_other");
    h.deliver(&wrong_merchant, StatusCode::UNAUTHORIZED).await?;
    let mut wrong_mode = expiry.clone();
    wrong_mode["livemode"] = json!(false);
    h.deliver(&wrong_mode, StatusCode::UNAUTHORIZED).await?;
    let mut wrong_metadata = expiry.clone();
    wrong_metadata["data"]["object"]["metadata"]["purchase_id"] = json!(Uuid::now_v7());
    h.deliver(&wrong_metadata, StatusCode::BAD_REQUEST).await?;
    h.assert_state(&order, OrderState::Processing, 0).await?;

    assert_eq!(
        h.deliver(&expiry, StatusCode::ACCEPTED).await?["outcome"],
        "pending"
    );
    // Restore the original verified event in the disposition left by the old
    // worker when its retry window elapsed.
    sqlx::query(
        "UPDATE stripe_verified_events SET received_at=now()-interval '8 days'
         WHERE event_id='evt_aged_expiry'",
    )
    .execute(&h.pool)
    .await?;
    h.run_recovery(&worker).await?;
    assert_eq!(h.journal_status("evt_aged_expiry").await?, "review");
    sqlx::query(
        "UPDATE stripe_verified_events SET retry_at=now() WHERE event_id='evt_aged_expiry'",
    )
    .execute(&h.pool)
    .await?;
    sqlx::query("UPDATE coin_purchase_orders SET created_at=now()-interval '25 hours' WHERE id=$1")
        .bind(order.order_id)
        .execute(&h.pool)
        .await?;
    let unsigned = h
        .app
        .clone()
        .oneshot(Request::post(PATH).body(Body::from(serde_json::to_vec(&expiry)?))?)
        .await?;
    assert_eq!(unsigned.status(), StatusCode::UNAUTHORIZED);
    let disabled = crate::provider_webhook::router(None)
        .oneshot(Request::post(PATH).body(Body::from(serde_json::to_vec(&expiry)?))?)
        .await?;
    assert_eq!(disabled.status(), StatusCode::SERVICE_UNAVAILABLE);
    h.assert_state(&order, OrderState::Processing, 0).await?;
    worker.pool = PgPoolOptions::new()
        .connect_with(
            h.pool
                .connect_options()
                .as_ref()
                .clone()
                .options([("search_path", &h.schema)]),
        )
        .await?;
    h.run_recovery(&worker).await?;
    assert_eq!(h.journal_status("evt_aged_expiry").await?, "applied");
    assert_eq!(h.deliver(&expiry, StatusCode::OK).await?["replay"], true);
    h.run_recovery(&worker).await?;
    h.assert_state(&order, OrderState::Failed, 0).await?;
    let closed = h.coins.order(h.payer, order.request_id).await?;
    assert_eq!(closed.display_state(), "cancelled");
    assert_eq!(closed.checkout_url, None);
    assert_eq!(closed.receipt_id, None);
    assert!(!closed.review_required);
    assert_eq!(h.coins.checkout(h.payer, order.order_id).await?, closed);
    assert_eq!(
        h.coins.catalogue(h.payer, None).await?.recent_orders,
        [closed]
    );
    let cookie = crate::account::test_session_cookie(&h.pool, h.payer).await?;
    let checkout = crate::coin_http::router(h.pool.clone(), Some(h.coins.clone()));
    let history = crate::account::router(
        h.pool.clone(),
        crate::account::Flags {
            panel_premium_payments: true,
        },
    );
    for (lang, cancelled) in [
        ("en", "Cancelled after 24 hours without payment"),
        ("pl", "Anulowano po 24 godzinach bez płatności"),
    ] {
        for (app, path) in [
            (
                checkout.clone(),
                format!("{}?lang={lang}", checkout_path(order.order_id)),
            ),
            (history.clone(), format!("/{lang}/panel/payments")),
        ] {
            let page = app
                .oneshot(
                    Request::get(path)
                        .header("cookie", &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(page.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(page.into_body(), 65536).await?.to_vec())?;
            assert!(html.contains(cancelled));
            assert!(!html.contains("checkout.stripe.com"));
            assert!(!html.contains(&checkout_path(order.order_id)));
            assert!(!html.contains("/payments/receipts/"));
            assert!(!html.contains("name=\"refund_request\""));
        }
    }
    let binding: (String, String, Option<String>, String) = sqlx::query_as(
        "SELECT r.status,s.session_id,s.checkout_url,i.state
         FROM stripe_checkout_requests r JOIN stripe_checkouts s USING(order_id)
         JOIN payment_intents i ON i.id=r.request_key AND i.provider_reference=s.session_id
         WHERE r.order_id=$1",
    )
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?;
    {
        let state = remote.state.lock().map_err(|_| "remote fixture lock")?;
        assert_eq!(state.requests.len(), 1);
        assert_eq!(state.sessions.len(), 1);
        assert_eq!(state.sessions[&order.order_id.to_string()]["id"], binding.1);
    }
    assert_eq!(binding.0, "bound");
    assert_eq!(binding.2, None);
    assert_eq!(binding.3, "failed");
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log WHERE action='coin_purchase.cancelled' AND target=$1",
        )
        .bind(order.order_id.to_string())
        .fetch_one(&h.pool)
        .await?,
        1
    );
    worker.pool.close().await;
    h.close().await
}

#[tokio::test]
async fn postgres_aged_stripe_checkout_refuses_conflicting_expiry_evidence() -> TestResult {
    let remote = Arc::new(QualifiedRemote {
        fail_first: Some(Timeout::AfterCommit),
        ..QualifiedRemote::default()
    });
    let (h, worker) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    assert!(matches!(
        h.coins.checkout(h.payer, order.order_id).await,
        Err(CoinError::Unavailable)
    ));
    let other = h.new_order().await?;
    h.start(&other).await?;
    sqlx::query(
        "WITH aged AS (
             UPDATE stripe_checkout_requests SET created_at=now()-interval '25 hours'
             WHERE order_id=$1 RETURNING order_id
         )
         UPDATE coin_purchase_orders o SET created_at=now()-interval '25 hours'
         FROM aged WHERE o.id=aged.order_id",
    )
    .bind(order.order_id)
    .execute(&h.pool)
    .await?;
    h.run_recovery(&worker).await?;
    let timestamp = webhook::now()?;
    let mut wrong_amount = qualified_event(
        session(&order, "aged_wrong_amount", "expired", "unpaid"),
        timestamp,
    );
    wrong_amount["data"]["object"]["amount_total"] = json!(498);
    h.deliver(&wrong_amount, StatusCode::UNPROCESSABLE_ENTITY)
        .await?;
    let mut conflicting = qualified_event(
        session(&order, "aged_conflicting_session", "expired", "unpaid"),
        timestamp,
    );
    conflicting["data"]["object"]["id"] = json!(format!("cs_{}", other.order_id.simple()));
    h.deliver(&conflicting, StatusCode::UNPROCESSABLE_ENTITY)
        .await?;
    let paid = qualified_event(
        session(&order, "aged_paid_expiry", "expired", "paid"),
        timestamp,
    );
    h.deliver(&paid, StatusCode::BAD_REQUEST).await?;
    h.assert_state(&order, OrderState::Processing, 0).await?;
    h.assert_state(&other, OrderState::AwaitingPayment, 0)
        .await?;
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT s.session_id IS NULL AND NOT EXISTS (SELECT FROM payment_intents i WHERE i.id=r.request_key)
             FROM stripe_checkouts s JOIN stripe_checkout_requests r USING(order_id) WHERE s.order_id=$1",
        )
        .bind(order.order_id)
        .fetch_one(&h.pool)
        .await?
    );

    let expiry = qualified_event(
        session(&order, "aged_fresh_expiry", "expired", "unpaid"),
        timestamp,
    );
    assert_eq!(
        h.deliver(&expiry, StatusCode::OK).await?["outcome"],
        "applied"
    );
    h.assert_state(&order, OrderState::Failed, 0).await?;
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .requests
            .len(),
        2
    );
    h.close().await
}

#[tokio::test]
async fn postgres_history_hides_refunds_blocked_by_durable_stripe_evidence() -> TestResult {
    browser_refunds_follow_stripe_evidence(true).await
}

#[tokio::test]
async fn postgres_checkout_hides_refunds_blocked_by_durable_stripe_evidence() -> TestResult {
    browser_refunds_follow_stripe_evidence(false).await
}

async fn browser_refunds_follow_stripe_evidence(history: bool) -> TestResult {
    use crate::account;

    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    let order = h.new_order().await?;
    let sibling = h.new_order().await?;
    let now = webhook::now()?;
    for (order, capture) in [
        (&order, "surface_capture"),
        (&sibling, "surface_sibling_capture"),
    ] {
        h.start(order).await?;
        bind_qualified_order(&h, order, true).await?;
        h.deliver(
            &charge_capture(order, capture, now - 10, authenticated_card()),
            StatusCode::OK,
        )
        .await?;
    }

    let cookie = account::test_session_cookie(&h.pool, h.payer).await?;
    let checkout = || {
        crate::coin_http::router(h.pool.clone(), Some(h.coins.clone())).layer(axum::Extension(
            oteryn_web::csrf::CsrfConfig {
                trusted_origins: vec![ORIGIN.into()],
                ..Default::default()
            },
        ))
    };
    let refund_form = |id| {
        let app = checkout();
        let cookie = &cookie;
        async move {
            let path = format!("{}?lang=en", checkout_path(id));
            let response = app
                .oneshot(
                    Request::get(&path)
                        .header("cookie", cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            let (_, csrf) = html
                .split_once("name=\"_csrf\" value=\"")
                .ok_or("CSRF token")?;
            let csrf = csrf.split_once('"').ok_or("CSRF token end")?.0;
            let (_, request) = html
                .split_once("name=\"refund_request\" value=\"")
                .ok_or("refund request")?;
            let request = request.split_once('"').ok_or("refund request end")?.0;
            Ok::<_, Box<dyn std::error::Error>>(
                Request::post(path)
                    .header("host", "oteryn.example")
                    .header("origin", ORIGIN)
                    .header("cookie", cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={csrf}&action=refund&coins=1&refund_request={request}"
                    )))?,
            )
        }
    };
    let open_post = refund_form(order.order_id).await?;
    let loss_post = refund_form(sibling.order_id).await?;
    let browser = |provider: &StripeProvider| -> TestResult<Router> {
        if history {
            Ok(account::router_with_refunds(
                h.pool.clone(),
                account::Flags {
                    panel_premium_payments: true,
                },
                Some(crate::refund_policy::Dispatch::for_checkout(
                    h.pool.clone(),
                    provider.environment.clone(),
                    Some(provider.clone()),
                )),
            ))
        } else {
            Ok(crate::coin_http::router(
                h.pool.clone(),
                Some(h.service(provider)?),
            ))
        }
    };
    let assert_offer = |app: Router, id, visible| {
        let cookie = cookie.clone();
        async move {
            let order_path = checkout_path(id);
            for lang in ["en", "pl"] {
                let target = if history {
                    format!("/{lang}/panel/payments")
                } else {
                    format!("{order_path}?lang={lang}")
                };
                let response = app
                    .clone()
                    .oneshot(
                        Request::get(&target)
                            .header("cookie", &cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::OK);
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
                let offer = if history {
                    assert!(html.contains("/payments/receipts/"));
                    format!("href=\"{order_path}?lang={lang}\"")
                } else {
                    assert!(html.contains(&format!("<html lang=\"{lang}\">")));
                    "name=\"refund_request\"".to_owned()
                };
                assert_eq!(html.contains(&offer), visible, "{target}, order {id}");
            }
            Ok::<_, Box<dyn std::error::Error>>(())
        }
    };
    let app = browser(&provider)?;
    assert_offer(app.clone(), order.order_id, true).await?;
    assert_offer(app.clone(), sibling.order_id, true).await?;

    // Roll back application after verified intake has committed. This keeps the
    // real signed event pending and rolls back any revision or ledger writes.
    sqlx::raw_sql(
        "CREATE FUNCTION fail_surface_apply() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'test application rollback'; END $$;
         CREATE TRIGGER fail_surface_apply BEFORE UPDATE OF outcome ON stripe_verified_events
         FOR EACH ROW EXECUTE FUNCTION fail_surface_apply();",
    )
    .execute(&h.pool)
    .await?;

    let open = qualified_dispute(&order, "surface_open", "needs_response", now - 8);
    h.deliver(&open, StatusCode::SERVICE_UNAVAILABLE).await?;
    assert_eq!(h.journal_status("evt_surface_open").await?, "pending");
    assert_eq!(
        checkout().oneshot(open_post).await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_offer(app.clone(), order.order_id, false).await?;
    assert_offer(app.clone(), sibling.order_id, true).await?;

    let refund = partial_reversal(&order, "surface_refund", false, now - 7, true);
    h.deliver(&refund, StatusCode::SERVICE_UNAVAILABLE).await?;
    assert_eq!(h.journal_status("evt_surface_refund").await?, "pending");
    assert_offer(app.clone(), sibling.order_id, false).await?;
    assert_eq!(
        checkout().oneshot(loss_post).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    h.assert_state(&order, OrderState::Paid, 200).await?;
    let queued: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM outbox WHERE kind=$1)")
        .bind(crate::refund_policy::JOB_KIND)
        .fetch_one(&h.pool)
        .await?;
    assert!(!queued);

    sqlx::query("DROP TRIGGER fail_surface_apply ON stripe_verified_events")
        .execute(&h.pool)
        .await?;
    drop(app);
    h.run_recovery(&provider).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_surface_open").await?, "ignored");
    assert_eq!(h.journal_status("evt_surface_refund").await?, "applied");
    assert_eq!(h.deliver(&refund, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Paid, 175).await?;
    let app = browser(&provider)?;
    assert_offer(app.clone(), order.order_id, false).await?;
    assert_offer(app.clone(), sibling.order_id, true).await?;

    let won = qualified_dispute(&order, "surface_won", "won", now - 6);
    h.deliver(&won, StatusCode::OK).await?;
    assert_offer(app.clone(), order.order_id, true).await?;
    // The terminal revision also supersedes an older open event when it
    // arrives out of order, including while that delivery is still pending.
    sqlx::query(
        "CREATE TRIGGER fail_surface_apply BEFORE UPDATE OF outcome ON stripe_verified_events
         FOR EACH ROW EXECUTE FUNCTION fail_surface_apply()",
    )
    .execute(&h.pool)
    .await?;
    let stale = qualified_dispute(&order, "surface_stale", "needs_response", now - 9);
    h.deliver(&stale, StatusCode::SERVICE_UNAVAILABLE).await?;
    assert_offer(app.clone(), order.order_id, true).await?;

    let loss = qualified_dispute(&order, "surface_loss", "lost", now - 4);
    h.deliver(&loss, StatusCode::SERVICE_UNAVAILABLE).await?;
    sqlx::query("DROP TRIGGER fail_surface_apply ON stripe_verified_events")
        .execute(&h.pool)
        .await?;
    // A future retry time cannot make unresolved evidence safe to ignore.
    sqlx::query("UPDATE stripe_verified_events SET retry_at=now()+interval '30 seconds' WHERE event_id='evt_surface_loss'")
        .execute(&h.pool).await?;
    for outcome in ["pending", "review", "rejected", "illegal_transition"] {
        if outcome != "pending" {
            sqlx::query(
                "UPDATE stripe_verified_events SET outcome=$1 WHERE event_id='evt_surface_loss'",
            )
            .bind(outcome)
            .execute(&h.pool)
            .await?;
        }
        assert_offer(app.clone(), order.order_id, false).await?;
        assert_offer(app.clone(), sibling.order_id, false).await?;
        assert!(matches!(
            h.coins
                .refund_order(h.payer, sibling.order_id, Uuid::now_v7(), 1)
                .await,
            Err(crate::refund_policy::Refusal::Unavailable)
        ));
    }

    sqlx::query(
        "INSERT INTO bazaar_reversal_waits(order_id,provider_event_id) VALUES ($1,'evt_surface_loss')",
    )
    .bind(order.order_id)
    .execute(&h.pool)
    .await?;
    assert_offer(app.clone(), sibling.order_id, true).await?;
    sqlx::query("DELETE FROM bazaar_reversal_waits WHERE order_id=$1")
        .bind(order.order_id)
        .execute(&h.pool)
        .await?;
    assert_offer(app.clone(), sibling.order_id, false).await?;

    let mut other_merchant = provider.clone();
    other_merchant.merchant = Some("acct_other".into());
    sqlx::query(
        "UPDATE stripe_verified_events SET outcome='ignored' WHERE event_id='evt_surface_loss'",
    )
    .execute(&h.pool)
    .await?;
    assert_offer(app, sibling.order_id, true).await?;
    assert_offer(browser(&other_merchant)?, sibling.order_id, false).await?;
    assert!(matches!(
        h.service(&other_merchant)?
            .refund_order(h.payer, sibling.order_id, Uuid::now_v7(), 1)
            .await,
        Err(crate::refund_policy::Refusal::UnavailablePurchase)
    ));

    h.close().await
}
async fn book_pre_credit_refund(
    h: &Harness,
    provider: &StripeProvider,
    timestamp: i64,
) -> TestResult<(CoinOrder, crate::refund_policy::Refund)> {
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(h, &order, true).await?;
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    h.deliver(
        &charge_capture(
            &order,
            "approved_pre_credit",
            timestamp,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    let intent: Uuid =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    let mut tx = h.pool.begin().await?;
    let refund = refund_worker(h, provider)
        .queue_in(&mut tx, intent, Uuid::now_v7(), None, Uuid::now_v7(), None)
        .await?;
    tx.commit().await?;
    assert_eq!((refund.coins, refund.amount.minor_units), (0, 499));
    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    Ok((order, refund))
}

fn refund_worker(h: &Harness, provider: &StripeProvider) -> crate::refund_policy::Dispatch {
    crate::refund_policy::Dispatch::for_checkout(
        h.pool.clone(),
        provider.environment.clone(),
        Some(provider.clone()),
    )
}

async fn claim_refund_job(h: &Harness) -> TestResult<oteryn_db::outbox::Job> {
    oteryn_db::outbox::claim(&h.pool, 1, 60)
        .await?
        .pop()
        .ok_or_else(|| "refund job missing".into())
}

async fn pre_credit_outcome(
    h: &Harness,
    refund: &crate::refund_policy::Refund,
) -> TestResult<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT outcome FROM stripe_pre_credit_refunds WHERE order_id=$1 AND request_id=$2",
    )
    .bind(refund.order)
    .bind(refund.request_id)
    .fetch_one(&h.pool)
    .await?)
}

async fn assert_pre_credit_settled(
    h: &Harness,
    order: &CoinOrder,
    refund: &crate::refund_policy::Refund,
    state: OrderState,
    outcome: &str,
    action: &str,
) -> TestResult {
    h.assert_state(order, state, 0).await?;
    assert_eq!(
        pre_credit_outcome(h, refund).await?.as_deref(),
        Some(outcome)
    );
    let stored: (String, Option<Uuid>, i64, i64) = sqlx::query_as(
        "SELECT i.state,o.receipt_id,
                (SELECT count(*) FROM invoices WHERE intent_id=i.id),
                (SELECT count(*) FROM audit_log WHERE action=$2 AND request_id=$3
                 AND target=o.id::text AND after->>'provider_reference' LIKE 're_%')
         FROM coin_purchase_orders o JOIN payment_intents i ON i.id=o.payment_intent_id
         WHERE o.id=$1",
    )
    .bind(refund.order)
    .bind(action)
    .bind(refund.request_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(stored, (state.as_str().into(), None, 0, 1));
    Ok(())
}

async fn assert_pre_credit_panel(h: &Harness, order: &CoinOrder, state: OrderState) -> TestResult {
    let app = crate::coin_http::router(h.pool.clone(), Some(h.coins.clone())).merge(
        crate::account::router(
            h.pool.clone(),
            crate::account::Flags {
                panel_premium_payments: true,
            },
        ),
    );
    let cookie = crate::account::test_session_cookie(&h.pool, h.payer).await?;
    let checkout = checkout_path(order.order_id);
    for lang in ["en", "pl"] {
        let expected = crate::account::Locale::parse(lang)
            .map_err(|_| "test locale")?
            .text(state.as_str());
        let history = format!("/{lang}/panel/payments");
        let url = format!("{checkout}?lang={lang}");
        for destination in [&history, &url] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(destination.as_str())
                        .header("cookie", &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let body = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            assert!(body.contains(&expected), "{destination}: {expected}");
            assert!(!body.contains("name=\"refund_request\""));
            if destination == &history {
                assert!(!body.contains(&checkout));
                assert!(!body.contains("/receipts/"));
            }
        }
    }
    Ok(())
}

fn proved_pre_credit_loss(order: &CoinOrder, amount: i64, timestamp: i64) -> Value {
    let mut loss = qualified_dispute(order, "approved_dispute_loss", "lost", timestamp);
    loss["data"]["object"]["amount"] = json!(amount);
    loss["data"]["object"]["balance_transactions"] = json!([{
        "id":"txn_approved_loss","currency":"pln","reporting_category":"dispute",
        "amount":-amount,"fee":75,"net":-amount-75
    }]);
    loss
}

fn pre_credit_win(order: &CoinOrder, amount: i64, timestamp: i64) -> Value {
    let mut win = qualified_dispute(order, "approved_dispute_win", "won", timestamp);
    win["data"]["object"]["amount"] = json!(amount);
    win
}

#[tokio::test]
async fn postgres_pre_credit_refusal_preserves_full_refund_webhook() -> TestResult {
    let remote = Arc::new(QualifiedRemote {
        refuse_refund: true,
        refund_post_gate: Some(RefundPostGate::default()),
        ..Default::default()
    });
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let now = webhook::now()?;
    let (order, booking) = book_pre_credit_refund(&h, &provider, now - 10).await?;
    let job = claim_refund_job(&h).await?;
    let worker = refund_worker(&h, &provider);
    let gate = remote
        .refund_post_gate
        .as_ref()
        .ok_or("missing refund POST gate")?;
    let mut refund = partial_reversal(&order, "full_refund_during_post", false, now, true);
    refund["data"]["object"]["amount_refunded"] = json!(499);
    let webhook = async {
        gate.entered.notified().await;
        let result = h.deliver(&refund, StatusCode::OK).await;
        gate.release.notify_one();
        assert_eq!(result?["outcome"], "applied");
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (delivery, webhook) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(worker.deliver(&job), webhook)
    })
    .await?;
    delivery?;
    webhook?;

    worker.deliver(&job).await?;
    assert_eq!(h.deliver(&refund, StatusCode::OK).await?["replay"], true);
    assert_pre_credit_settled(
        &h,
        &order,
        &booking,
        OrderState::Refunded,
        "refused",
        "coin_purchase.refund_refused",
    )
    .await?;
    let closed = h.coins.order(h.payer, order.request_id).await?;
    assert!(!closed.review_required);
    assert_eq!(closed.checkout_url, None);
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds
            .len(),
        1
    );
    h.close().await
}

#[tokio::test]
async fn postgres_paused_pre_credit_refunds_recover_pending_and_expired_jobs() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    for expired in [false, true] {
        let remote = Arc::new(QualifiedRemote::default());
        let (h, provider) = Harness::qualified(remote.clone()).await?;
        let now = webhook::now()?;
        let (order, booking) = book_pre_credit_refund(&h, &provider, now - 10).await?;
        let live_job = if expired {
            Some(claim_refund_job(&h).await?)
        } else {
            None
        };
        let mut refund = partial_reversal(&order, "full_refund_while_paused", false, now, true);
        refund["data"]["object"]["amount_refunded"] = json!(499);
        h.deliver(&refund, StatusCode::OK).await?;
        remote.external_refunded.store(true, Ordering::SeqCst);

        let recovery = refund_worker(&h, &provider).recovery(false);
        if let Some(job) = live_job {
            recovery.clean().await?;
            assert_eq!(pre_credit_outcome(&h, &booking).await?, None);
            sqlx::query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE id=$1")
                .bind(job.id)
                .execute(&h.pool)
                .await?;
        }
        recovery.clean().await?;
        recovery.clean().await?;
        assert_pre_credit_settled(
            &h,
            &order,
            &booking,
            OrderState::Refunded,
            "superseded",
            "coin_purchase.refund_superseded",
        )
        .await?;
        let state: (String, i32) = sqlx::query_as(
            "SELECT state,attempts FROM outbox WHERE kind=$1 AND idempotency_key=$2",
        )
        .bind(crate::refund_policy::JOB_KIND)
        .bind(order.order_id.to_string())
        .fetch_one(&h.pool)
        .await?;
        assert_eq!(state, ("done".into(), i32::from(expired)));
        assert!(
            remote
                .state
                .lock()
                .map_err(|_| "remote fixture lock")?
                .refunds
                .is_empty()
        );
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_pre_credit_superseded_settles_during_chargeback() -> TestResult {
    let remote = Arc::new(QualifiedRemote {
        external_refund_amount: Some(125),
        ..Default::default()
    });
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let now = webhook::now()?;
    let (order, refund) = book_pre_credit_refund(&h, &provider, now - 10).await?;
    h.deliver(
        &partial_reversal(&order, "approved_partial", false, now - 6, true),
        StatusCode::OK,
    )
    .await?;
    h.deliver(
        &proved_pre_credit_loss(&order, 374, now - 5),
        StatusCode::ACCEPTED,
    )
    .await?;
    h.run_recovery(&provider).await?;
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    assert_eq!(pre_credit_outcome(&h, &refund).await?, None);
    remote.external_refunded.store(true, Ordering::SeqCst);
    remote
        .state
        .lock()
        .map_err(|_| "remote lock")?
        .successful_refund = Some(json!({
        "id":"re_remaining_after_win","status":"succeeded","amount":374,"currency":"pln",
        "payment_intent":pi(&order),"metadata":{}
    }));

    let job = claim_refund_job(&h).await?;
    refund_worker(&h, &provider).deliver(&job).await?;
    assert!(oteryn_db::outbox::finish(&h.pool, &job, None, false).await?);
    assert_pre_credit_settled(
        &h,
        &order,
        &refund,
        OrderState::Chargeback,
        "superseded",
        "coin_purchase.refund_superseded",
    )
    .await?;
    assert_pre_credit_panel(&h, &order, OrderState::Chargeback).await?;
    assert!(
        remote
            .state
            .lock()
            .map_err(|_| "remote lock")?
            .refunds
            .is_empty()
    );
    h.close().await
}

#[tokio::test]
async fn postgres_pre_credit_won_dispute_distinguishes_tagged_from_legacy_readback() -> TestResult {
    use oteryn_db::outbox::{self, Cleanup};
    for tagged in [true, false] {
        let remote = Arc::new(QualifiedRemote::default());
        let (h, provider) = Harness::qualified(remote.clone()).await?;
        let now = webhook::now()?;
        let (order, refund) = book_pre_credit_refund(&h, &provider, now - 10).await?;
        if !tagged {
            // An older POST lacked a tag. Its expired key cannot prove who paid.
            sqlx::query(
                "INSERT INTO audit_log (action,target,request_id,before,after,created_at)
                 VALUES ('coin_purchase.refund_attempted',$1,$2,'null','{}',now()-interval '25 hours')",
            )
            .bind(refund.order.to_string())
            .bind(refund.request_id)
            .execute(&h.pool)
            .await?;
        }
        h.deliver(
            &qualified_dispute(&order, "approved_open", "needs_response", now - 5),
            StatusCode::OK,
        )
        .await?;
        let job = claim_refund_job(&h).await?;
        assert!(matches!(
            refund_worker(&h, &provider).deliver(&job).await,
            Err(Error::Unavailable)
        ));
        assert!(outbox::finish(&h.pool, &job, Some("open dispute"), true).await?);
        h.deliver(&pre_credit_win(&order, 499, now - 1), StatusCode::OK)
            .await?;
        h.run_recovery(&provider).await?;
        remote.external_refunded.store(true, Ordering::SeqCst);
        sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
            .bind(job.id)
            .execute(&h.pool)
            .await?;
        let result = refund_worker(&h, &provider).recovery(true).clean().await;
        if tagged {
            result?;
            assert_pre_credit_settled(
                &h,
                &order,
                &refund,
                OrderState::Refunded,
                "superseded",
                "coin_purchase.refund_superseded",
            )
            .await?;
        } else {
            assert_eq!(result, Err(Error::Unavailable.to_string()));
            assert_eq!(pre_credit_outcome(&h, &refund).await?, None);
        }
        assert!(
            remote
                .state
                .lock()
                .map_err(|_| "remote lock")?
                .refunds
                .is_empty()
        );
        h.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_stripe_first_payout_proof_survives_settlement_rollback() -> TestResult {
    use crate::refund_policy::Dispatch;
    use oteryn_db::outbox::{self, Cleanup};

    let remote = Arc::new(QualifiedRemote {
        list_posted_refund: true,
        external_refunded: AtomicBool::new(true),
        external_refund_amount: Some(50),
        ..Default::default()
    });
    let (h, provider) = Harness::qualified(remote.clone()).await?;
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(&h, &order, true).await?;
    h.deliver(
        &charge_capture(
            &order,
            "qualified_refund",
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
    let [job]: [_; 1] = outbox::claim(&h.pool, 5, 60)
        .await?
        .try_into()
        .map_err(|_| "expected one refund job")?;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_payout_settlement() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'test settlement failure'; END $$;
         CREATE TRIGGER refuse_payout_settlement BEFORE INSERT ON audit_log FOR EACH ROW
             WHEN (NEW.action='coin_purchase.refund_dispatched')
             EXECUTE FUNCTION refuse_payout_settlement()",
    )
    .execute(&h.pool)
    .await?;
    let worker = || {
        Dispatch::for_checkout(
            h.pool.clone(),
            provider.environment.clone(),
            Some(provider.clone()),
        )
    };
    assert!(matches!(
        worker().deliver(&job).await,
        Err(Error::Database(_))
    ));
    assert!(outbox::finish(&h.pool, &job, Some("settlement rolled back"), true).await?);
    h.assert_state(&order, OrderState::Paid, 60).await?;
    let reserved: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM wallet_incoming_capacity WHERE id=$1)")
            .bind(booking.request_id)
            .fetch_one(&h.pool)
            .await?;
    assert!(reserved);

    sqlx::query("DROP TRIGGER refuse_payout_settlement ON audit_log")
        .execute(&h.pool)
        .await?;
    sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
        .bind(job.id)
        .execute(&h.pool)
        .await?;
    remote
        .state
        .lock()
        .map_err(|_| "remote fixture lock")?
        .refund_list_fields
        .insert("metadata".into(), json!({}));
    assert_eq!(worker().clean().await, Ok(()), "reuse the first POST proof");
    let settled: bool = sqlx::query_scalar(
        "SELECT state='done' AND NOT EXISTS (SELECT FROM wallet_incoming_capacity WHERE id=$2)
                AND EXISTS (SELECT FROM coin_capture_reversals WHERE order_id=$3 AND minor_units=249 AND coins=10)
         FROM outbox WHERE id=$1",
    ).bind(job.id).bind(booking.request_id).bind(order.order_id).fetch_one(&h.pool).await?;
    assert!(settled);
    h.assert_state(&order, OrderState::Paid, 50).await?;
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds
            .len(),
        1
    );
    h.close().await
}

#[tokio::test]
async fn postgres_switching_to_stripe_leaves_sandbox_orders_replayable() -> TestResult {
    let (h, provider) = Harness::qualified(Arc::new(QualifiedRemote {
        sandbox: true,
        ..QualifiedRemote::default()
    }))
    .await?;
    let sandbox = CoinPurchases::new(
        h.pool.clone(),
        CoinSettings {
            environment: "testing".into(),
            ..settings(&provider)?
        },
        crate::TestProvider::new(&[9; 32])?,
        Arc::new(TestCoinHost(h.pool.clone())),
    );
    let mut first = None;
    for _ in 0..crate::coin_store::MAX_OUTSTANDING_QUOTES {
        let catalogue = sandbox.catalogue(h.payer, None).await?;
        let package = catalogue.packages.first().ok_or("package fixture")?;
        let request = CoinOrderRequest {
            request_id: Uuid::now_v7(),
            package_id: package.id,
            quote_id: package.quote_id,
            character_id: None,
        };
        let order = sandbox.create_order(h.payer, &request).await?;
        first.get_or_insert((request, order));
    }
    let (request, order) = first.ok_or("sandbox order missing")?;
    sqlx::query("UPDATE coin_purchase_orders SET created_at=now()-interval '25 hours' WHERE environment='testing'")
        .execute(&h.pool).await?;
    let stripe_expiry = crate::order_expiry::OrderExpiry::with_stripe(
        h.pool.clone(),
        provider.environment.clone(),
        provider.clone(),
    );
    assert_eq!(stripe_expiry.run().await?, 0);
    assert!(matches!(
        h.coins.checkout(h.payer, order.order_id).await,
        Err(CoinError::Unavailable)
    ));
    let stripe = h.new_order().await?;
    h.start(&stripe).await?;
    assert_eq!(
        h.coins.create_order(h.payer, &request).await?,
        CoinOrder {
            checkout_url: None,
            ..order.clone()
        }
    );
    assert!(matches!(
        sandbox.catalogue(h.payer, None).await,
        Err(CoinError::Unavailable)
    ));
    let restored = crate::order_expiry::OrderExpiry::configured(h.pool.clone(), |key| match key {
        "PORTAL_COIN_PURCHASES_ENABLED" => Some("true".into()),
        "OTERYN_ENV" => Some("testing".into()),
        "OTERYN_PUBLIC_ORIGIN" => Some(ORIGIN.into()),
        _ => None,
    })
    .ok_or("sandbox expiry missing")?;
    assert_eq!(restored.run().await?, 32);
    let replay = sandbox.create_order(h.payer, &request).await?;
    assert_eq!(replay.state, OrderState::Failed);
    assert_eq!(replay.order_id, order.order_id);
    h.close().await
}

struct ReadbackRemote {
    merchant: &'static str,
    pages: Mutex<std::collections::VecDeque<(&'static str, Value)>>,
}

impl Transport for ReadbackRemote {
    fn send(&self, request: Request<String>) -> Reply<'_> {
        Box::pin(async move {
            assert_eq!(request.method(), "GET");
            let response = match request.uri().path() {
                "/v1/account" => json!({"id": self.merchant}),
                "/v1/checkout/sessions" => {
                    let query: BTreeMap<_, _> = form_urlencoded::parse(
                        request.uri().query().ok_or(Error::InvalidInput)?.as_bytes(),
                    )
                    .collect();
                    assert_eq!(query["limit"], "50");
                    assert!(query["created[gte]"].parse::<i64>().is_ok());
                    let (cursor, page) = self
                        .pages
                        .lock()
                        .map_err(|_| Error::Unavailable)?
                        .pop_front()
                        .ok_or(Error::InvalidInput)?;
                    assert_eq!(
                        query
                            .get("starting_after")
                            .map_or("", |value| value.as_ref()),
                        cursor
                    );
                    page
                }
                _ => return Err(Error::InvalidInput),
            };
            serde_json::to_vec(&response).map_err(|_| Error::Unavailable)
        })
    }
}

#[tokio::test]
async fn postgres_stripe_expired_key_releases_capacity_only_after_complete_readback() -> TestResult
{
    let (h, mut worker) = Harness::qualified(Arc::new(QualifiedRemote {
        fail_first: Some(Timeout::BeforeCommit),
        ..QualifiedRemote::default()
    }))
    .await?;
    let unresolved = h.new_order().await?;
    assert!(matches!(
        h.coins.checkout(h.payer, unresolved.order_id).await,
        Err(CoinError::Unavailable)
    ));
    for _ in 1..crate::coin_store::MAX_OUTSTANDING_QUOTES {
        h.new_order().await?;
    }
    sqlx::query("UPDATE coin_purchase_quotes SET created_at=now()-interval '26 hours'")
        .execute(&h.pool)
        .await?;
    sqlx::query("UPDATE stripe_checkout_requests SET created_at=now()-interval '25 hours' WHERE order_id=$1")
        .bind(unresolved.order_id).execute(&h.pool).await?;

    let due = || {
        sqlx::query("UPDATE stripe_checkout_requests SET retry_at=now() WHERE order_id=$1")
            .bind(unresolved.order_id)
            .execute(&h.pool)
    };
    let order = || h.coins.order(h.payer, unresolved.request_id);
    worker.transport = Arc::new(ReadbackRemote {
        merchant: "acct_wrong",
        pages: Mutex::default(),
    });
    h.run_recovery(&worker).await?;
    assert_eq!(order().await?.state, OrderState::Processing);
    assert!(matches!(
        h.coins.reconcile(h.payer, unresolved.request_id).await,
        Err(CoinError::Conflict)
    ));
    assert!(matches!(
        h.coins.catalogue(h.payer, None).await,
        Err(CoinError::Unavailable)
    ));
    let replay_binding = || {
        sqlx::query_as::<_, (Uuid, String, String)>(
        "SELECT request_key,request_body,status FROM stripe_checkout_requests WHERE order_id=$1"
    ).bind(unresolved.order_id).fetch_one(&h.pool)
    };
    let binding = replay_binding().await?;

    let page = |data: Value, has_more| {
        json!({
            "object":"list","url":"/v1/checkout/sessions","data":data,"has_more":has_more,
        })
    };
    let unrelated = json!({"id":"cs_unrelated","object":"checkout.session","livemode":true,
        "client_reference_id":Uuid::now_v7()});
    due().await?;
    h.run_recovery(&worker).await?;
    assert_eq!(order().await?.state, OrderState::Processing);
    worker.transport = Arc::new(ReadbackRemote {
        merchant: MERCHANT,
        pages: Mutex::new(
            [
                ("", page(json!([]), true)),
                ("", page(json!([unrelated]), true)),
            ]
            .into(),
        ),
    });
    due().await?;
    let (left, right) = tokio::join!(h.run_recovery(&worker), h.run_recovery(&worker));
    left?;
    right?;
    assert_eq!(order().await?.state, OrderState::Processing);
    due().await?;
    h.run_recovery(&worker).await?;
    assert_eq!(order().await?.state, OrderState::Processing);
    // Recreate the worker with an empty in-memory transport. The next page must
    // use the cursor committed by the previous worker.
    worker.transport = Arc::new(ReadbackRemote {
        merchant: MERCHANT,
        pages: Mutex::new([("cs_unrelated", page(json!([]), false))].into()),
    });
    due().await?;
    h.run_recovery(&worker).await?;
    let resolved = order().await?;
    assert_eq!(resolved.state, OrderState::Failed);
    assert_eq!(resolved.code, crate::order_expiry::CANCELLED_CODE);
    assert!(!resolved.review_required);
    assert_eq!(replay_binding().await?, binding);
    due().await?;
    h.run_recovery(&worker).await?;
    assert_eq!(order().await?, resolved);
    assert_eq!(sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM audit_log WHERE action='coin_purchase.cancelled' AND request_id=$1
         AND after->>'reason'='stripe_checkout_absent'"
    ).bind(binding.0).fetch_one(&h.pool).await?, 1);
    assert_eq!(
        h.coins
            .create_order(
                h.payer,
                &CoinOrderRequest {
                    request_id: unresolved.request_id,
                    package_id: unresolved.package_id,
                    quote_id: unresolved.quote_id,
                    character_id: None,
                }
            )
            .await?,
        resolved
    );
    h.new_order().await?;
    h.close().await
}

#[tokio::test]
async fn postgres_stripe_expired_key_preserves_review_when_provider_found_a_session() -> TestResult
{
    let (h, mut worker) = Harness::qualified(Arc::new(QualifiedRemote {
        fail_first: Some(Timeout::AfterCommit),
        ..QualifiedRemote::default()
    }))
    .await?;
    let order = h.new_order().await?;
    assert!(matches!(
        h.coins.checkout(h.payer, order.order_id).await,
        Err(CoinError::Unavailable)
    ));
    sqlx::query("UPDATE stripe_checkout_requests SET created_at=now()-interval '25 hours' WHERE order_id=$1")
        .bind(order.order_id).execute(&h.pool).await?;
    let session_id = format!("cs_{}", order.order_id.simple());
    worker.transport = Arc::new(ReadbackRemote {
        merchant: MERCHANT,
        pages: Mutex::new(
            [(
                "",
                json!({
                    "object":"list", "url":"/v1/checkout/sessions", "has_more":false,
                    "data":[{
                        "id":session_id, "object":"checkout.session", "livemode":true,
                        "client_reference_id":order.order_id,
                    }],
                }),
            )]
            .into(),
        ),
    });
    h.run_recovery(&worker).await?;
    let due = || {
        sqlx::query("UPDATE stripe_checkout_requests SET retry_at=now() WHERE order_id=$1")
            .bind(order.order_id)
            .execute(&h.pool)
    };
    for _ in 0..2 {
        due().await?;
        h.run_recovery(&worker).await?;
    }
    let public = h.coins.order(h.payer, order.request_id).await?;
    assert_eq!(public.state, OrderState::Processing);
    assert!(public.review_required);
    assert!(public.checkout_url.is_none());
    let evidence: Vec<String> = sqlx::query_scalar(
        "SELECT after->>'session_id' FROM audit_log
         WHERE request_id=$1 AND action='stripe.checkout_review_readback' AND after->>'outcome'='session_found'",
    ).bind(order.order_id).fetch_all(&h.pool).await?;
    assert_eq!(evidence, [session_id]);
    h.close().await
}

#[tokio::test]
async fn postgres_stripe_expired_key_recovers_an_expired_unpaid_session() -> TestResult {
    let (h, mut worker) = Harness::qualified(Arc::new(QualifiedRemote {
        fail_first: Some(Timeout::AfterCommit),
        ..QualifiedRemote::default()
    }))
    .await?;
    let order = h.new_order().await?;
    assert!(matches!(
        h.coins.checkout(h.payer, order.order_id).await,
        Err(CoinError::Unavailable)
    ));
    sqlx::query("UPDATE stripe_checkout_requests SET created_at=now()-interval '25 hours' WHERE order_id=$1")
        .bind(order.order_id).execute(&h.pool).await?;
    let session_id = format!("cs_{}", order.order_id.simple());
    worker.transport = Arc::new(ReadbackRemote {
        merchant: MERCHANT,
        pages: Mutex::new([("", json!({
            "object":"list", "url":"/v1/checkout/sessions", "has_more":false,
            "data":[{
                "id":session_id, "object":"checkout.session", "livemode":true,
                "client_reference_id":order.order_id, "metadata":{"purchase_id":order.order_id},
                "amount_total":499, "currency":"pln", "status":"expired", "payment_status":"unpaid",
            }],
        }))].into()),
    });
    h.run_recovery(&worker).await?;
    sqlx::query("UPDATE stripe_checkout_requests SET retry_at=now() WHERE order_id=$1")
        .bind(order.order_id)
        .execute(&h.pool)
        .await?;
    h.run_recovery(&worker).await?;
    let resolved = h.coins.order(h.payer, order.request_id).await?;
    assert_eq!(resolved.state, OrderState::Failed);
    assert_eq!(resolved.code, crate::order_expiry::CANCELLED_CODE);
    assert_eq!(resolved.checkout_url, None);
    assert_eq!(sqlx::query_scalar::<_, String>(
        "SELECT after->>'session_id' FROM audit_log WHERE request_id=$1 AND action='coin_purchase.cancelled'
             AND after->>'reason'='stripe_checkout_expired'"
    ).bind(order.order_id).fetch_one(&h.pool).await?, session_id);
    h.close().await
}

async fn held_qualified_capture(h: &Harness, order: &CoinOrder, now: i64) -> TestResult {
    h.start(order).await?;
    bind_qualified_order(h, order, true).await?;
    sqlx::query("UPDATE accounts SET email_verified_at=NULL WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    h.deliver(
        &charge_capture(
            order,
            "held_reinstatement_capture",
            now,
            authenticated_card(),
        ),
        StatusCode::OK,
    )
    .await?;
    assert_eq!(
        h.coins.order(h.payer, order.request_id).await?.state,
        OrderState::Processing
    );
    sqlx::query("UPDATE accounts SET email_verified_at=now() WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_older_mixed_win_retries_without_the_review_bit() -> TestResult {
    let (mut h, mut provider) = Harness::qualified(Arc::new(QualifiedRemote::default())).await?;
    h.enable_dispute_reinstatement(&mut provider)?;
    let order = h.new_order().await?;
    let now = webhook::now()?;
    held_qualified_capture(&h, &order, now - 8).await?;
    h.deliver(
        &partial_reversal(&order, "older_mixed_refund", false, now - 7, true),
        StatusCode::OK,
    )
    .await?;
    let mut loss = partial_reversal(&order, "older_mixed_loss", true, now - 6, true);
    loss["data"]["object"]["amount"] = json!(374);
    loss["data"]["object"]["balance_transactions"] = json!([{
        "id":"txn_older_mixed_loss","currency":"pln","reporting_category":"dispute",
        "amount":-374,"fee":75,"net":-449
    }]);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    let mut win = qualified_dispute(&order, "older_mixed_win", "won", now - 5);
    win["data"]["object"]["amount"] = json!(374);
    h.deliver(&win, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_older_mixed_win").await?, "applied");
    // A rollback worker could commit the paid-intent transition with this bit unset.
    sqlx::query("UPDATE coin_purchase_orders SET review_required=false WHERE id=$1")
        .bind(order.order_id)
        .execute(&h.pool)
        .await?;
    assert_eq!(h.deliver(&win, StatusCode::OK).await?["replay"], true);
    let mut native = settings(&provider)?;
    let host = Arc::new(NativeRetryHost(settlement::Host(h.pool.clone()), h.payer));
    native.enabled = false;
    let disabled = Arc::new(CoinPurchases::with_stripe(
        h.pool.clone(),
        native.clone(),
        provider.clone(),
        host.clone(),
    ));
    let off = crate::coin_http::router(h.pool.clone(), Some(disabled));
    native.enabled = true;
    let restarted = Arc::new(
        CoinPurchases::with_stripe(h.pool.clone(), native, provider.clone(), host)
            .with_test_maturity(),
    );
    assert!(
        !restarted
            .order(h.payer, order.request_id)
            .await?
            .review_required
    );
    let route = crate::coin_http::router(h.pool.clone(), Some(restarted));
    let path = format!(
        "/api/v1/native-account/coin-purchases/requests/{}/reconcile",
        order.request_id
    );
    let request = |token| {
        Request::post(&path)
            .header("authorization", token)
            .body(Body::empty())
    };
    for (app, token, status) in [
        (off, "Bearer payer", StatusCode::SERVICE_UNAVAILABLE),
        (route.clone(), "Bearer unknown", StatusCode::UNAUTHORIZED),
        (route.clone(), "Bearer other", StatusCode::NOT_FOUND),
    ] {
        assert_eq!(app.oneshot(request(token)?).await?.status(), status);
    }
    let mut receipt = None;
    for _ in 0..2 {
        let response = route.clone().oneshot(request("Bearer payer")?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let paid: Value = serde_json::from_slice(&to_bytes(response.into_body(), 8192).await?)?;
        let returned = paid["receipt_id"]
            .as_str()
            .ok_or("missing receipt")?
            .to_owned();
        assert_eq!(*receipt.get_or_insert_with(|| returned.clone()), returned);
    }
    h.assert_state(&order, OrderState::Paid, 75).await?;
    let credits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wallet_operations WHERE account_id=$1 AND amount>0",
    )
    .bind(h.payer)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(credits, 1);
    h.close().await
}

struct NativeRetryHost(settlement::Host, Uuid);

impl crate::coin_store::CoinHost for NativeRetryHost {
    fn payer<'a>(
        &'a self,
        token: &'a str,
    ) -> crate::coin_store::HostFuture<'a, Result<Uuid, CoinError>> {
        Box::pin(async move {
            match token {
                "payer" => Ok(self.1),
                "other" => Ok(Uuid::now_v7()),
                _ => Err(CoinError::Unauthorized),
            }
        })
    }

    fn ownership(
        &self,
        payer: Uuid,
        character: Uuid,
    ) -> crate::coin_store::HostFuture<'_, crate::coin_store::Ownership> {
        self.0.ownership(payer, character)
    }

    fn restriction_in<'a>(
        &'a self,
        db: &'a mut sqlx::PgConnection,
        payer: Uuid,
    ) -> crate::coin_store::HostFuture<'a, Result<Option<String>, CoinError>> {
        self.0.restriction_in(db, payer)
    }

    fn credit_in<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'static, sqlx::Postgres>,
        key: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> crate::coin_store::HostFuture<'a, Result<(), CoinError>> {
        self.0.credit_in(tx, key, payer, coins)
    }

    fn reverse_in<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'static, sqlx::Postgres>,
        key: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> crate::coin_store::HostFuture<'a, Result<crate::coin_store::Debit, CoinError>> {
        self.0.reverse_in(tx, key, payer, coins)
    }

    fn wallet(
        &self,
        payer: Uuid,
    ) -> crate::coin_store::HostFuture<'_, Result<crate::coin_store::WalletSnapshot, CoinError>>
    {
        self.0.wallet(payer)
    }
}

async fn record_native_loss_event(
    h: &Harness,
    order: &CoinOrder,
    event_id: &str,
) -> TestResult<String> {
    Ok(sqlx::query_scalar(
        "WITH intent AS (
             UPDATE payment_intents SET state='chargeback'
             WHERE id=(SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1)
             RETURNING id
         ), event AS (
             UPDATE stripe_verified_events SET outcome='applied'
             WHERE event_id=$2
             RETURNING 'stripe:' || encode(sha256(convert_to(
                 format('[%s,%s,%s]',to_json(environment),to_json(merchant),to_json(event_id)),
                 'UTF8')),'hex') AS scoped_id
         )
         INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state)
         SELECT uuidv7(),'stripe',event.scoped_id,intent.id,'chargeback' FROM event,intent
         RETURNING provider_event_id",
    )
    .bind(order.order_id)
    .bind(event_id)
    .fetch_one(&h.pool)
    .await?)
}

/// Records a verified loss the way releases before the held-loss journal did:
/// a native chargeback intent with a fenced, undebited chargeback reversal.
async fn record_native_held_loss(h: &Harness, order: &CoinOrder, event_id: &str) -> TestResult {
    let event_id = record_native_loss_event(h, order, event_id).await?;
    sqlx::query(
        "INSERT INTO coin_purchase_reversals(id,order_id,payer_account_id,kind,provider,
             provider_event_id,coins,debited,outcome)
         SELECT uuidv7(),o.id,o.payer_account_id,'chargeback','stripe',$2,o.coins,0,'fenced'
         FROM coin_purchase_orders o WHERE o.id=$1",
    )
    .bind(order.order_id)
    .bind(event_id)
    .execute(&h.pool)
    .await?;
    sqlx::query(
        "UPDATE coin_purchase_orders SET code='COIN_ORDER_REVERSAL_REVIEW_REQUIRED' WHERE id=$1",
    )
    .bind(order.order_id)
    .execute(&h.pool)
    .await?;
    Ok(())
}

async fn held_stripe_order(
    h: &Harness,
    capture_id: &str,
    captured_at: i64,
) -> TestResult<CoinOrder> {
    let order = h.new_order().await?;
    h.start(&order).await?;
    bind_qualified_order(h, &order, true).await?;
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    h.deliver(
        &charge_capture(&order, capture_id, captured_at, authenticated_card()),
        StatusCode::OK,
    )
    .await?;
    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(h.payer)
        .execute(&h.pool)
        .await?;
    h.assert_state(&order, OrderState::Processing, 0).await?;
    Ok(order)
}

#[tokio::test]
async fn postgres_full_stripe_loss_closes_held_capture_until_won() -> TestResult {
    let (mut h, mut provider) = Harness::qualified(Arc::default()).await?;
    h.enable_dispute_reinstatement(&mut provider)?;
    let now = webhook::now()?;
    let order = held_stripe_order(&h, "full_held_loss_capture", now - 5).await?;
    let loss = qualified_dispute(&order, "full_held_loss", "lost", now - 3);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    let closed = h.coins.order(h.payer, order.request_id).await?;
    assert_eq!(closed.code, "COIN_ORDER_CHARGEBACK_BEFORE_CREDIT");
    assert!(!closed.review_required && closed.receipt_id.is_none());
    assert_eq!(h.deliver(&loss, StatusCode::OK).await?["replay"], true);

    let win = qualified_dispute(&order, "full_held_win", "won", now - 1);
    h.deliver(&win, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_full_held_win").await?, "applied");
    h.assert_state(&order, OrderState::Processing, 0).await?;
    h.close().await
}

async fn reinstated_legacy_held_stripe_loss(
    captured_at: i64,
) -> TestResult<(Harness, StripeProvider, CoinOrder)> {
    let (mut h, mut provider) = Harness::qualified_at(
        Arc::new(QualifiedRemote::default()),
        Schema::Without(&[20261220214832]),
    )
    .await?;
    let order = held_stripe_order(&h, "legacy_held_capture", captured_at).await?;
    let now = webhook::now()?;

    let loss = qualified_dispute(&order, "legacy_held_loss", "lost", now - 3);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    // Recreate the native pre-credit path after the verified loss revision.
    record_native_held_loss(&h, &order, "evt_legacy_held_loss").await?;
    let win = qualified_dispute(&order, "legacy_held_win", "won", now - 1);
    assert_eq!(h.deliver(&win, StatusCode::OK).await?["outcome"], "ignored");
    h.enable_dispute_reinstatement(&mut provider)?;

    oteryn_db::migrate(&h.pool).await?;
    oteryn_db::migrate(&h.pool).await?;
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    let journaled: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT minor_units,coins,allocated,debited FROM coin_capture_reversals
         WHERE order_id=$1 AND phase='lost'",
    )
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(journaled, (499, 0, 0, 0));

    h.run_recovery(&provider).await?;
    assert_eq!(h.journal_status("evt_legacy_held_win").await?, "applied");
    assert_eq!(h.deliver(&win, StatusCode::OK).await?["replay"], true);
    h.assert_state(&order, OrderState::Processing, 0).await?;
    Ok((h, provider, order))
}

#[tokio::test]
async fn postgres_legacy_held_stripe_loss_is_journaled_and_ignored_win_recovers() -> TestResult {
    let (h, provider, order) =
        reinstated_legacy_held_stripe_loss(webhook::now()? - 31 * 86400).await?;
    let fenced: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM coin_purchase_reversals WHERE order_id=$1)")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    assert!(!fenced);
    h.coins.reconcile(h.payer, order.request_id).await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;
    assert_eq!(h.coins.balance(h.payer).await?.transferable_coins, 100);

    let mut later_loss = proved_loss(&order, "legacy_held_later_loss", webhook::now()?, 499);
    later_loss["data"]["object"]["id"] = json!("dp_legacy_held_later");
    h.deliver(&later_loss, StatusCode::ACCEPTED).await?;
    h.run_recovery(&provider).await?;
    assert_eq!(
        h.journal_status("evt_legacy_held_later_loss").await?,
        "applied"
    );
    h.assert_state(&order, OrderState::Chargeback, 0).await?;
    let debited: i64 = sqlx::query_scalar(
        "SELECT debited FROM coin_capture_reversals
         WHERE order_id=$1 AND phase='lost' AND dispute_id='dp_legacy_held_later'",
    )
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(debited, 100);
    h.close().await
}

#[tokio::test]
async fn postgres_staff_can_preview_refund_after_legacy_held_loss_win() -> TestResult {
    let (h, provider, order) = reinstated_legacy_held_stripe_loss(webhook::now()? - 5).await?;
    let intent =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    let mut tx = h.pool.begin().await?;
    let preview = refund_worker(&h, &provider)
        .preview_in(&mut tx, intent, None)
        .await?;
    assert_eq!((preview.coins, preview.amount.minor_units), (0, 499));
    tx.rollback().await?;
    h.close().await
}

#[tokio::test]
async fn postgres_payer_full_refund_settles_after_legacy_held_loss_win() -> TestResult {
    let (h, provider, order) = reinstated_legacy_held_stripe_loss(webhook::now()? - 5).await?;
    h.coins.reconcile(h.payer, order.request_id).await?;
    h.assert_state(&order, OrderState::Paid, 100).await?;
    let (app, cookie) = checkout_browser(&h.pool, h.coins.clone(), h.payer).await?;
    let path = checkout_path(order.order_id);
    let page = app
        .clone()
        .oneshot(
            Request::get(&path)
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(page.into_body(), 65536).await?.to_vec())?;
    let hidden = |field| {
        html.split_once(&format!("name=\"{field}\" value=\""))
            .and_then(|(_, value)| value.split_once('"'))
            .map(|(value, _)| value)
            .ok_or("hidden checkout field")
    };
    let csrf = hidden("_csrf")?;
    let request = hidden("refund_request")?;
    let response = app
        .oneshot(
            Request::post(&path)
                .header("host", "oteryn.example")
                .header("origin", ORIGIN)
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&action=refund&coins=100&refund_request={request}"
                )))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let job = claim_refund_job(&h).await?;
    refund_worker(&h, &provider).deliver(&job).await?;
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    let reversal: (String, i64) =
        sqlx::query_as("SELECT kind,debited FROM coin_purchase_reversals WHERE order_id=$1")
            .bind(order.order_id)
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(reversal, ("refund".into(), 100));
    h.close().await
}

#[tokio::test]
async fn postgres_held_loss_migration_preserves_paid_pre_credit_staff_refund() -> TestResult {
    let (mut h, mut provider) = Harness::qualified_at(
        Arc::new(QualifiedRemote::default()),
        Schema::Without(&[20261220214832]),
    )
    .await?;
    let now = webhook::now()?;
    let (order, booking) = book_pre_credit_refund(&h, &provider, now - 10).await?;
    let job = claim_refund_job(&h).await?;
    refund_worker(&h, &provider).deliver(&job).await?;
    assert_pre_credit_settled(
        &h,
        &order,
        &booking,
        OrderState::Refunded,
        "paid",
        "coin_purchase.refund_dispatched",
    )
    .await?;

    let loss = qualified_dispute(&order, "staff_refunded_loss", "lost", now - 3);
    h.deliver(&loss, StatusCode::ACCEPTED).await?;
    // The historical loss advanced the intent while the order kept its paid refund fence.
    record_native_loss_event(&h, &order, "evt_staff_refunded_loss").await?;
    let win = qualified_dispute(&order, "staff_refunded_win", "won", now - 1);
    assert_eq!(h.deliver(&win, StatusCode::OK).await?["outcome"], "ignored");
    h.enable_dispute_reinstatement(&mut provider)?;

    oteryn_db::migrate(&h.pool).await?;
    assert_eq!(h.journal_status("evt_staff_refunded_win").await?, "ignored");
    h.run_recovery(&provider).await?;
    h.assert_state(&order, OrderState::Refunded, 0).await?;
    let current = h.coins.order(h.payer, order.request_id).await?;
    assert_eq!(current.code, "COIN_ORDER_REFUNDED_BEFORE_CREDIT");
    assert!(!current.review_required && current.receipt_id.is_none());
    let (kind, intent_state, journaled): (String, String, bool) = sqlx::query_as(
        "SELECT r.kind,i.state,EXISTS (SELECT FROM coin_capture_reversals c WHERE c.order_id=o.id)
         FROM coin_purchase_orders o JOIN payment_intents i ON i.id=o.payment_intent_id
         JOIN coin_purchase_reversals r ON r.order_id=o.id WHERE o.id=$1",
    )
    .bind(order.order_id)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(
        (kind.as_str(), intent_state.as_str(), journaled),
        ("refund", "chargeback", false)
    );
    assert_eq!(
        pre_credit_outcome(&h, &booking).await?.as_deref(),
        Some("paid")
    );
    h.close().await
}

#[tokio::test]
async fn postgres_refused_staff_refund_preserves_independent_full_refund() -> TestResult {
    struct DelayedRefusal {
        remote: Arc<QualifiedRemote>,
        requested: tokio::sync::Notify,
        respond: tokio::sync::Notify,
    }

    impl Transport for DelayedRefusal {
        fn send(&self, request: Request<String>) -> Reply<'_> {
            Box::pin(async move {
                if request.method() == "POST" && request.uri().path() == "/v1/refunds" {
                    self.requested.notify_one();
                    self.respond.notified().await;
                }
                self.remote.send(request).await
            })
        }
    }

    let remote = Arc::new(QualifiedRemote {
        refuse_refund: true,
        ..Default::default()
    });
    let (h, mut provider) = Harness::qualified(remote.clone()).await?;
    let delayed = Arc::new(DelayedRefusal {
        remote: remote.clone(),
        requested: tokio::sync::Notify::new(),
        respond: tokio::sync::Notify::new(),
    });
    provider.transport = delayed.clone();
    let timestamp = webhook::now()?;
    let (order, booking) = book_pre_credit_refund(&h, &provider, timestamp).await?;
    let dispatch = refund_worker(&h, &provider);
    let job = claim_refund_job(&h).await?;
    let mut refund = partial_reversal(&order, "refund_before_refusal", false, timestamp, true);
    refund["data"]["object"]["amount_refunded"] = json!(499);

    let webhook = async {
        delayed.requested.notified().await;
        let applied = h.deliver(&refund, StatusCode::OK).await;
        delayed.respond.notify_one();
        assert_eq!(applied?["outcome"], "applied");
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (delivery, webhook) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(dispatch.deliver(&job), webhook)
    })
    .await?;
    delivery?;
    webhook?;
    dispatch.deliver(&job).await?;
    assert_pre_credit_settled(
        &h,
        &order,
        &booking,
        OrderState::Refunded,
        "refused",
        "coin_purchase.refund_refused",
    )
    .await?;
    assert_eq!(h.deliver(&refund, StatusCode::OK).await?["replay"], true);
    assert_eq!(
        remote
            .state
            .lock()
            .map_err(|_| "remote fixture lock")?
            .refunds
            .len(),
        1
    );
    h.close().await
}
