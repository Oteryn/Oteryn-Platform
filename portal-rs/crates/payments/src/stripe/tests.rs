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
                "livemode": true,
            }))
            .map_err(|_| Error::Unavailable)
        })
    }
}

fn provider(pool: PgPool, transport: Arc<dyn Transport>) -> StripeProvider {
    StripeProvider {
        pool,
        environment: "stripe:production".into(),
        origin: ORIGIN.into(),
        live: true,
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
    let provider = provider(pool, mock.clone());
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
    let (settings, stripe) =
        StripeProvider::configured(pool.clone(), |name| vars.get(name).cloned())
            .ok_or("valid Stripe settings")?;
    assert!(settings.enabled && stripe.live);
    assert_eq!(settings.environment, "stripe:production");
    assert!(!format!("{stripe:?}").contains(SECRET));
    assert!(!format!("{stripe:?}").contains(KEY));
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
        oteryn_db::migrate(&pool).await?;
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
            ..Mock::default()
        });
        let provider = provider(pool.clone(), mock.clone());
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
        assert!(!catalogue.sandbox);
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
        assert!(!order.sandbox);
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
    let stripe = provider(h.pool.clone(), mock.clone());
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

    let stripe = provider(h.pool.clone(), h.mock.clone());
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
    let stripe = provider(h.pool.clone(), h.mock.clone());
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
