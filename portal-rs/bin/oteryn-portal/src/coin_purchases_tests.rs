#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Native coin purchases through the real routes, OAuth grants, PostgreSQL
//! state and wallet ledger. Most cases isolate ownership; the production LCFA
//! refusal regression below also exercises the real ownership adapter.
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use oteryn_payments::{
    AccountReader, AccountState, Error as PaymentError, IntentState, PaymentEvent, PaymentFlags,
    Payments, WebhookOutcome,
    coin::{CoinBalance, CoinEvent, CoinOrderRequest, EventState, OrderState, parse_packages},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const REDIRECT: &str = "http://127.0.0.1:41000/callback";
const PACKAGE: &str = "01934f10-7c02-7001-805b-3b1122334402";
const ORIGIN: &str = "https://portal.example";
const KEY: &[u8] = b"coin-purchase-sandbox-test-key-0123456789";
const API: &str = "/api/v1/native-account/coin-purchases";

fn packages() -> String {
    format!(
        r#"[{{"id":"{PACKAGE}","title":"500 coins","coins":500,"price":{{"minor_units":499,"currency":"EUR","exponent":2}},"valid_for_seconds":120}}]"#
    )
}

/// The real host with a fixed set of owned characters.
#[derive(Debug)]
struct TestHost {
    host: Host<lcfa::Projection>,
    owned: Vec<(Uuid, Uuid)>,
    pause: Option<Arc<EligibilityPause>>,
}
#[derive(Debug, Default)]
struct EligibilityPause {
    remaining: std::sync::atomic::AtomicUsize,
    reached: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}
impl CoinHost for TestHost {
    fn payer<'a>(&'a self, bearer: &'a str) -> HostFuture<'a, Result<Uuid, CoinError>> {
        self.host.payer(bearer)
    }
    fn ownership(&self, payer: Uuid, character: Uuid) -> HostFuture<'_, Ownership> {
        let owned = self.owned.contains(&(payer, character));
        Box::pin(async move {
            if owned {
                Ownership::Owned
            } else {
                Ownership::NotOwned
            }
        })
    }
    fn ownership_in<'a>(
        &'a self,
        _: &'a mut PgConnection,
        payer: Uuid,
        character: Uuid,
    ) -> HostFuture<'a, Ownership> {
        self.ownership(payer, character)
    }
    fn restriction_in<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        payer: Uuid,
    ) -> HostFuture<'a, Result<Option<String>, CoinError>> {
        Box::pin(async move {
            let result = self.host.restriction_in(connection, payer).await;
            if let Some(pause) = &self.pause
                && pause.remaining.try_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |remaining| remaining.checked_sub(1),
                ) == Ok(1)
            {
                pause.reached.notify_one();
                pause.resume.notified().await;
            }
            result
        })
    }
    fn reverse_in<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        key: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> HostFuture<'a, Result<Debit, CoinError>> {
        self.host.reverse_in(tx, key, payer, coins)
    }
    fn credit_in<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        key: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> HostFuture<'a, Result<(), CoinError>> {
        self.host.credit_in(tx, key, payer, coins)
    }
    fn wallet(&self, payer: Uuid) -> HostFuture<'_, Result<WalletSnapshot, CoinError>> {
        self.host.wallet(payer)
    }
}

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
    client: Uuid,
    config: oauth::Config,
}
impl Database {
    async fn open() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED coin purchase PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        // Generated from a UUID only, never from input.
        let schema = format!("coin_native_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .after_connect(move |connection, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        let client = Uuid::now_v7();
        sqlx::query("INSERT INTO oauth_native_clients(client_id,enabled,first_party,public_client,native_ticket) VALUES($1,true,true,true,true)")
            .bind(client).execute(&pool).await?;
        let config = oauth::Config {
            enabled: true,
            game_ticket_enabled: true,
            clients: vec![oauth::Client {
                client_id: client.to_string(),
                redirect_uris: vec![REDIRECT.into()],
            }],
        };
        Ok(Some(Self {
            pool,
            admin,
            schema,
            client,
            config,
        }))
    }
    async fn account(&self) -> Result<Uuid, sqlx::Error> {
        sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,'test-hash','active','en',now()) RETURNING id")
            .bind(format!("{}@example.test", Uuid::now_v7())).fetch_one(&self.pool).await
    }
    /// Authorization code + PKCE exchange for one scope, as the native client does.
    async fn tokens(
        &self,
        account: Uuid,
        scope: &str,
    ) -> Result<oauth::Tokens, Box<dyn std::error::Error>> {
        let verifier = "v".repeat(43);
        let request = oauth::Authorization {
            response_type: "code".into(),
            client_id: self.client.to_string(),
            redirect_uri: REDIRECT.into(),
            scope: scope.into(),
            state: "test-state-for-browser".into(),
            code_challenge: URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
            code_challenge_method: "S256".into(),
        };
        let code = oauth::authorize(&self.pool, &self.config, account, &request).await?;
        Ok(oauth::exchange(
            &self.pool,
            &self.config,
            &oauth::TokenRequest {
                grant_type: "authorization_code".into(),
                client_id: self.client.to_string(),
                redirect_uri: REDIRECT.into(),
                code,
                code_verifier: verifier,
                ..Default::default()
            },
        )
        .await?)
    }
    async fn token(&self, account: Uuid) -> Result<String, Box<dyn std::error::Error>> {
        Ok(self
            .tokens(account, oauth::ACCOUNT_SERVICES_SCOPE)
            .await?
            .access_token)
    }
    fn service(&self, owned: Vec<(Uuid, Uuid)>) -> Arc<CoinPurchases> {
        self.service_with_pause(owned, None)
    }
    fn service_with_pause(
        &self,
        owned: Vec<(Uuid, Uuid)>,
        pause: Option<Arc<EligibilityPause>>,
    ) -> Arc<CoinPurchases> {
        let settings = CoinSettings {
            enabled: true,
            packages: parse_packages(&packages()).unwrap(),
            origin: ORIGIN.into(),
            environment: "testing".into(),
        };
        let host = TestHost {
            host: Host {
                pool: self.pool.clone(),
                oauth: self.config.clone(),
                projection: lcfa::Projection::new(
                    self.pool.clone(),
                    lcfa::Settings::default(),
                    Arc::new(lcfa::DenyAccounts),
                ),
            },
            owned,
            pause,
        };
        Arc::new(CoinPurchases::new(
            self.pool.clone(),
            settings,
            provider(),
            Arc::new(host),
        ))
    }
    fn app(&self, service: &Arc<CoinPurchases>) -> Router {
        coin_http::router(self.pool.clone(), Some(service.clone()))
    }
    async fn count(&self, sql: &'static str) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(sql).fetch_one(&self.pool).await
    }
    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
fn provider() -> TestProvider {
    TestProvider::new(KEY).unwrap()
}

fn request(method: &str, path: &str, token: Option<&str>, body: Body) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .unwrap()
}
async fn send(app: Router, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    (
        status,
        to_bytes(response.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
}
async fn get(app: Router, path: &str, token: &str) -> (StatusCode, Vec<u8>) {
    send(app, request("GET", path, Some(token), Body::empty())).await
}
async fn post(app: Router, token: &str, body: String) -> (StatusCode, Vec<u8>) {
    send(
        app,
        request(
            "POST",
            &format!("{API}/orders"),
            Some(token),
            Body::from(body),
        ),
    )
    .await
}
fn json(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}
fn order_body(request: Uuid, quote: &str, character: Option<Uuid>) -> String {
    let character = character.map_or("null".to_owned(), |c| format!("\"{c}\""));
    format!(
        r#"{{"version":1,"request_id":"{request}","package_id":"{PACKAGE}","quote_id":"{quote}","character_id":{character}}}"#
    )
}
async fn quote(app: Router, token: &str) -> String {
    let (status, body) = get(app, &format!("{API}/catalogue"), token).await;
    assert_eq!(status, StatusCode::OK);
    json(&body)["packages"][0]["quote_id"]
        .as_str()
        .unwrap()
        .to_owned()
}
async fn top_ups(db: &Database, payer: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM wallet_operations WHERE account_id=$1 AND kind='top_up'",
    )
    .bind(payer)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn every_route_answers_503_when_off() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    let order = Uuid::now_v7();
    for (method, path) in [
        ("GET", format!("{API}/catalogue")),
        ("GET", format!("{API}/balance")),
        ("POST", format!("{API}/orders")),
        ("GET", format!("{API}/requests/{order}")),
        ("GET", format!("/native-account/coin-checkout/{order}")),
        ("POST", format!("/native-account/coin-checkout/{order}")),
    ] {
        let (status, body) = send(
            coin_http::router(pool.clone(), None),
            request(method, &path, Some("token"), Body::empty()),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{method} {path}");
        assert!(body.is_empty());
    }
    let off = CoinSettings::from_lookup(|_| None);
    assert!(!off.enabled && off.packages.is_empty());
    Ok(())
}

#[tokio::test]
async fn postgres_round_three_stripe_pause_keeps_native_status_and_reconcile_mounted() -> TestResult
{
    let db = Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let account = db.account().await?;
    let payer = db.token(account).await?;
    let other = db.token(db.account().await?).await?;
    let dir = std::env::temp_dir().join(format!("stripe-native-pause-{}", Uuid::now_v7()));
    std::fs::create_dir(&dir)?;
    let key = dir.join("key");
    let webhook = dir.join("webhook");
    std::fs::write(&key, "sk_test_native_pause_fixture")?;
    std::fs::write(&webhook, "whsec_native_pause_fixture")?;
    let lookup = |name: &str| match name {
        "OTERYN_ENV" => Some("preprod".to_owned()),
        "OTERYN_PUBLIC_ORIGIN" => Some(ORIGIN.to_owned()),
        "OTERYN_PAYMENTS_ENABLED" | "OTERYN_STRIPE_ENABLED" => Some("true".to_owned()),
        "OTERYN_STRIPE_MERCHANT_ACCOUNT" => Some("acct_native_pause".to_owned()),
        "OTERYN_STRIPE_SECRET_KEY_FILE" => Some(key.display().to_string()),
        "OTERYN_STRIPE_WEBHOOK_SECRET_FILE" => Some(webhook.display().to_string()),
        _ => None,
    };
    let host = Host {
        pool: db.pool.clone(),
        oauth: db.config.clone(),
        projection: lcfa::Projection::new(
            db.pool.clone(),
            lcfa::Settings::default(),
            Arc::new(lcfa::DenyAccounts),
        ),
    };
    let (app, _) = configured_router_with(db.pool.clone(), lookup, Arc::new(host));
    let id = Uuid::now_v7();
    sqlx::query(
        "WITH quote AS (
             INSERT INTO coin_purchase_quotes
                 (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at,consumed_at)
             VALUES (uuidv7(),$1,uuidv7(),100,499,'PLN',2,'stripe:preprod',now()+interval '1 minute',now())
             RETURNING id,package_id
         ), intent AS (
             INSERT INTO payment_intents (id,account_id,provider,provider_reference,amount,currency,state)
             VALUES ($2,$1,'stripe','cs_native_pause',499,'PLN','pending')
         )
         INSERT INTO coin_purchase_orders
             (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,
              exponent,environment,payment_intent_id,state,checkout_url,code)
         SELECT $2,$1,$2,id,package_id,100,499,'PLN',2,'stripe:preprod',$2,
                'awaiting_payment',$3,'COIN_ORDER_AWAITING_PAYMENT' FROM quote",
    )
    .bind(account)
    .bind(id)
    .bind(format!("{ORIGIN}/native-account/coin-checkout/{id}"))
    .execute(&db.pool)
    .await?;

    let path = format!("{API}/requests/{id}");
    let (status, body) = get(app.clone(), &path, &payer).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["state"], "awaiting_payment");
    assert!(json(&body)["checkout_url"].is_null());
    assert_eq!(
        get(app.clone(), &path, &other).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(app.clone(), &format!("{API}/catalogue"), &payer)
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let reconcile = format!("{path}/reconcile");
    for (token, status) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(other.as_str()), StatusCode::NOT_FOUND),
        (Some(payer.as_str()), StatusCode::CONFLICT),
    ] {
        assert_eq!(
            send(
                app.clone(),
                request("POST", &reconcile, token, Body::empty())
            )
            .await
            .0,
            status
        );
    }
    std::fs::remove_dir_all(dir)?;
    db.close().await
}

#[test]
fn sandbox_sales_navigation_respects_the_flag_in_pl_and_en() -> TestResult {
    const CHILD: &str = "PORTAL_TEST_SANDBOX_NAVIGATION";
    const FLAG: &str = "PORTAL_COIN_PURCHASES_ENABLED";
    if std::env::var_os(CHILD).is_none() {
        for enabled in ["false", "true"] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "coin_purchases::tests::sandbox_sales_navigation_respects_the_flag_in_pl_and_en"])
                .env(CHILD, enabled)
                .env(FLAG, enabled)
                .env("OTERYN_ENV", "preprod")
                .env("OTERYN_PUBLIC_ORIGIN", ORIGIN)
                .env("PORTAL_COIN_PACKAGES", packages())
                .output()?;
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stdout)
            );
        }
        return Ok(());
    }

    let enabled = std::env::var(CHILD)? == "true";
    let mut navigation = oteryn_ui::Registry::default();
    oteryn_payments::navigation::register(&mut navigation);
    for locale in ["pl", "en"] {
        let chrome = navigation.chrome(
            locale,
            "/",
            oteryn_ui::Account::SignedIn {
                csrf: String::new(),
                passkeys_eligible: false,
            },
        );
        let url = format!("/{locale}/panel/payments/coin-checkout");
        assert_eq!(
            chrome
                .link("sandbox-coin-checkout")
                .map(|link| link.url.as_str()),
            enabled.then_some(url.as_str()),
        );
    }
    Ok(())
}

#[tokio::test]
async fn postgres_sandbox_sales_keep_existing_stripe_webhook_settlement() -> TestResult {
    let db = Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let account = db.account().await?;
    let payer = db.token(account).await?;
    let other = db.token(db.account().await?).await?;
    let dir = tempfile::tempdir()?;
    let key = dir.path().join("key");
    let webhook = dir.path().join("webhook");
    let stripe_secret = "whsec_sandbox_overlap_fixture";
    std::fs::write(&key, "sk_test_sandbox_overlap_fixture")?;
    std::fs::write(&webhook, stripe_secret)?;
    let app = |sandbox: bool, stripe: bool| {
        let host = Host {
            pool: db.pool.clone(),
            oauth: db.config.clone(),
            projection: lcfa::Projection::new(
                db.pool.clone(),
                lcfa::Settings::default(),
                Arc::new(lcfa::DenyAccounts),
            ),
        };
        configured_router_with(
            db.pool.clone(),
            |name| match name {
                "OTERYN_ENV" => Some("preprod".into()),
                "OTERYN_PUBLIC_ORIGIN" => Some(ORIGIN.into()),
                "OTERYN_PAYMENTS_ENABLED" => Some("true".into()),
                "OTERYN_STRIPE_ENABLED" => Some(stripe.to_string()),
                "PORTAL_COIN_PURCHASES_ENABLED" => Some(sandbox.to_string()),
                "PORTAL_COIN_PACKAGES" => Some(packages().replace("EUR", "PLN")),
                "PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED" => Some("true".into()),
                "PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET" => {
                    Some(String::from_utf8(KEY.to_vec()).unwrap())
                }
                "OTERYN_STRIPE_MERCHANT_ACCOUNT" => Some("acct_sandbox_overlap".into()),
                "OTERYN_STRIPE_SECRET_KEY_FILE" => Some(key.display().to_string()),
                "OTERYN_STRIPE_WEBHOOK_SECRET_FILE" => Some(webhook.display().to_string()),
                _ => None,
            },
            Arc::new(host),
        )
        .0
    };
    let id = Uuid::now_v7();
    // The Session was bound before enabling sandbox sales.
    sqlx::query(
        "WITH quote AS (
             INSERT INTO coin_purchase_quotes
                 (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at,consumed_at)
             VALUES (uuidv7(),$1,uuidv7(),100,499,'PLN',2,'stripe:preprod',now()+interval '1 minute',now())
             RETURNING id,package_id
         ), intent AS (
             INSERT INTO payment_intents (id,account_id,provider,provider_reference,amount,currency,state)
             VALUES ($2,$1,'stripe','cs_overlap',499,'PLN','pending')
         ), purchase AS (
             INSERT INTO coin_purchase_orders
                 (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,
                  exponent,environment,payment_intent_id,state,checkout_url,code,created_at,stripe_checkout_started_at)
             SELECT $2,$1,$2,id,package_id,100,499,'PLN',2,'stripe:preprod',$2,
                    'awaiting_payment',$3,'COIN_ORDER_AWAITING_PAYMENT',now()-interval '25 hours',
                    now()-interval '25 hours' FROM quote
             RETURNING id
         ), checkout AS (
             INSERT INTO stripe_checkouts (order_id,session_id)
             SELECT id,'cs_overlap' FROM purchase RETURNING order_id
         )
         INSERT INTO stripe_checkout_requests
             (order_id,environment,merchant,request_key,minor_units,currency,request_body,status)
         SELECT order_id,'stripe:preprod','acct_sandbox_overlap',$2,499,'PLN','fixture','bound'
         FROM checkout",
    )
    .bind(account)
    .bind(id)
    .bind(format!("{ORIGIN}/native-account/coin-checkout/{id}"))
    .execute(&db.pool)
    .await?;

    let timestamp = time::OffsetDateTime::now_utc().unix_timestamp();
    let body = json!({
        "id": "evt_overlap", "type": "checkout.session.expired", "livemode": false,
        "account": "acct_sandbox_overlap", "created": timestamp,
        "data": {"object": {
            "id": "cs_overlap", "client_reference_id": id, "metadata": {"purchase_id": id},
            "amount_total": 499, "currency": "pln", "payment_status": "unpaid"
        }}
    })
    .to_string();
    let signed = provider_webhook::sign(stripe_secret.as_bytes(), timestamp, body.as_bytes())
        .ok_or("Stripe signature")?;
    let signed = format!("t={timestamp},{signed}");
    let stripe_request = |signature: &str| {
        Request::post(provider_webhook::PATH)
            .header("stripe-signature", signature)
            .body(Body::from(body.clone()))
            .unwrap()
    };
    let catalogue = format!("{API}/catalogue");
    let detail = format!("{API}/requests/{id}");
    let stripe_only = app(false, true);
    assert_eq!(get(stripe_only, &detail, &payer).await.0, StatusCode::OK);
    let overlap = app(true, true);
    let (status, offers) = get(overlap.clone(), &catalogue, &payer).await;
    assert_eq!(status, StatusCode::OK);
    let offers = json(&offers);
    let offer = &offers["packages"][0];
    assert_eq!(offer["id"], PACKAGE);
    let quote = Uuid::parse_str(offer["quote_id"].as_str().ok_or("sandbox quote")?)?;
    let environment: String =
        sqlx::query_scalar("SELECT environment FROM coin_purchase_quotes WHERE id=$1")
            .bind(quote)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(environment, "preprod");
    let (status, order) = get(overlap.clone(), &detail, &payer).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&order)["state"], "awaiting_payment");
    assert!(json(&order)["checkout_url"].is_null());

    assert_eq!(
        overlap
            .clone()
            .oneshot(stripe_request("bad"))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED,
    );
    assert_eq!(
        app(true, false)
            .oneshot(stripe_request(&signed))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED,
    );
    assert_eq!(
        app(false, false)
            .oneshot(stripe_request(&signed))
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE,
    );
    for locale in ["pl", "en"] {
        let path = format!("/{locale}/panel/payments/coin-checkout");
        assert_eq!(
            app(false, false)
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?
                .status(),
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }
    assert_eq!(
        db.count("SELECT count(*) FROM stripe_verified_events")
            .await?,
        0
    );
    let response = overlap.oneshot(stripe_request(&signed)).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let result = to_bytes(response.into_body(), 8192).await?;
    assert_eq!(json(&result)["outcome"], "applied");

    // A fresh router reuses the settled state and idempotency record.
    let restarted = app(true, true);
    let (status, result) = send(restarted.clone(), stripe_request(&signed)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&result)["replay"], true);
    let (status, order) = get(restarted.clone(), &detail, &payer).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&order)["state"], "failed");
    assert_eq!(json(&order)["code"], "COIN_ORDER_CANCELLED");
    assert!(json(&order)["checkout_url"].is_null());
    assert_eq!(
        get(restarted.clone(), &detail, &other).await.0,
        StatusCode::NOT_FOUND
    );
    let (_, offers) = get(restarted.clone(), &catalogue, &payer).await;
    assert_eq!(
        json(&offers)["recent_orders"][0]["code"],
        "COIN_ORDER_CANCELLED"
    );

    let cookie = oteryn_identity::mfa::random_token()?;
    let csrf = oteryn_identity::mfa::random_token()?;
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,
                                  idle_expires_at,absolute_expires_at,authorization_generation,sudo_until)
         SELECT $1,$2,id,'coin-overlap-test',now()+interval '10 minutes',
                now()+interval '1 hour',native_security_generation,now()+interval '5 minutes'
         FROM accounts WHERE id=$3",
    )
    .bind(Sha256::digest(cookie.as_bytes()).to_vec())
    .bind(&csrf)
    .bind(account)
    .execute(&db.pool)
    .await?;
    let history = oteryn_payments::account::router(
        db.pool.clone(),
        oteryn_payments::account::Flags {
            panel_premium_payments: true,
        },
    );
    let export = crate::account_export_router(
        db.pool.clone(),
        oteryn_identity::export::ExportConfig { enabled: true },
        false,
    );
    for (locale, label) in [
        ("pl", "Anulowano po 24 godzinach bez płatności"),
        ("en", "Cancelled after 24 hours without payment"),
    ] {
        for (router, path) in [
            (
                restarted.clone(),
                format!("/{locale}/panel/payments/coin-checkout"),
            ),
            (
                restarted.clone(),
                format!("/native-account/coin-checkout/{id}?lang={locale}"),
            ),
            (history.clone(), format!("/{locale}/panel/payments")),
        ] {
            let response = router
                .oneshot(
                    Request::get(path)
                        .header(header::COOKIE, format!("__Host-oteryn_session={cookie}"))
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            assert!(html.contains(label), "{locale}");
            assert!(!html.contains("checkout.stripe.com"));
        }
        let download = export
            .clone()
            .oneshot(
                Request::post(format!("/{locale}/account/privacy/export"))
                    .header(header::COOKIE, format!("__Host-oteryn_session={cookie}"))
                    .header("x-csrf-token", &csrf)
                    .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                        [192, 0, 2, 1],
                        1000,
                    ))))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(download.status(), StatusCode::OK);
        let data = json(&to_bytes(download.into_body(), 262_144).await?);
        assert_eq!(
            data["coin_purchase_orders"][0]["code"],
            "COIN_ORDER_CANCELLED"
        );
        assert_eq!(data["payment_intents"][0]["state"], "failed");
    }
    assert_eq!(
        db.count("SELECT count(*) FROM stripe_verified_events WHERE outcome='applied'")
            .await?,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM audit_log WHERE action='coin_purchase.cancelled'")
            .await?,
        1
    );

    let sandbox_body = r#"{"version":1,"event_id":"sandbox_overlap","type":"unhandled"}"#;
    let sandbox_signature = provider_webhook::sign(KEY, timestamp, sandbox_body.as_bytes())
        .ok_or("sandbox signature")?;
    let sandbox_request = || {
        Request::post(provider_webhook::PATH)
            .header(provider_webhook::TIMESTAMP_HEADER, timestamp)
            .header(provider_webhook::SIGNATURE_HEADER, &sandbox_signature)
    };
    let forged_stripe = sandbox_request()
        .header("stripe-signature", "bad")
        .body(Body::from(sandbox_body))?;
    assert_eq!(
        send(restarted.clone(), forged_stripe).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        db.count("SELECT count(*) FROM payment_provider_webhook_events")
            .await?,
        0
    );
    let (status, result) = send(restarted, sandbox_request().body(Body::from(sandbox_body))?).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&result)["outcome"], "ignored");
    assert_eq!(
        db.count("SELECT count(*) FROM payment_provider_webhook_events WHERE outcome='ignored'")
            .await?,
        1
    );
    db.close().await
}

#[tokio::test]
async fn catalogue_order_paid_credits_once() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);

    let (status, body) = get(db.app(&service), &format!("{API}/balance"), &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        br#"{"version":1,"revision":1,"total_coins":0,"available_coins":0,"transferable_coins":0,"review_required":false}"#
    );

    let (status, body) = get(db.app(&service), &format!("{API}/catalogue"), &token).await;
    assert_eq!(status, StatusCode::OK);
    let catalogue = json(&body);
    let quote = catalogue["packages"][0]["quote_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        body,
        format!(
            r#"{{"version":1,"sandbox":true,"character_id":null,"packages":[{{"id":"{PACKAGE}","quote_id":"{quote}","title":"500 coins","coins":500,"price":{{"minor_units":499,"currency":"EUR","exponent":2}},"valid_for_seconds":120}}],"recent_orders":[]}}"#
        )
        .into_bytes()
    );

    let request_id = Uuid::now_v7();
    let (status, body) = post(
        db.app(&service),
        &token,
        order_body(request_id, &quote, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let order = json(&body)["order_id"].as_str().unwrap().to_owned();
    assert_eq!(
        body,
        format!(
            r#"{{"version":1,"order_id":"{order}","request_id":"{request_id}","revision":1,"package_id":"{PACKAGE}","quote_id":"{quote}","character_id":null,"coins":500,"price":{{"minor_units":499,"currency":"EUR","exponent":2}},"sandbox":true,"state":"awaiting_payment","checkout_url":"{ORIGIN}/native-account/coin-checkout/{order}","receipt_id":null,"review_required":false,"code":"COIN_ORDER_AWAITING_PAYMENT"}}"#
        )
        .into_bytes()
    );
    let order_id = Uuid::parse_str(&order)?;

    // Opening the checkout page never credits.
    let viewed = service.checkout(payer, order_id).await?;
    assert_eq!(viewed.state, OrderState::AwaitingPayment);
    assert_eq!(top_ups(&db, payer).await, 0);
    // Another payer cannot see or act on the order.
    let stranger = db.account().await?;
    assert_eq!(
        service.checkout(stranger, order_id).await,
        Err(CoinError::NotFound)
    );
    assert_eq!(
        service.sandbox_complete(stranger, order_id, true).await,
        Err(CoinError::NotFound)
    );

    let paid = service.sandbox_complete(payer, order_id, true).await?;
    assert_eq!(paid.state, OrderState::Paid);
    assert_eq!(top_ups(&db, payer).await, 1);
    // A duplicate verified delivery of the same event credits nothing.
    let intent: Uuid =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(order_id)
            .fetch_one(&db.pool)
            .await?;
    let event = PaymentEvent {
        event_id: format!("coin-checkout:{intent}:paid"),
        intent_id: intent,
        provider_reference: format!("test:{intent}"),
        amount: oteryn_payments::Amount {
            minor_units: 499,
            currency: "EUR".into(),
        },
        state: IntentState::Succeeded,
    };
    let raw = serde_json::to_vec(&event)?;
    let signature = provider().sign(&raw)?;
    assert_eq!(
        service.webhook(&raw, &signature).await?,
        WebhookOutcome::Replay
    );
    // A fresh event ID for the same payment cannot credit again either.
    let mut again = event.clone();
    again.event_id = format!("other:{intent}");
    let raw = serde_json::to_vec(&again)?;
    assert!(
        service
            .webhook(&raw, &provider().sign(&raw)?)
            .await
            .is_err()
    );
    // Unsigned or wrongly signed events are refused before parsing.
    assert!(matches!(
        service.webhook(&raw, &[0; 32]).await,
        Err(PaymentError::BadSignature)
    ));
    assert_eq!(top_ups(&db, payer).await, 1);

    let (status, body) = get(
        db.app(&service),
        &format!("{API}/requests/{request_id}"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let status_reply = json(&body);
    let receipt = status_reply["receipt_id"].as_str().unwrap().to_owned();
    assert_eq!(
        body,
        format!(
            r#"{{"version":1,"order_id":"{order}","request_id":"{request_id}","revision":2,"package_id":"{PACKAGE}","quote_id":"{quote}","character_id":null,"coins":500,"price":{{"minor_units":499,"currency":"EUR","exponent":2}},"sandbox":true,"state":"paid","checkout_url":null,"receipt_id":"{receipt}","review_required":false,"code":"COIN_ORDER_PAID"}}"#
        )
        .into_bytes()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM invoices WHERE id=$1::uuid AND account_id=$2"
        )
        .bind(&receipt)
        .bind(payer)
        .fetch_one(&db.pool)
        .await?,
        1
    );

    // Balance revision = wallet revision (2: one credit) + the payer's order
    // revisions (2: created, paid), so review transitions also advance it (H019).
    let (status, body) = get(db.app(&service), &format!("{API}/balance"), &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        br#"{"version":1,"revision":4,"total_coins":500,"available_coins":500,"transferable_coins":500,"review_required":false}"#
    );
    // Payment again from the page is a no-op on a paid order.
    service.sandbox_complete(payer, order_id, true).await?;
    service.sandbox_complete(payer, order_id, false).await?;
    assert_eq!(
        service.order(payer, request_id).await?.state,
        OrderState::Paid
    );
    assert_eq!(top_ups(&db, payer).await, 1);
    // History is payer-scoped.
    let (_, body) = get(db.app(&service), &format!("{API}/catalogue"), &token).await;
    assert_eq!(json(&body)["recent_orders"][0]["order_id"], order.as_str());
    db.close().await
}

#[derive(Debug)]
struct Active;
impl AccountReader for Active {
    async fn state_in(
        &self,
        _: &mut sqlx::PgConnection,
        id: Uuid,
    ) -> Result<AccountState, PaymentError> {
        self.state(id).await
    }
    async fn state(&self, _: Uuid) -> Result<AccountState, PaymentError> {
        Ok(AccountState::Active)
    }
}

#[tokio::test]
async fn paid_never_follows_failed() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);
    let quote = quote(db.app(&service), &token).await;
    let request_id = Uuid::now_v7();
    let order = service
        .create_order(
            payer,
            &CoinOrderRequest::decode(order_body(request_id, &quote, None).as_bytes()).unwrap(),
        )
        .await?;
    let failed = service
        .sandbox_complete(payer, order.order_id, false)
        .await?;
    assert_eq!(failed.state, OrderState::Failed);
    assert_eq!(
        (failed.revision, failed.checkout_url, failed.receipt_id),
        (2, None, None)
    );
    let intent: Uuid =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(order.order_id)
            .fetch_one(&db.pool)
            .await?;
    let paid = PaymentEvent {
        event_id: format!("late-paid:{intent}"),
        intent_id: intent,
        provider_reference: format!("test:{intent}"),
        amount: oteryn_payments::Amount {
            minor_units: 499,
            currency: "EUR".into(),
        },
        state: IntentState::Succeeded,
    };
    let raw = serde_json::to_vec(&paid)?;
    assert!(matches!(
        service.webhook(&raw, &provider().sign(&raw)?).await,
        Err(PaymentError::IllegalTransition)
    ));
    assert_eq!(
        service
            .sandbox_complete(payer, order.order_id, true)
            .await?
            .state,
        OrderState::Failed
    );
    // The generic payments webhook never applies events to a coin order.
    let generic = Payments::new(
        db.pool.clone(),
        provider(),
        Active,
        PaymentFlags { enabled: true },
    );
    assert!(matches!(
        generic.webhook(&raw, &provider().sign(&raw)?).await,
        Err(PaymentError::NotFound)
    ));
    // A failed order was never paid: a refund has nothing to reverse.
    let mut refund = paid.clone();
    refund.event_id = format!("refund:{intent}");
    refund.state = IntentState::Refunded;
    let raw = serde_json::to_vec(&refund)?;
    assert!(
        service
            .webhook(&raw, &provider().sign(&raw)?)
            .await
            .is_err()
    );
    let current = service.order(payer, request_id).await?;
    assert_eq!((current.state, current.revision), (OrderState::Failed, 2));
    assert_eq!(top_ups(&db, payer).await, 0);
    db.close().await
}

#[tokio::test]
async fn scopes_are_separate_tokens() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let service = db.service(vec![]);
    let coins = db.tokens(payer, oauth::ACCOUNT_SERVICES_SCOPE).await?;
    assert_eq!(coins.scope, "game:account-services");
    let ticket = db.tokens(payer, oauth::TICKET_SCOPE).await?;
    assert_eq!(ticket.scope, "game:ticket");

    // A game:ticket token never authorizes coin routes.
    for path in [
        "catalogue",
        "balance",
        "requests/01934f10-7c02-7001-805b-3b1122334401",
    ] {
        let (status, _) = get(
            db.app(&service),
            &format!("{API}/{path}"),
            &ticket.access_token,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let (status, _) = post(
        db.app(&service),
        &ticket.access_token,
        order_body(Uuid::now_v7(), PACKAGE, None),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = get(
        db.app(&service),
        &format!("{API}/balance"),
        &coins.access_token,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // An account-services token never verifies as a ticket token or mints a ticket.
    assert!(
        oauth::verify_access(&db.pool, &db.config, &coins.access_token)
            .await
            .is_err()
    );
    assert_eq!(
        oauth::verify_access(&db.pool, &db.config, &ticket.access_token).await?,
        payer
    );
    let player = oteryn_player_api::router(oteryn_player_api::Api {
        tickets: oteryn_gameauth::tickets::Tickets::new(
            db.pool.clone(),
            oteryn_gameauth::tickets::Settings {
                enabled: true,
                nonproduction: true,
            },
            crate::game_login::ticket_authority(db.config.clone()),
        ),
        projection: None,
    });
    let issue = |token: &str| {
        request(
            "POST",
            "/api/v1/game-auth/tickets",
            Some(token),
            Body::from(r#"{"protocol_version":1}"#),
        )
    };
    let response = player.clone().oneshot(issue(&coins.access_token)).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = player.oneshot(issue(&ticket.access_token)).await?;
    assert_eq!(response.status(), StatusCode::OK);

    // A refresh keeps the family's single scope and cannot switch it.
    let refresh = |token: &str, scope: &str| oauth::TokenRequest {
        grant_type: "refresh_token".into(),
        client_id: db.client.to_string(),
        refresh_token: token.into(),
        scope: scope.into(),
        ..Default::default()
    };
    assert_eq!(
        oauth::exchange(
            &db.pool,
            &db.config,
            &refresh(&coins.refresh_token, oauth::TICKET_SCOPE)
        )
        .await
        .err(),
        Some(oauth::Error::InvalidGrant)
    );
    let fresh = db.tokens(payer, oauth::ACCOUNT_SERVICES_SCOPE).await?;
    let rotated = oauth::exchange(&db.pool, &db.config, &refresh(&fresh.refresh_token, "")).await?;
    assert_eq!(rotated.scope, "game:account-services");
    assert_eq!(
        oauth::verify_account_services(&db.pool, &db.config, &rotated.access_token).await?,
        payer
    );
    db.close().await
}

#[tokio::test]
async fn refusals_change_nothing() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let other = db.account().await?;
    let mine = Uuid::now_v7();
    let foreign = Uuid::now_v7();
    let token = db.token(payer).await?;
    let other_token = db.token(other).await?;
    let service = db.service(vec![(payer, mine), (other, foreign)]);

    // No or malformed credentials.
    let (status, _) = send(
        db.app(&service),
        request("GET", &format!("{API}/balance"), None, Body::empty()),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = get(db.app(&service), &format!("{API}/balance"), "not-a-token").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Character context: owned echoes it, foreign is 403 for catalogue and order.
    let (status, body) = get(
        db.app(&service),
        &format!("{API}/catalogue?character_id={mine}"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let catalogue = json(&body);
    assert_eq!(catalogue["character_id"], mine.to_string());
    let bound = catalogue["packages"][0]["quote_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, _) = get(
        db.app(&service),
        &format!("{API}/catalogue?character_id={foreign}"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = post(
        db.app(&service),
        &token,
        order_body(Uuid::now_v7(), &bound, Some(foreign)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // The quote binds its character: a context-free order cannot use it.
    let (status, _) = post(
        db.app(&service),
        &token,
        order_body(Uuid::now_v7(), &bound, None),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // Another payer's quote cannot be used.
    let theirs = quote(db.app(&service), &other_token).await;
    let (status, _) = post(
        db.app(&service),
        &token,
        order_body(Uuid::now_v7(), &theirs, None),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // Unknown quote.
    let (status, _) = post(
        db.app(&service),
        &token,
        order_body(Uuid::now_v7(), &Uuid::now_v7().to_string(), None),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Expired quote.
    let expired = quote(db.app(&service), &token).await;
    sqlx::query(
        "UPDATE coin_purchase_quotes SET expires_at=now()-interval '1 second' WHERE id=$1::uuid",
    )
    .bind(&expired)
    .execute(&db.pool)
    .await?;
    let (status, _) = post(
        db.app(&service),
        &token,
        order_body(Uuid::now_v7(), &expired, None),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Consumed quote: one order, then another request ID for it conflicts.
    let consumed = quote(db.app(&service), &token).await;
    let first = Uuid::now_v7();
    let (status, created) =
        post(db.app(&service), &token, order_body(first, &consumed, None)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = post(
        db.app(&service),
        &token,
        order_body(Uuid::now_v7(), &consumed, None),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Changed replay: same request ID, different quote, package or character.
    let orders = db
        .count("SELECT count(*) FROM coin_purchase_orders")
        .await?;
    let unused = quote(db.app(&service), &token).await;
    for changed in [
        order_body(first, &unused, None),
        order_body(first, &consumed, Some(mine)),
        order_body(first, &consumed, None).replace(PACKAGE, &Uuid::now_v7().to_string()),
    ] {
        let (status, _) = post(db.app(&service), &token, changed).await;
        assert_eq!(status, StatusCode::CONFLICT);
    }
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_orders")
            .await?,
        orders
    );
    let still: Option<bool> = sqlx::query_scalar(
        "SELECT consumed_at IS NULL FROM coin_purchase_quotes WHERE id=$1::uuid",
    )
    .bind(&unused)
    .fetch_optional(&db.pool)
    .await?;
    assert_eq!(still, Some(true));

    // Identical replay returns the same order, even after the quote expired.
    sqlx::query(
        "UPDATE coin_purchase_quotes SET expires_at=now()-interval '1 second' WHERE id=$1::uuid",
    )
    .bind(&consumed)
    .execute(&db.pool)
    .await?;
    let (status, replayed) =
        post(db.app(&service), &token, order_body(first, &consumed, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replayed, created);

    // Unknown requests and other payers' requests are 404.
    let (status, _) = get(
        db.app(&service),
        &format!("{API}/requests/{}", Uuid::now_v7()),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(
        db.app(&service),
        &format!("{API}/requests/{first}"),
        &other_token,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Ineligible payer at order time (closed after the token was issued).
    let late = quote(db.app(&service), &other_token).await;
    sqlx::query("UPDATE accounts SET email_verified_at=NULL WHERE id=$1")
        .bind(other)
        .execute(&db.pool)
        .await?;
    let request =
        CoinOrderRequest::decode(order_body(Uuid::now_v7(), &late, None).as_bytes()).unwrap();
    assert_eq!(
        service.create_order(other, &request).await,
        Err(CoinError::Conflict)
    );
    db.close().await
}

#[tokio::test]
async fn bad_input_is_400() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);
    let quote = quote(db.app(&service), &token).await;
    let good = order_body(Uuid::now_v7(), &quote, None);
    for bad in [
        good.replace('}', r#","price":1}"#),
        good.replace(r#","character_id":null"#, ""),
        good.replace(&quote, &quote.to_uppercase()),
        good.replace(&quote, "6f1c1c1e-6b1a-4c1a-8f1a-1a1a1a1a1a1a"),
        good.replace(r#""version":1"#, r#""version":2"#),
        format!("{good}{}", " ".repeat(8192)),
        "not json".into(),
    ] {
        let (status, _) = post(db.app(&service), &token, bad.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad:.80}");
    }
    for path in [
        format!("{API}/requests/not-a-uuid"),
        format!(
            "{API}/requests/{}",
            Uuid::now_v7().to_string().to_uppercase()
        ),
        format!("{API}/requests/6f1c1c1e-6b1a-4c1a-8f1a-1a1a1a1a1a1a"),
        format!("{API}/catalogue?character_id=6f1c1c1e-6b1a-4c1a-8f1a-1a1a1a1a1a1a"),
        format!("{API}/catalogue?account_id={payer}"),
        format!(
            "{API}/catalogue?character_id={0}&character_id={0}",
            Uuid::now_v7()
        ),
        format!("{API}/balance?account_id={payer}"),
    ] {
        let (status, _) = get(db.app(&service), &path, &token).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    }
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_orders")
            .await?,
        0
    );
    let (status, _) = post(db.app(&service), &token, good).await;
    assert_eq!(status, StatusCode::OK);
    db.close().await
}

#[tokio::test]
async fn concurrent_creates_have_one_winner() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);
    let decode = |body: String| CoinOrderRequest::decode(body.as_bytes()).unwrap();

    // Different request IDs for one quote: exactly one order.
    let shared = quote(db.app(&service), &token).await;
    let (a, b) = (
        decode(order_body(Uuid::now_v7(), &shared, None)),
        decode(order_body(Uuid::now_v7(), &shared, None)),
    );
    let (first, second) = tokio::join!(
        service.create_order(payer, &a),
        service.create_order(payer, &b)
    );
    let outcomes = [first, second];
    assert_eq!(outcomes.iter().filter(|o| o.is_ok()).count(), 1);
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| **o == Err(CoinError::Conflict))
            .count(),
        1
    );

    // The identical request twice at once: both get the same order.
    let fresh = quote(db.app(&service), &token).await;
    let same = decode(order_body(Uuid::now_v7(), &fresh, None));
    let (first, second) = tokio::join!(
        service.create_order(payer, &same),
        service.create_order(payer, &same)
    );
    assert_eq!(first?.order_id, second?.order_id);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_orders")
            .await?,
        2
    );

    // Concurrent payment completions credit once.
    let order = service.order(payer, same.request_id).await?;
    let (x, y) = tokio::join!(
        service.sandbox_complete(payer, order.order_id, true),
        service.sandbox_complete(payer, order.order_id, true)
    );
    assert_eq!(x?.state, OrderState::Paid);
    assert_eq!(y?.state, OrderState::Paid);
    assert_eq!(top_ups(&db, payer).await, 1);
    db.close().await
}

async fn awaiting_order(
    db: &Database,
    service: &Arc<CoinPurchases>,
    payer: Uuid,
    token: &str,
) -> Result<(Uuid, Uuid, Uuid), Box<dyn std::error::Error>> {
    let quote = quote(db.app(service), token).await;
    let request_id = Uuid::now_v7();
    let request = CoinOrderRequest::decode(order_body(request_id, &quote, None).as_bytes())
        .ok_or("order body")?;
    let order = service.create_order(payer, &request).await?;
    let intent: Uuid =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(order.order_id)
            .fetch_one(&db.pool)
            .await?;
    Ok((order.order_id, intent, request_id))
}

#[tokio::test]
async fn ineligible_payer_at_payment_is_held_without_coins() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);
    let (order, intent, request) = awaiting_order(&db, &service, payer, &token).await?;
    // The provider checkout exists while the payer is still eligible.
    service.checkout(payer, order).await?;
    // The account loses eligibility after ordering; then the provider's verified
    // payment event arrives.
    sqlx::query("UPDATE accounts SET email_verified_at=NULL WHERE id=$1")
        .bind(payer)
        .execute(&db.pool)
        .await?;
    let event = PaymentEvent {
        event_id: format!("provider:{intent}:paid"),
        intent_id: intent,
        provider_reference: format!("test:{intent}"),
        amount: oteryn_payments::Amount {
            minor_units: 499,
            currency: "EUR".into(),
        },
        state: IntentState::Succeeded,
    };
    let raw = serde_json::to_vec(&event)?;
    assert_eq!(
        service.webhook(&raw, &provider().sign(&raw)?).await?,
        WebhookOutcome::Applied
    );
    let held = service.order(payer, request).await?;
    assert_eq!(held.state, OrderState::Processing);
    assert!(held.review_required);
    assert_eq!(held.code, "COIN_ORDER_REVIEW_REQUIRED");
    assert_eq!((held.checkout_url, held.receipt_id), (None, None));
    assert_eq!(top_ups(&db, payer).await, 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM invoices WHERE account_id=$1")
            .bind(payer)
            .fetch_one(&db.pool)
            .await?,
        0
    );
    // A redelivery and the page stay held; nothing is ever credited.
    assert_eq!(
        service.webhook(&raw, &provider().sign(&raw)?).await?,
        WebhookOutcome::Replay
    );
    assert_eq!(
        service.sandbox_complete(payer, order, true).await?.state,
        OrderState::Processing
    );
    assert_eq!(
        service.order(payer, request).await?.state,
        OrderState::Processing
    );
    assert_eq!(top_ups(&db, payer).await, 0);
    db.close().await
}

#[tokio::test]
async fn replayed_event_id_with_another_payload_is_refused() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);
    let (order, intent, _) = awaiting_order(&db, &service, payer, &token).await?;
    assert_eq!(
        service.sandbox_complete(payer, order, true).await?.state,
        OrderState::Paid
    );
    let exact = PaymentEvent {
        event_id: format!("coin-checkout:{intent}:paid"),
        intent_id: intent,
        provider_reference: format!("test:{intent}"),
        amount: oteryn_payments::Amount {
            minor_units: 499,
            currency: "EUR".into(),
        },
        state: IntentState::Succeeded,
    };
    let mut amount = exact.clone();
    amount.amount.minor_units = 1;
    let mut currency = exact.clone();
    currency.amount.currency = "USD".into();
    let mut reference = exact.clone();
    reference.provider_reference = "test:other".into();
    for changed in [amount, currency, reference] {
        let raw = serde_json::to_vec(&changed)?;
        assert!(
            service
                .webhook(&raw, &provider().sign(&raw)?)
                .await
                .is_err(),
            "{changed:?}"
        );
    }
    // The exact replay is still recognised; one credit in total.
    let raw = serde_json::to_vec(&exact)?;
    assert_eq!(
        service.webhook(&raw, &provider().sign(&raw)?).await?,
        WebhookOutcome::Replay
    );
    assert_eq!(top_ups(&db, payer).await, 1);
    assert_eq!(
        service.checkout(payer, order).await?.state,
        OrderState::Paid
    );
    db.close().await
}

// ---- Phase B: reversals, changed-payload replays, restricted payers. ----

fn coin_event(intent: Uuid, event_id: &str, state: EventState) -> CoinEvent {
    CoinEvent {
        event_id: event_id.to_owned(),
        intent_id: intent,
        provider_reference: format!("test:{intent}"),
        amount: oteryn_payments::Amount {
            minor_units: 499,
            currency: "EUR".into(),
        },
        state,
    }
}
async fn deliver(
    service: &CoinPurchases,
    event: &CoinEvent,
) -> Result<WebhookOutcome, PaymentError> {
    let raw = serde_json::to_vec(event).unwrap();
    service.webhook(&raw, &provider().sign(&raw).unwrap()).await
}
async fn paid_order(
    db: &Database,
    service: &Arc<CoinPurchases>,
    payer: Uuid,
) -> Result<(Uuid, Uuid, Uuid), Box<dyn std::error::Error>> {
    let token = db.token(payer).await?;
    let (order, intent, request) = awaiting_order(db, service, payer, &token).await?;
    assert_eq!(
        service.sandbox_complete(payer, order, true).await?.state,
        OrderState::Paid
    );
    Ok((order, intent, request))
}
async fn wallet_of(service: &CoinPurchases, payer: Uuid) -> CoinBalance {
    service.balance(payer).await.unwrap()
}
async fn audits(db: &Database, action: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action=$1")
        .bind(action)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}
async fn reversal_debits(db: &Database, payer: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM wallet_operations WHERE account_id=$1 AND kind='adjustment' AND reason LIKE 'coin-purchase-reversal:%'")
        .bind(payer)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn refund_then_chargeback_reverses_the_credit_once() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);
    let (order, intent, request) = paid_order(&db, &service, payer).await?;
    assert_eq!(wallet_of(&service, payer).await.total_coins, 500);

    let refund = coin_event(
        intent,
        &format!("provider:{intent}:refund"),
        EventState::Refunded,
    );
    assert_eq!(deliver(&service, &refund).await?, WebhookOutcome::Applied);
    let (status, body) = get(
        db.app(&service),
        &format!("{API}/requests/{request}"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let receipt = json(&body)["receipt_id"].as_str().unwrap().to_owned();
    assert_eq!(
        body,
        format!(
            r#"{{"version":1,"order_id":"{order}","request_id":"{request}","revision":3,"package_id":"{PACKAGE}","quote_id":"{}","character_id":null,"coins":500,"price":{{"minor_units":499,"currency":"EUR","exponent":2}},"sandbox":true,"state":"refunded","checkout_url":null,"receipt_id":"{receipt}","review_required":false,"code":"COIN_ORDER_REFUNDED"}}"#,
            json(&body)["quote_id"].as_str().unwrap()
        )
        .into_bytes()
    );
    let balance = wallet_of(&service, payer).await;
    assert_eq!(
        (
            balance.total_coins,
            balance.available_coins,
            balance.review_required
        ),
        (0, 0, false)
    );
    assert_eq!(reversal_debits(&db, payer).await, 1);
    assert_eq!(audits(&db, "coin_purchase.reversal_recorded").await, 1);
    assert_eq!(
        audits(&db, "wallet.coin_purchase_reversal.debited").await,
        1
    );

    // The same provider event again (a redelivery or a restart) is a replay.
    assert_eq!(deliver(&service, &refund).await?, WebhookOutcome::Replay);
    // A chargeback after the refund changes the state, never debits again.
    let chargeback = coin_event(
        intent,
        &format!("provider:{intent}:chargeback"),
        EventState::Chargeback,
    );
    assert_eq!(
        deliver(&service, &chargeback).await?,
        WebhookOutcome::Applied
    );
    let current = service.order(payer, request).await?;
    assert_eq!(
        (current.state, current.revision, current.code.as_str()),
        (OrderState::Chargeback, 4, "COIN_ORDER_CHARGEBACK")
    );
    assert_eq!(current.receipt_id.map(|r| r.to_string()), Some(receipt));
    // Chargeback is terminal; a late paid event cannot resurrect the order or
    // credit again, and another refund is refused.
    let late = coin_event(
        intent,
        &format!("provider:{intent}:late"),
        EventState::Succeeded,
    );
    assert_eq!(deliver(&service, &late).await?, WebhookOutcome::Applied);
    assert_eq!(audits(&db, "coin_purchase.settlement_fenced").await, 1);
    let again = coin_event(
        intent,
        &format!("provider:{intent}:again"),
        EventState::Refunded,
    );
    assert!(matches!(
        deliver(&service, &again).await,
        Err(PaymentError::IllegalTransition)
    ));
    assert_eq!(
        service.order(payer, request).await?.state,
        OrderState::Chargeback
    );
    assert_eq!(top_ups(&db, payer).await, 1);
    assert_eq!(reversal_debits(&db, payer).await, 1);
    assert_eq!(wallet_of(&service, payer).await.total_coins, 0);
    assert_eq!(
        db.count(
            "SELECT count(*) FROM coin_purchase_reversals WHERE outcome='debited' AND debited=500"
        )
        .await?,
        1
    );
    let intent_state: String = sqlx::query_scalar("SELECT state FROM payment_intents WHERE id=$1")
        .bind(intent)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(intent_state, "chargeback");
    db.close().await
}

#[tokio::test]
async fn concurrent_reversals_debit_once_even_for_a_banned_payer() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let service = db.service(vec![]);
    let (_, intent, request) = paid_order(&db, &service, payer).await?;
    // A banned account still owes the reversed coins.
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(payer)
        .execute(&db.pool)
        .await?;
    let refund = coin_event(
        intent,
        &format!("provider:{intent}:refund"),
        EventState::Refunded,
    );
    let chargeback = coin_event(
        intent,
        &format!("provider:{intent}:cb"),
        EventState::Chargeback,
    );
    let (a, b, c, d) = tokio::join!(
        deliver(&service, &refund),
        deliver(&service, &refund),
        deliver(&service, &chargeback),
        deliver(&service, &chargeback),
    );
    let outcomes = [a, b, c, d];
    assert!(
        outcomes
            .iter()
            .any(|o| matches!(o, Ok(WebhookOutcome::Applied))),
        "{outcomes:?}"
    );
    assert_eq!(reversal_debits(&db, payer).await, 1);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_reversals")
            .await?,
        1
    );
    let state = service.order(payer, request).await?.state;
    assert!(matches!(
        state,
        OrderState::Refunded | OrderState::Chargeback
    ));
    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(payer)
        .execute(&db.pool)
        .await?;
    let balance = wallet_of(&service, payer).await;
    assert_eq!((balance.total_coins, balance.available_coins), (0, 0));
    db.close().await
}

#[tokio::test]
async fn settlement_waiting_for_wallet_observes_committed_purchase_hold() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?.ok_or("PostgreSQL is required")?;
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);
    let (reversed_order, _, _) = paid_order(&db, &service, payer).await?;
    let (_, intent, request) = awaiting_order(&db, &service, payer, &token).await?;
    let before = wallet_of(&service, payer).await;

    // Model the reversal's critical section: its hold is committed while
    // settlement is waiting for the same payer's wallet lock.
    let mut reversal = db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *reversal)
        .await?;
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(payer)
        .fetch_one(&mut *reversal)
        .await?;
    let settling = service.clone();
    let settlement = tokio::spawn(async move {
        deliver(
            &settling,
            &coin_event(
                intent,
                &format!("provider:{intent}:paid"),
                EventState::Succeeded,
            ),
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(&db.pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await??;
    sqlx::query("INSERT INTO coin_purchase_holds (account_id,order_id,reason) VALUES ($1,$2,'reversal_insufficient_balance')")
        .bind(payer).bind(reversed_order).execute(&mut *reversal).await?;
    reversal.commit().await?;
    assert_eq!(settlement.await??, WebhookOutcome::Applied);

    let held = service.order(payer, request).await?;
    assert_eq!(held.state, OrderState::Processing);
    assert!(held.review_required);
    assert_eq!(held.code, "COIN_ORDER_REVIEW_REQUIRED");
    assert!(held.receipt_id.is_none());
    let after = wallet_of(&service, payer).await;
    assert_eq!(after.total_coins, before.total_coins);
    assert_eq!(after.available_coins, before.available_coins);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_operations WHERE id=$1")
            .bind(intent)
            .fetch_one(&db.pool)
            .await?,
        0
    );
    db.close().await
}

#[tokio::test]
async fn reversal_of_unavailable_coins_holds_and_freezes_purchasing() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);
    // An order awaiting payment before the hold exists.
    let (pending, _, _) = awaiting_order(&db, &service, payer, &token).await?;
    let (order, intent, request) = paid_order(&db, &service, payer).await?;
    // 100 of the 500 purchased coins are reserved (e.g. a Bazaar bid).
    let host = Host {
        pool: db.pool.clone(),
        oauth: db.config.clone(),
        projection: lcfa::Projection::new(
            db.pool.clone(),
            lcfa::Settings::default(),
            Arc::new(lcfa::DenyAccounts),
        ),
    };
    host.ledger().reserve(Uuid::now_v7(), payer, 100).await?;
    let before = wallet_of(&service, payer).await;
    assert_eq!((before.total_coins, before.available_coins), (500, 400));

    let refund = coin_event(
        intent,
        &format!("provider:{intent}:refund"),
        EventState::Refunded,
    );
    assert_eq!(deliver(&service, &refund).await?, WebhookOutcome::Applied);
    let held = service.order(payer, request).await?;
    assert_eq!(
        (held.state, held.review_required, held.code.as_str()),
        (
            OrderState::Refunded,
            true,
            "COIN_ORDER_REVERSAL_REVIEW_REQUIRED"
        )
    );
    // Recover all unreserved coins and hold the unrecovered remainder for review.
    let after = wallet_of(&service, payer).await;
    assert_eq!(
        (
            after.total_coins,
            after.available_coins,
            after.review_required
        ),
        (100, 0, true)
    );
    assert_eq!(reversal_debits(&db, payer).await, 1);
    assert_eq!(
        db.count(
            "SELECT count(*) FROM wallet_operations WHERE reason LIKE 'coin-purchase-reversal:%'"
        )
        .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>("SELECT order_id FROM coin_purchase_holds WHERE account_id=$1 AND reason='reversal_insufficient_balance'")
            .bind(payer)
            .fetch_one(&db.pool)
            .await?,
        order
    );
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_reversals WHERE outcome='held' AND coins=500 AND debited=400")
            .await?,
        1
    );

    // New purchasing is frozen, before any provider call, and audited.
    let quote = quote(db.app(&service), &token).await;
    let (status, _) = post(
        db.app(&service),
        &token,
        order_body(Uuid::now_v7(), &quote, None),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let intents_before = db.count("SELECT count(*) FROM payment_intents").await?;
    assert_eq!(
        service.checkout(payer, pending).await,
        Err(CoinError::Conflict)
    );
    assert_eq!(
        service.sandbox_complete(payer, pending, true).await,
        Err(CoinError::Conflict)
    );
    assert_eq!(
        db.count("SELECT count(*) FROM payment_intents").await?,
        intents_before
    );
    assert_eq!(
        db.count("SELECT count(*) FROM audit_log WHERE action='coin_purchase.payment_refused' AND after->>'reason'='coin_purchase_hold'")
            .await?,
        3
    );
    // A chargeback afterwards keeps the single held reversal and the hold.
    let chargeback = coin_event(
        intent,
        &format!("provider:{intent}:cb"),
        EventState::Chargeback,
    );
    assert_eq!(
        deliver(&service, &chargeback).await?,
        WebhookOutcome::Applied
    );
    let charged = service.order(payer, request).await?;
    assert_eq!(
        (charged.state, charged.code.as_str()),
        (
            OrderState::Chargeback,
            "COIN_ORDER_REVERSAL_REVIEW_REQUIRED"
        )
    );
    assert_eq!(wallet_of(&service, payer).await.total_coins, 100);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_reversals")
            .await?,
        1
    );

    // Staff release the hold: purchasing works again, the held reversal (the
    // unsettled debt) and the wallet stay as they were.
    let staff = Uuid::now_v7();
    let mut connection = db.pool.acquire().await?;
    let hold: Uuid =
        sqlx::query_scalar("SELECT hold_id FROM coin_purchase_holds WHERE account_id=$1")
            .bind(payer)
            .fetch_one(&mut *connection)
            .await?;
    assert_eq!(
        oteryn_payments::coin_store::release_purchase_hold_in(
            &mut connection,
            payer,
            staff,
            hold,
            "Reviewed"
        )
        .await?
        .map(|hold| hold.order_id),
        Some(order)
    );
    assert_eq!(
        oteryn_payments::coin_store::release_purchase_hold_in(
            &mut connection,
            payer,
            staff,
            hold,
            "Reviewed"
        )
        .await?,
        None
    );
    drop(connection);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_hold_releases")
            .await?,
        1
    );
    let fresh = self::quote(db.app(&service), &token).await;
    let (status, _) = post(
        db.app(&service),
        &token,
        order_body(Uuid::now_v7(), &fresh, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_reversals WHERE outcome='held' AND coins=500 AND debited=400")
            .await?,
        1
    );
    assert_eq!(wallet_of(&service, payer).await.total_coins, 100);
    db.close().await
}

/// Test-only audit for a reward grant: accepts it and records the event.
#[derive(Debug, Clone, Copy)]
struct RewardAudit;
impl wallet::AuditHook for RewardAudit {
    async fn adjustment(&self, conn: &mut PgConnection, event: &wallet::AdjustmentAudit) -> bool {
        sqlx::query("INSERT INTO audit_log(actor,action,target,before,after,request_id) VALUES($1,'test.wallet.reward',$2,'{}','{}',$3)")
            .bind(event.actor_id).bind(event.account_id.to_string()).bind(event.operation_id)
            .execute(conn).await.is_ok()
    }
}

/// One coin class (owner decision 2026-11-12): a reversal debits the one
/// balance, so coins of reward origin cover a purchase whose own coins are
/// reserved; the balance never goes negative and no hold is needed.
#[tokio::test]
async fn reversal_debits_reward_origin_coins() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let service = db.service(vec![]);
    let (_, intent, request) = paid_order(&db, &service, payer).await?;
    // 300 of the 500 purchased coins are reserved (e.g. a Bazaar bid), then a
    // 300-coin reward arrives: 500 unreserved coins, 200 of purchase origin.
    let ledger = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        Policy,
        Policy,
        RewardAudit,
    );
    ledger.reserve(Uuid::now_v7(), payer, 300).await?;
    ledger
        .grant(
            Uuid::now_v7(),
            payer,
            300,
            Uuid::now_v7(),
            "Reward",
            wallet::GrantKind::Reward,
        )
        .await?;
    let before = wallet_of(&service, payer).await;
    assert_eq!(
        (
            before.total_coins,
            before.available_coins,
            before.transferable_coins
        ),
        (800, 500, 500)
    );

    let refund = coin_event(
        intent,
        &format!("provider:{intent}:refund"),
        EventState::Refunded,
    );
    assert_eq!(deliver(&service, &refund).await?, WebhookOutcome::Applied);
    let current = service.order(payer, request).await?;
    assert_eq!(
        (
            current.state,
            current.review_required,
            current.code.as_str()
        ),
        (OrderState::Refunded, false, "COIN_ORDER_REFUNDED")
    );
    let after = wallet_of(&service, payer).await;
    assert_eq!(
        (
            after.total_coins,
            after.available_coins,
            after.transferable_coins,
            after.review_required
        ),
        (300, 0, 0, false)
    );
    assert_eq!(reversal_debits(&db, payer).await, 1);
    assert_eq!(
        db.count(
            "SELECT count(*) FROM coin_purchase_reversals WHERE outcome='debited' AND debited=500"
        )
        .await?,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_holds").await?,
        0
    );
    db.close().await
}

#[tokio::test]
async fn reversal_before_credit_fences_the_payment() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);
    let (order, intent, request) = awaiting_order(&db, &service, payer, &token).await?;
    service.checkout(payer, order).await?;
    // The provider reports a refund before the payment (out of order).
    let refund = coin_event(
        intent,
        &format!("provider:{intent}:refund"),
        EventState::Refunded,
    );
    assert_eq!(deliver(&service, &refund).await?, WebhookOutcome::Applied);
    let fenced = service.order(payer, request).await?;
    assert_eq!(
        (
            fenced.state,
            fenced.review_required,
            fenced.code.as_str(),
            fenced.checkout_url,
            fenced.receipt_id
        ),
        (
            OrderState::Processing,
            true,
            "COIN_ORDER_REVERSAL_REVIEW_REQUIRED",
            None,
            None
        )
    );
    // The later payment is retained and credits nothing.
    let paid = coin_event(
        intent,
        &format!("provider:{intent}:paid"),
        EventState::Succeeded,
    );
    assert_eq!(deliver(&service, &paid).await?, WebhookOutcome::Applied);
    assert_eq!(deliver(&service, &paid).await?, WebhookOutcome::Replay);
    assert_eq!(
        service.sandbox_complete(payer, order, true).await?.state,
        OrderState::Processing
    );
    assert_eq!(top_ups(&db, payer).await, 0);
    assert_eq!(wallet_of(&service, payer).await.total_coins, 0);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_reversals WHERE outcome='fenced'")
            .await?,
        1
    );
    // No hold: no coins were ever at risk.
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_holds").await?,
        0
    );
    db.close().await
}

#[tokio::test]
async fn bad_reversal_events_are_refused() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let service = db.service(vec![]);
    let (_, intent, request) = paid_order(&db, &service, payer).await?;
    let good = coin_event(
        intent,
        &format!("provider:{intent}:refund"),
        EventState::Refunded,
    );
    // Wrong amount, currency, reference: refused and audited, nothing reversed.
    let mut amount = good.clone();
    amount.amount.minor_units = 498;
    let mut currency = good.clone();
    currency.amount.currency = "USD".into();
    let mut reference = good.clone();
    reference.provider_reference = "test:other".into();
    for bad in [&amount, &currency, &reference] {
        assert!(matches!(
            deliver(&service, bad).await,
            Err(PaymentError::InvalidInput)
        ));
    }
    assert_eq!(audits(&db, "coin_purchase.event_refused").await, 3);
    // Unsigned, unknown state, unknown member, oversized, unknown intent.
    let raw = serde_json::to_vec(&good)?;
    assert!(matches!(
        service.webhook(&raw, &[0; 32]).await,
        Err(PaymentError::BadSignature)
    ));
    for body in [
        String::from_utf8(raw.clone())?.replace("refunded", "partially_refunded"),
        String::from_utf8(raw.clone())?.replace('}', r#","coins":1}"#),
        format!("{}{}", String::from_utf8(raw.clone())?, " ".repeat(65536)),
    ] {
        let raw = body.into_bytes();
        assert!(matches!(
            service.webhook(&raw, &provider().sign(&raw)?).await,
            Err(PaymentError::InvalidInput)
        ));
    }
    let stranger = coin_event(Uuid::now_v7(), "provider:unknown", EventState::Refunded);
    assert!(matches!(
        deliver(&service, &stranger).await,
        Err(PaymentError::NotFound)
    ));
    let pending = coin_event(intent, "provider:pending", EventState::Pending);
    assert!(matches!(
        deliver(&service, &pending).await,
        Err(PaymentError::IllegalTransition)
    ));
    // Flag off: refused before verification.
    let off = CoinPurchases::new(
        db.pool.clone(),
        CoinSettings::default(),
        provider(),
        Arc::new(TestHost {
            host: Host {
                pool: db.pool.clone(),
                oauth: db.config.clone(),
                projection: lcfa::Projection::new(
                    db.pool.clone(),
                    lcfa::Settings::default(),
                    Arc::new(lcfa::DenyAccounts),
                ),
            },
            owned: vec![],
            pause: None,
        }),
    );
    assert!(matches!(
        deliver(&off, &good).await,
        Err(PaymentError::Disabled)
    ));
    assert_eq!(service.order(payer, request).await?.state, OrderState::Paid);
    assert_eq!(reversal_debits(&db, payer).await, 0);
    assert_eq!(wallet_of(&service, payer).await.total_coins, 500);
    // The good event still applies afterwards.
    assert_eq!(deliver(&service, &good).await?, WebhookOutcome::Applied);
    assert_eq!(wallet_of(&service, payer).await.total_coins, 0);
    db.close().await
}

#[tokio::test]
async fn changed_payload_replays_are_refused_and_audited() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);
    let consumed = quote(db.app(&service), &token).await;
    let first = Uuid::now_v7();
    let (status, created) =
        post(db.app(&service), &token, order_body(first, &consumed, None)).await;
    assert_eq!(status, StatusCode::OK);
    // The identical replay is not audited.
    let (status, replayed) =
        post(db.app(&service), &token, order_body(first, &consumed, None)).await;
    assert_eq!((status, &replayed), (StatusCode::OK, &created));
    assert_eq!(audits(&db, "coin_purchase.request_replay_refused").await, 0);
    let unused = quote(db.app(&service), &token).await;
    let (status, _) = post(db.app(&service), &token, order_body(first, &unused, None)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let row: (Option<Uuid>, String, String, String) = sqlx::query_as("SELECT actor,target,before->>'quote_id',after->>'quote_id' FROM audit_log WHERE action='coin_purchase.request_replay_refused'")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(
        row,
        (
            Some(payer),
            first.to_string(),
            consumed.clone(),
            unused.clone()
        )
    );
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_orders")
            .await?,
        1
    );

    // A provider event ID replayed with another state is refused, changes
    // nothing and is retained for audit with both payloads.
    let order: Uuid = json(&created)["order_id"].as_str().unwrap().parse()?;
    let intent: Uuid =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(order)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(
        service.sandbox_complete(payer, order, true).await?.state,
        OrderState::Paid
    );
    let reused = coin_event(
        intent,
        &format!("coin-checkout:{intent}:paid"),
        EventState::Refunded,
    );
    assert!(matches!(
        deliver(&service, &reused).await,
        Err(PaymentError::InvalidInput)
    ));
    let audit: (String, String) = sqlx::query_as("SELECT before->>'state',after->>'state' FROM audit_log WHERE action='coin_purchase.event_replay_refused'")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(audit, ("succeeded".to_owned(), "refunded".to_owned()));
    assert_eq!(
        service.checkout(payer, order).await?.state,
        OrderState::Paid
    );
    assert_eq!(wallet_of(&service, payer).await.total_coins, 500);
    assert_eq!(reversal_debits(&db, payer).await, 0);
    db.close().await
}

#[tokio::test]
async fn restricted_payers_are_refused_before_any_provider_call() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let staff = db.account().await?;
    let service = db.service(vec![]);
    let restrictions: [(&str, &str); 9] = [
        (
            "UPDATE accounts SET status='suspended' WHERE id=$1",
            "account_suspended",
        ),
        (
            "UPDATE accounts SET status='closed' WHERE id=$1",
            "account_closed",
        ),
        (
            "UPDATE accounts SET status='pending_verification' WHERE id=$1",
            "account_pending_verification",
        ),
        (
            "UPDATE accounts SET email_verified_at=NULL WHERE id=$1",
            "email_unverified",
        ),
        (
            "UPDATE accounts SET email_change_blocked_until=now()+interval '1 day' WHERE id=$1",
            "email_change_lock",
        ),
        (
            "INSERT INTO account_terminations(account_id,scheduled_for) VALUES($1,now()+interval '30 days')",
            "termination_pending",
        ),
        (
            "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES($1,'suspension','active','test',now()-interval '1 minute',now()+interval '1 day',$2)",
            "sanction",
        ),
        (
            "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES($1,'restriction','active','test',now()-interval '1 minute',now()+interval '1 day',$2)",
            "sanction",
        ),
        (
            "WITH i AS (INSERT INTO support_sanction_identities(sanction_id,account_id,kind) VALUES(gen_random_uuid(),$1,'ban') RETURNING sanction_id) INSERT INTO support_sanction_revisions(account_id,revision,sanction_id,intent,active,decision_at,expires_at) SELECT $1,1,sanction_id,jsonb_build_object('staff',$2::uuid),true,now()-interval '1 minute',now()+interval '1 day' FROM i",
            "ban",
        ),
    ];
    for (restrict, reason) in restrictions {
        let payer = db.account().await?;
        let token = db.token(payer).await?;
        let quote = quote(db.app(&service), &token).await;
        let (pending, _, _) = awaiting_order(&db, &service, payer, &token).await?;
        sqlx::query(restrict)
            .bind(payer)
            .bind(staff)
            .execute(&db.pool)
            .await?;
        let request =
            CoinOrderRequest::decode(order_body(Uuid::now_v7(), &quote, None).as_bytes()).unwrap();
        let intents = db.count("SELECT count(*) FROM payment_intents").await?;
        assert_eq!(
            service.create_order(payer, &request).await,
            Err(CoinError::Conflict),
            "{reason}"
        );
        assert_eq!(
            service.checkout(payer, pending).await,
            Err(CoinError::Conflict),
            "{reason}"
        );
        assert_eq!(
            service.sandbox_complete(payer, pending, true).await,
            Err(CoinError::Conflict),
            "{reason}"
        );
        // No order, no consumed quote, no provider intent, no coins.
        assert_eq!(
            db.count("SELECT count(*) FROM payment_intents").await?,
            intents,
            "{reason}"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM coin_purchase_orders WHERE payer_account_id=$1"
            )
            .bind(payer)
            .fetch_one(&db.pool)
            .await?,
            1
        );
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT consumed_at IS NULL FROM coin_purchase_quotes WHERE id=$1::uuid"
            )
            .bind(&quote)
            .fetch_one(&db.pool)
            .await?,
            "{reason}"
        );
        assert_eq!(top_ups(&db, payer).await, 0);
        let audited: Vec<(Option<Uuid>, String)> = sqlx::query_as("SELECT actor,after->>'stage' FROM audit_log WHERE action='coin_purchase.payment_refused' AND target=$1 AND after->>'reason'=$2 ORDER BY id")
            .bind(payer.to_string())
            .bind(reason)
            .fetch_all(&db.pool)
            .await?;
        assert_eq!(
            audited,
            vec![
                (Some(payer), "order".to_owned()),
                (Some(payer), "checkout".to_owned()),
                (Some(payer), "sandbox_payment".to_owned()),
            ],
            "{reason}"
        );
    }
    // A warning, an expired sanction, a lifted typed ban and an expired typed
    // ban do not restrict.
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    sqlx::query("INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES($1,'warning','active','test',now()-interval '1 minute',now()+interval '1 day',$2),($1,'suspension','expired','test',now()-interval '2 days',now()-interval '1 day',$2)")
        .bind(payer)
        .bind(staff)
        .execute(&db.pool)
        .await?;
    let (lifted, expired) = (Uuid::now_v7(), Uuid::now_v7());
    sqlx::query("INSERT INTO support_sanction_identities(sanction_id,account_id,kind) VALUES($2,$1,'ban'),($3,$1,'ban')")
        .bind(payer)
        .bind(lifted)
        .bind(expired)
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO support_sanction_revisions(account_id,revision,sanction_id,intent,active,decision_at,expires_at) VALUES($1,1,$2,'{}',true,now()-interval '2 days',NULL),($1,2,$2,'{}',false,now()-interval '1 day',NULL),($1,3,$3,'{}',true,now()-interval '2 days',now()-interval '1 day')")
        .bind(payer)
        .bind(lifted)
        .bind(expired)
        .execute(&db.pool)
        .await?;
    let (order, _, _) = awaiting_order(&db, &service, payer, &token).await?;
    assert_eq!(
        service.sandbox_complete(payer, order, true).await?.state,
        OrderState::Paid
    );
    db.close().await
}

#[derive(Clone, Copy)]
struct AnalyticsStaff(oteryn_admin::web::StaffIdentity);
impl oteryn_admin::web::StaffSession for AnalyticsStaff {
    async fn resolve(
        &self,
        _: &oteryn_web::session::BrowserSession,
    ) -> Option<oteryn_admin::web::StaffIdentity> {
        Some(self.0)
    }
}
impl oteryn_admin::rbac::AccountStateReader for AnalyticsStaff {
    // Synthetic session authority for this fixture; production denies missing proofs.
    async fn authenticated_in(
        &self,
        connection: &mut sqlx::PgConnection,
        context: oteryn_admin::rbac::CheckContext,
    ) -> std::result::Result<bool, oteryn_admin::rbac::AccountStateUnavailable> {
        if let Some(proof) = context.session_proof {
            oteryn_admin::rbac::durable_session_in(connection, context.account, proof).await
        } else {
            Ok(!context.require_staff_mfa || context.mfa_verified)
        }
    }

    async fn state(
        &self,
        _: Uuid,
    ) -> Result<oteryn_admin::rbac::AccountState, oteryn_admin::rbac::AccountStateUnavailable> {
        Ok(oteryn_admin::rbac::AccountState::Active)
    }
}

#[tokio::test]
async fn l4_04_native_purchase_reaches_real_analytics_once() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let db = Database::open().await?.ok_or("PostgreSQL is required")?;
    let payer = db.account().await?;
    let service = db.service(vec![]);
    let day = oteryn_admin::analytics::now() / 86400 * 86400 - 2 * 86400;
    // The fixture's credit is created on an eligible day; immutable entries
    // are never rewritten after settlement.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE wallet_entries ALTER COLUMN created_at SET DEFAULT to_timestamp({day})"
    )))
    .execute(&db.pool)
    .await?;
    let (_, intent, _) = paid_order(&db, &service, payer).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(payer).execute(&db.pool).await?;
    let staff = AnalyticsStaff(oteryn_admin::web::StaffIdentity {
        account: payer,
        mfa_satisfied: true,
    });
    let app = oteryn_admin::analytics::web::router(
        db.pool.clone(),
        oteryn_admin::analytics::Config {
            present: true,
            authority: "test-game".into(),
            privacy: "policy-1".into(),
            ..Default::default()
        },
        oteryn_admin::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        staff,
        staff,
    );
    for replay in [false, true] {
        if replay {
            // Even if both checkout bindings name the same intent it counts once.
            sqlx::query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id) VALUES($1,$2,'fixed',500,499,'EUR',$3)")
                .bind(Uuid::now_v7()).bind(payer).bind(intent).execute(&db.pool).await?;
            let event = coin_event(
                intent,
                &format!("coin-checkout:{intent}:paid"),
                EventState::Succeeded,
            );
            // sandbox_complete signed and persisted this exact event already.
            assert_eq!(deliver(&service, &event).await?, WebhookOutcome::Replay);
        }
        let response = app
            .clone()
            .oneshot(
                Request::get(format!(
                    "/admin/analytics/economy/data?start={day}&end={}",
                    day + 86400
                ))
                .header("host", "staff.test")
                .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let value: Value = serde_json::from_slice(&to_bytes(response.into_body(), 200000).await?)?;
        let group = &value["groups"][5];
        assert_eq!(group["cells"][0]["values"], serde_json::json!(["1", "500"]));
        assert_eq!(group["cells"][1]["key"], "paid/EUR/minor_units");
        assert_eq!(group["cells"][1]["values"], serde_json::json!(["1", "499"]));
    }
    db.close().await?;
    eprintln!(
        "PG l4_04_native_purchase_reaches_real_analytics_once: {:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn l2_01_shared_transfer_ceiling_refuses_atomically_and_native_balance_reads() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    use oteryn_internal_api::guard::{Identity, VerifiedClient};
    let started = std::time::Instant::now();
    let db = Database::open().await?.ok_or("PostgreSQL is required")?;
    let sender = db.account().await?;
    let recipient = db.account().await?;
    let service = db.service(vec![]);
    let host = Host {
        pool: db.pool.clone(),
        oauth: db.config.clone(),
        projection: lcfa::Projection::new(
            db.pool.clone(),
            lcfa::Settings::default(),
            Arc::new(lcfa::DenyAccounts),
        ),
    };
    let policy = oteryn_wallet::wire::DatabasePolicy;
    let ledger = oteryn_wallet::Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        policy,
        policy,
        policy,
    );
    let max = oteryn_payments::coin::MAX_COINS;
    let mut tx = db.pool.begin().await?;
    host.credit_in(&mut tx, Uuid::now_v7(), sender, 1).await?;
    host.credit_in(&mut tx, Uuid::now_v7(), recipient, max)
        .await?;
    tx.commit().await?;
    let identities = oteryn_wallet::wire::identities(vec![(
        "PORTAL_GAME_COINS_IDENTITIES".into(),
        r#"{"coins.test.invalid":[]}"#.into(),
    )])?;
    let app = oteryn_wallet::wire::router(
        ledger,
        oteryn_wallet::wire::Flags {
            transfers: true,
            market: false,
        },
        identities,
    );
    let key = Uuid::now_v7();
    let mut request = Request::post("/internal/v1/coins/transfers").header("content-type", "application/json")
        .body(Body::from(format!(r#"{{"operation_id":"{key}","sender_account_id":"{sender}","recipient_account_id":"{recipient}","amount":"1"}}"#)))?;
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(Identity::san(
            "coins.test.invalid",
        )?));
    let response = app.oneshot(request).await?;
    let value: Value = serde_json::from_slice(&to_bytes(response.into_body(), 10000).await?)?;
    assert_eq!(value["result"], "invalid");
    assert_eq!(host.ledger().balance(sender).await?.available, 1);
    assert_eq!(db.count("SELECT count(*) FROM wallet_transfers").await?, 0);
    let token = db.token(recipient).await?;
    let (status, body) = get(db.app(&service), &format!("{API}/balance"), &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["total_coins"], max);
    db.close().await?;
    eprintln!(
        "PG l2_01_shared_transfer_ceiling_refuses_atomically_and_native_balance_reads: {:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn settlement_and_store_read_sanctions_committed_during_account_lock_wait() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let staff = db.account().await?;
    for category in ["restriction", "suspension", "ban"] {
        let payer = db.account().await?;
        let token = db.token(payer).await?;
        let pause = Arc::new(EligibilityPause::default());
        let service = db.service_with_pause(vec![], Some(pause.clone()));
        let (order, _, request) = awaiting_order(&db, &service, payer, &token).await?;
        // sandbox_complete checks payable, then Payments::intent checks
        // eligibility again. Pause after that final pre-settlement check.
        pause
            .remaining
            .store(2, std::sync::atomic::Ordering::SeqCst);
        let paying = service.clone();
        let payment =
            tokio::spawn(async move { paying.sandbox_complete(payer, order, true).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), pause.reached.notified()).await?;
        // The initial checkout eligibility check completed. The production
        // sanction writer locks the payer before inserting dependent rows.
        let mut writer = db.pool.begin().await?;
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(payer)
            .fetch_one(&mut *writer)
            .await?;
        if category == "ban" {
            sqlx::query("WITH i AS (INSERT INTO support_sanction_identities(sanction_id,account_id,kind) VALUES(gen_random_uuid(),$1,'ban') RETURNING sanction_id) INSERT INTO support_sanction_revisions(account_id,revision,sanction_id,intent,active,decision_at,expires_at) SELECT $1,1,sanction_id,jsonb_build_object('staff',$2::uuid),true,now()-interval '1 minute',now()+interval '1 day' FROM i")
                .bind(payer).bind(staff).execute(&mut *writer).await?;
        } else {
            sqlx::query("INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES($1,$3,'active','test',now()-interval '1 minute',now()+interval '1 day',$2)")
                .bind(payer).bind(staff).bind(category).execute(&mut *writer).await?;
        }
        let pool = db.pool.clone();
        let store = tokio::spawn(async move {
            let mut tx = pool.begin().await?;
            let state = oteryn_store::purchase::Accounts::state(
                &oteryn_store::purchase::DatabaseAccounts,
                &mut tx,
                payer,
            )
            .await;
            tx.rollback().await?;
            Ok::<_, sqlx::Error>(state)
        });
        pause.resume.notify_one();
        // Observe both readers actually waiting on this writer, rather than
        // relying on scheduler timing to reproduce the old statement snapshot.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND $1=ANY(pg_blocking_pids(pid))")
                    .bind(sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()").fetch_one(&mut *writer).await?)
                    .fetch_one(&db.pool).await?;
                if waiting >= 2 { break; }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            Ok::<_, sqlx::Error>(())
        }).await??;
        writer.commit().await?;
        let paid = tokio::time::timeout(std::time::Duration::from_secs(5), payment).await???;
        assert_eq!(paid.state, OrderState::Processing, "{category}");
        assert!(paid.review_required, "{category}");
        assert_eq!(
            service.order(payer, request).await?.state,
            OrderState::Processing
        );
        assert_eq!(top_ups(&db, payer).await, 0, "{category}");
        assert_eq!(
            store.await???,
            oteryn_store::purchase::AccountState::Restricted
        );
    }
    db.close().await
}

#[tokio::test]
async fn unpaid_order_churn_is_bounded_and_replays_survive_budget() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let service = db.service(vec![]);
    let mut last = None;
    for _ in 0..100 {
        let catalogue = service.catalogue(payer, None).await?;
        let request = CoinOrderRequest::decode(
            order_body(
                Uuid::now_v7(),
                &catalogue.packages[0].quote_id.to_string(),
                None,
            )
            .as_bytes(),
        )
        .ok_or("invalid order fixture")?;
        let order = service.create_order(payer, &request).await?;
        last = Some((request, order));
    }
    assert!(service.catalogue(payer, None).await.is_err());
    let (request, order) = last.ok_or("no orders")?;
    assert_eq!(service.create_order(payer, &request).await?, order);
    // Terminal orders cannot free the rolling issuance budget either.
    sqlx::query("UPDATE coin_purchase_orders SET state='failed',checkout_url=NULL")
        .execute(&db.pool)
        .await?;
    assert!(service.catalogue(payer, None).await.is_err());
    sqlx::query("UPDATE coin_purchase_orders SET state='processing'")
        .execute(&db.pool)
        .await?;
    // The issuance window can elapse, but unpaid orders still block allocation.
    sqlx::query("UPDATE coin_purchase_quotes SET created_at=now()-interval '2 hours'")
        .execute(&db.pool)
        .await?;
    assert!(service.catalogue(payer, None).await.is_err());
    for table in [
        "coin_purchase_quotes",
        "coin_purchase_orders",
        "payment_intents",
    ] {
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(count, 100, "{table}");
    }
    // A previously issued live quote must also be refused by the independent
    // order cap, including concurrent attempts and processing orders.
    let spare = Uuid::now_v7();
    sqlx::query("INSERT INTO coin_purchase_quotes(id,payer_account_id,character_id,package_id,coins,minor_units,currency,exponent,environment,expires_at) SELECT $1,payer_account_id,character_id,package_id,coins,minor_units,currency,exponent,environment,now()+interval '2 minutes' FROM coin_purchase_quotes WHERE id=$2")
        .bind(spare).bind(request.quote_id).execute(&db.pool).await?;
    let a =
        CoinOrderRequest::decode(order_body(Uuid::now_v7(), &spare.to_string(), None).as_bytes())
            .ok_or("invalid order fixture")?;
    let b =
        CoinOrderRequest::decode(order_body(Uuid::now_v7(), &spare.to_string(), None).as_bytes())
            .ok_or("invalid order fixture")?;
    let (a, b) = tokio::join!(
        service.create_order(payer, &a),
        service.create_order(payer, &b)
    );
    assert_eq!(a, Err(CoinError::Unavailable));
    assert_eq!(b, Err(CoinError::Unavailable));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM coin_purchase_orders")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 100);
    db.close().await
}

/// Keep OAuth, LCFA reads and the ownership-to-refusal mapping in production code.
#[tokio::test]
async fn production_lcfa_ownership_refuses_without_purchase_writes() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let payer = db.account().await?;
    let foreign_payer = db.account().await?;
    let token = db.token(payer).await?;
    let mine = Uuid::now_v7();
    let foreign = Uuid::now_v7();
    let authority = "oteryn:character-authority:primary";
    let settings = lcfa::Settings {
        enabled: true,
        environment: oteryn_core::Environment::Testing,
        source_authority: authority.into(),
        freshness_seconds: 120,
        ..lcfa::Settings::default()
    };
    let host = Host {
        pool: db.pool.clone(),
        oauth: db.config.clone(),
        projection: FencedProjection::new(db.pool.clone(), settings.clone()),
    };
    let make_service = |host| {
        Arc::new(CoinPurchases::new(
            db.pool.clone(),
            CoinSettings {
                enabled: true,
                packages: parse_packages(&packages()).unwrap(),
                origin: ORIGIN.into(),
                environment: "testing".into(),
            },
            provider(),
            Arc::new(host),
        ))
    };
    for (account, character) in [(payer, mine), (foreign_payer, foreign)] {
        let world = Uuid::now_v7();
        let content = format!(
            r#"[{{"character_id":"{character}","world_id":"{world}","name":"Synthetic","availability":"AVAILABLE"}}]"#
        );
        sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,$2,'1','1',0,$3)")
            .bind(account).bind(authority).bind(Sha256::digest(content.as_bytes()).to_vec()).execute(&db.pool).await?;
        sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Synthetic','AVAILABLE')")
            .bind(account).bind(character).bind(world).execute(&db.pool).await?;
    }
    let missing_account = Uuid::now_v7();
    let service = make_service(host.clone());
    // Both a positive ownership result and a real quote prove the fixture is live.
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority=$1,complete_through=extract(epoch FROM statement_timestamp())::bigint,observed_at=extract(epoch FROM statement_timestamp())::bigint")
        .bind(authority).execute(&db.pool).await?;
    assert_eq!(host.ownership(payer, mine).await, Ownership::Owned);
    assert_eq!(
        host.ownership(foreign_payer, foreign).await,
        Ownership::Owned
    );
    let (status, body) = get(
        db.app(&service),
        &format!("{API}/catalogue?character_id={mine}"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let quote = json(&body)["packages"][0]["quote_id"]
        .as_str()
        .unwrap()
        .to_owned();
    for case in [
        "foreign",
        "missing",
        "denied",
        "stale",
        "epoch",
        "invalid",
        "unavailable",
        "storage",
    ] {
        let mut candidate = host.clone();
        let character = if case == "foreign" { foreign } else { mine };
        let expected = match case {
            "foreign" => Ownership::NotOwned,
            "missing" => {
                sqlx::query(
                    "UPDATE account_character_snapshots SET account_id=$2 WHERE account_id=$1",
                )
                .bind(payer)
                .bind(missing_account)
                .execute(&db.pool)
                .await?;
                Ownership::NotOwned
            }
            "denied" => {
                candidate.projection.reader = lcfa::Projection::new(
                    db.pool.clone(),
                    settings.clone(),
                    Arc::new(lcfa::DenyAccounts),
                );
                Ownership::NotOwned
            }
            "stale" => {
                sqlx::query("UPDATE account_character_feed SET complete_through=0")
                    .execute(&db.pool)
                    .await?;
                Ownership::Unavailable
            }
            "epoch" => {
                sqlx::query("UPDATE account_character_snapshots SET projection_epoch='2' WHERE account_id=$1").bind(payer).execute(&db.pool).await?;
                Ownership::Unavailable
            }
            "invalid" => {
                sqlx::query(
                    "UPDATE account_character_snapshots SET invalid=true WHERE account_id=$1",
                )
                .bind(payer)
                .execute(&db.pool)
                .await?;
                Ownership::Unavailable
            }
            "unavailable" => {
                candidate.projection.reader = lcfa::Projection::new(
                    db.pool.clone(),
                    lcfa::Settings::default(),
                    Arc::new(overview::Accounts(db.pool.clone())),
                );
                Ownership::Unavailable
            }
            "storage" => {
                sqlx::query(
                    "ALTER TABLE account_characters RENAME TO unavailable_account_characters",
                )
                .execute(&db.pool)
                .await?;
                Ownership::Unavailable
            }
            _ => unreachable!(),
        };
        assert_eq!(
            candidate.ownership(payer, character).await,
            expected,
            "{case}"
        );
        let expected_status = if expected == Ownership::NotOwned {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        let candidate = make_service(candidate);
        let quotes: Value = sqlx::query_scalar("SELECT coalesce(jsonb_agg(to_jsonb(q) ORDER BY id),'[]'::jsonb) FROM coin_purchase_quotes q")
            .fetch_one(&db.pool).await?;
        let orders = db
            .count("SELECT count(*) FROM coin_purchase_orders")
            .await?;
        let intents = db.count("SELECT count(*) FROM payment_intents").await?;
        assert_eq!(
            get(
                db.app(&candidate),
                &format!("{API}/catalogue?character_id={character}"),
                &token
            )
            .await
            .0,
            expected_status,
            "{case} catalogue"
        );
        assert_eq!(
            post(
                db.app(&candidate),
                &token,
                order_body(Uuid::now_v7(), &quote, Some(character))
            )
            .await
            .0,
            expected_status,
            "{case} order"
        );
        assert_eq!(
            sqlx::query_scalar::<_, Value>("SELECT coalesce(jsonb_agg(to_jsonb(q) ORDER BY id),'[]'::jsonb) FROM coin_purchase_quotes q")
                .fetch_one(&db.pool).await?,
            quotes,
            "{case}"
        );
        assert_eq!(
            db.count("SELECT count(*) FROM coin_purchase_orders")
                .await?,
            orders,
            "{case}"
        );
        assert_eq!(
            db.count("SELECT count(*) FROM payment_intents").await?,
            intents,
            "{case}"
        );
        if case == "storage" {
            sqlx::query("ALTER TABLE unavailable_account_characters RENAME TO account_characters")
                .execute(&db.pool)
                .await?;
        }
        if case == "missing" {
            sqlx::query("UPDATE account_character_snapshots SET account_id=$2 WHERE account_id=$1")
                .bind(missing_account)
                .bind(payer)
                .execute(&db.pool)
                .await?;
        }
        sqlx::query("UPDATE account_character_snapshots SET projection_epoch='1',invalid=false WHERE account_id=$1").bind(payer).execute(&db.pool).await?;
        sqlx::query("UPDATE account_character_feed SET complete_through=extract(epoch FROM statement_timestamp())::bigint,observed_at=extract(epoch FROM statement_timestamp())::bigint").execute(&db.pool).await?;
    }
    let quote_id = Uuid::parse_str(&quote)?;
    let stored_quote = || {
        sqlx::query_scalar::<_, Value>("SELECT to_jsonb(q) FROM coin_purchase_quotes q WHERE id=$1")
            .bind(quote_id)
            .fetch_one(&db.pool)
    };
    let original_quote = stored_quote().await?;
    let mut blocker = db.pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    sqlx::query("SELECT id FROM coin_purchase_quotes WHERE id=$1 FOR UPDATE")
        .bind(quote_id)
        .fetch_one(&mut *blocker)
        .await?;
    let request = request(
        "POST",
        &format!("{API}/orders"),
        Some(&token),
        Body::from(order_body(Uuid::now_v7(), &quote, Some(mine))),
    );
    let pending = tokio::spawn(send(db.app(&service), request));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(&db.pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await??;
    sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR UPDATE")
        .fetch_one(&mut *blocker)
        .await?;
    sqlx::query("UPDATE account_character_snapshots SET invalid=true WHERE account_id=$1")
        .bind(payer)
        .execute(&mut *blocker)
        .await?;
    blocker.commit().await?;
    assert_eq!(pending.await?.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_orders")
            .await?,
        0
    );
    assert_eq!(db.count("SELECT count(*) FROM payment_intents").await?, 0);
    assert_eq!(stored_quote().await?, original_quote);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_quotes")
            .await?,
        1
    );
    sqlx::query("UPDATE account_character_snapshots SET invalid=false WHERE account_id=$1")
        .bind(payer)
        .execute(&db.pool)
        .await?;

    let transfer = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO character_commands
             (id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json)
         VALUES ($1,$1,$1::uuid::text,'TransferCharacterOwnership',$2,$3,
                 jsonb_build_object('character_id',$4::uuid)::text,'{}')",
    ).bind(transfer).bind(payer).bind(foreign_payer).bind(mine)
     .execute(&db.pool).await?;
    assert_eq!(
        post(
            db.app(&service),
            &token,
            order_body(Uuid::now_v7(), &quote, Some(mine))
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(stored_quote().await?, original_quote);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_orders")
            .await?,
        0
    );
    sqlx::query("UPDATE character_commands SET state='TERMINAL',receipt_json=$2 WHERE id=$1")
        .bind(transfer)
        .bind(
            serde_json::json!({
                "contract_version": 1,
                "operation": "PublishCharacterCommandReceiptV1",
                "source_authority": authority,
                "command": "TransferCharacterOwnership",
                "operation_id": transfer,
                "outcome": "REJECTED",
                "result_code": "CHAR_CMD_OWNER_MISMATCH",
                "recovery_generation": "1",
                "decided_at": time::OffsetDateTime::now_utc().unix_timestamp().to_string(),
            })
            .to_string(),
        )
        .execute(&db.pool)
        .await?;

    assert_eq!(
        post(
            db.app(&service),
            &token,
            order_body(Uuid::now_v7(), &quote, Some(mine))
        )
        .await
        .0,
        StatusCode::OK
    );
    // LCFA can still report the seller while Game is processing a transfer.
    let (_, response) = get(
        db.app(&service),
        &format!("{API}/catalogue?character_id={mine}"),
        &token,
    )
    .await;
    let stale_quote = json(&response)["packages"][0]["quote_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let transfer = Uuid::now_v7();
    sqlx::query("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json) VALUES($1,$1,'sale','TransferCharacterOwnership',$2,$3,jsonb_build_object('character_id',$4::uuid)::text,'{}')")
        .bind(transfer).bind(payer).bind(foreign_payer).bind(mine).execute(&db.pool).await?;
    assert_eq!(host.ownership(payer, mine).await, Ownership::Owned);
    let request_id = Uuid::now_v7();
    let order = || order_body(request_id, &stale_quote, Some(mine));
    let stale_quote_id = Uuid::parse_str(&stale_quote)?;
    let read_stale_quote = || {
        sqlx::query_scalar::<_, Value>("SELECT to_jsonb(q) FROM coin_purchase_quotes q WHERE id=$1")
            .bind(stale_quote_id)
            .fetch_one(&db.pool)
    };
    let unconsumed = read_stale_quote().await?;
    assert_eq!(
        post(db.app(&service), &token, order()).await.0,
        StatusCode::SERVICE_UNAVAILABLE,
        "pending transfer must defer order creation"
    );
    assert_eq!(read_stale_quote().await?, unconsumed);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_orders")
            .await?,
        1
    );
    assert_eq!(db.count("SELECT count(*) FROM payment_intents").await?, 1);

    // Committing the transfer rejects the seller even before LCFA catches up.
    let receipt = serde_json::json!({
        "character_id": mine,
        "from_account_id": payer,
        "to_account_id": foreign_payer,
        "outcome": "COMMITTED",
        "projection_epoch": "1",
        "character_revision": "2",
        "from_projection_revision": "2",
        "to_projection_revision": "3",
        "recovery_generation": "1"
    });
    sqlx::query("UPDATE character_commands SET state='TERMINAL', receipt_json=$2 WHERE id=$1")
        .bind(transfer)
        .bind(receipt.to_string())
        .execute(&db.pool)
        .await?;
    assert_eq!(host.ownership(payer, mine).await, Ownership::Owned);
    let quotes = db
        .count("SELECT count(*) FROM coin_purchase_quotes")
        .await?;
    assert_eq!(
        get(
            db.app(&service),
            &format!("{API}/catalogue?character_id={mine}"),
            &token,
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_quotes")
            .await?,
        quotes
    );
    assert_eq!(
        post(db.app(&service), &token, order()).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_orders")
            .await?,
        1
    );
    assert_eq!(db.count("SELECT count(*) FROM payment_intents").await?, 1);
    assert_eq!(read_stale_quote().await?, unconsumed);

    let buyer_token = db.token(foreign_payer).await?;
    sqlx::query(
        "UPDATE account_characters SET account_id=$2 WHERE account_id=$1 AND character_id=$3",
    )
    .bind(payer)
    .bind(foreign_payer)
    .bind(mine)
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "UPDATE account_character_snapshots SET projection_revision='2' WHERE account_id=$1",
    )
    .bind(foreign_payer)
    .execute(&db.pool)
    .await?;
    let catalogue = format!("{API}/catalogue?character_id={mine}");
    assert_eq!(host.ownership(foreign_payer, mine).await, Ownership::Owned);
    assert_eq!(
        get(db.app(&service), &catalogue, &buyer_token).await.0,
        StatusCode::FORBIDDEN,
        "buyer snapshot is behind the committed receipt's cut"
    );
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_quotes")
            .await?,
        quotes
    );

    sqlx::query(
        "UPDATE account_character_snapshots SET projection_revision='3' WHERE account_id=$1",
    )
    .bind(foreign_payer)
    .execute(&db.pool)
    .await?;
    let (status, body) = get(db.app(&service), &catalogue, &buyer_token).await;
    assert_eq!(status, StatusCode::OK);
    let body = json(&body);
    let buyer_quote = body["packages"][0]["quote_id"].as_str().unwrap();
    let buyer_order = order_body(request_id, buyer_quote, Some(mine));
    let mut creation = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
        .bind(foreign_payer)
        .fetch_one(&mut *creation)
        .await?;
    // Character creation takes this account lock before asking the same
    // issuer for its fence. Exercise order creation after OAuth authentication.
    let request = CoinOrderRequest::decode(buyer_order.as_bytes()).unwrap();
    assert!(matches!(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            service.create_order(foreign_payer, &request)
        )
        .await?,
        Err(CoinError::Unavailable)
    ));
    creation.rollback().await?;
    assert_eq!(
        post(db.app(&service), &buyer_token, buyer_order).await.0,
        StatusCode::OK
    );
    db.close().await?;
    eprintln!(
        "production_lcfa_ownership_refuses_without_purchase_writes: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn restore_and_character_purchases_serialize_through_commit() -> TestResult {
    use oteryn_characters::{commands, restore};
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
    use std::time::Duration;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let buyer = db.account().await?;
    let seller = db.account().await?;
    let character = Uuid::now_v7();
    let transfer = Uuid::now_v7();
    let authority = "oteryn:character-authority:primary";
    let token = db.token(buyer).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,$2,'1','12',0,$3)")
        .bind(buyer).bind(authority).bind(vec![0_u8; 32]).execute(&db.pool).await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Synthetic','AVAILABLE')")
        .bind(buyer).bind(character).bind(Uuid::now_v7()).execute(&db.pool).await?;
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority=$1,complete_through=extract(epoch FROM statement_timestamp())::bigint,observed_at=extract(epoch FROM statement_timestamp())::bigint")
        .bind(authority).execute(&db.pool).await?;
    sqlx::query("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json) VALUES($1,$1,'sale','TransferCharacterOwnership',$2,$3,$4,'{}')")
        .bind(transfer).bind(seller).bind(buyer)
        .bind(json!({"character_id": character, "expected_from_account_id": seller, "to_account_id": buyer}).to_string())
        .execute(&db.pool).await?;

    let purchase_app = || {
        let host = Host {
            pool: db.pool.clone(),
            oauth: db.config.clone(),
            projection: FencedProjection::new(
                db.pool.clone(),
                lcfa::Settings {
                    enabled: true,
                    environment: oteryn_core::Environment::Testing,
                    source_authority: authority.into(),
                    freshness_seconds: 120,
                    ..lcfa::Settings::default()
                },
            ),
        };
        db.app(&Arc::new(CoinPurchases::new(
            db.pool.clone(),
            CoinSettings {
                enabled: true,
                packages: parse_packages(&packages()).unwrap(),
                origin: ORIGIN.into(),
                environment: "testing".into(),
            },
            provider(),
            Arc::new(host),
        )))
    };
    let restore_app = restore::router(
        restore::Restore::new(
            db.pool.clone(),
            restore::Settings {
                enabled: true,
                source_authority: authority.into(),
                exchange_available: true,
                ..restore::Settings::default()
            },
        ),
        commands::Settings {
            source_authority: authority.into(),
            ..commands::Settings::default()
        },
        Arc::new(IdentityMap::new(vec![
            Binding {
                identity: Identity::spki_sha256([1; 32]),
                group: restore::GROUP.into(),
            },
            Binding {
                identity: Identity::spki_sha256([2; 32]),
                group: commands::GROUP.into(),
            },
        ])?),
    );
    let game_request = |path, raw, peer| {
        let mut request = request("POST", path, None, Body::from(raw));
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(
                Identity::spki_sha256([peer; 32]),
            ));
        request
    };
    let receipt = |generation| {
        let raw =
            include_str!("../../../crates/characters/src/commands/fixtures/transfer-receipt.json")
                .replace(
                    "0192a000-0000-7000-8000-000000000002",
                    &transfer.to_string(),
                )
                .replace(
                    "01934f10-7c04-7001-805b-3b1122334401",
                    &character.to_string(),
                )
                .replace("0190f2a1-3b4c-7d5e-8f60-718293a4b5c6", &seller.to_string())
                .replace("0190f2a1-3b4c-7d5e-8f60-718293a4b5c7", &buyer.to_string())
                .replace(
                    "\"recovery_generation\":\"3\"",
                    &format!("\"recovery_generation\":\"{generation}\""),
                );
        game_request("/internal/v1/game-auth/character-commands/receipt", raw, 2)
    };
    let notice = |event, generation| {
        let raw = include_str!("../../../crates/characters/src/restore/fixtures/notice.json")
            .replace("oteryn-game-eu1", authority)
            .replace("018f2a10-0000-7000-8000-000000000001", &format!("{event}"))
            .replace(
                "\"restored_generation\":\"3\"",
                &format!("\"restored_generation\":\"{generation}\""),
            )
            .replace(
                "\"new_recovery_generation\":\"4\"",
                &format!("\"new_recovery_generation\":\"{}\"", generation + 1),
            );
        game_request(restore::PATH, raw, 1)
    };
    let blocked_by = |blocker| {
        let pool = db.pool.clone();
        tokio::time::timeout(Duration::from_secs(2), async move {
            loop {
                if let Some(pid) = sqlx::query_scalar::<_, i32>(
                    "SELECT pid FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid))",
                )
                .bind(blocker)
                .fetch_optional(&pool)
                .await?
                {
                    return Ok::<_, sqlx::Error>(pid);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    };
    let reopened = |event| {
        sqlx::query_scalar::<_, bool>("SELECT c.state='PENDING' AND c.receipt_json IS NULL AND r.new_receipt_id IS NULL FROM character_commands c JOIN character_restore_reopens r ON r.operation_id=c.id WHERE c.id=$1 AND r.restore_event_id=$2")
            .bind(transfer).bind(event).fetch_one(&db.pool)
    };
    let catalogue = format!("{API}/catalogue?character_id={character}");
    let app = purchase_app();
    assert_eq!(
        restore_app.clone().oneshot(receipt(3)).await?.status(),
        StatusCode::OK
    );
    let (status, body) = get(app.clone(), &catalogue, &token).await;
    assert_eq!(status, StatusCode::OK);
    let quote = json(&body)["packages"][0]["quote_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let request_id = Uuid::now_v7();
    let order = order_body(request_id, &quote, Some(character));
    let quote_state = || {
        sqlx::query_scalar::<_, Value>(
            "SELECT jsonb_agg(to_jsonb(q) ORDER BY id) FROM coin_purchase_quotes q",
        )
        .fetch_one(&db.pool)
    };
    let quotes_before = quote_state().await?;
    let before = db.count("SELECT count(*) FROM payment_intents").await?;

    // Pause the qualified notice after it takes the restore lock, before its
    // UPDATE can publish PENDING. The buyer still sees a committed transfer.
    let mut blocker = db.pool.begin().await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    sqlx::query("SELECT id FROM character_commands WHERE id=$1 FOR NO KEY UPDATE")
        .bind(transfer)
        .fetch_one(&mut *blocker)
        .await?;
    let event = Uuid::now_v7();
    let restoring = tokio::spawn(restore_app.clone().oneshot(notice(event, 3)));
    blocked_by(blocker_pid).await??;
    let quote_status = get(app.clone(), &catalogue, &token).await.0;
    let order_status = post(app.clone(), &token, order.clone()).await.0;
    blocker.commit().await?;
    assert_eq!(restoring.await??.status(), StatusCode::OK);
    assert!(reopened(event).await?);
    assert_eq!(
        (quote_status, order_status),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::SERVICE_UNAVAILABLE
        )
    );
    assert_eq!(
        get(app, &catalogue, &token).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let app = purchase_app();
    assert_eq!(
        post(app.clone(), &token, order.clone()).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(quote_state().await?, quotes_before);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_orders")
            .await?,
        0
    );
    assert_eq!(
        db.count("SELECT count(*) FROM payment_intents").await?,
        before
    );
    let detail = format!("{API}/requests/{request_id}");
    assert_eq!(
        get(app.clone(), &detail, &token).await.0,
        StatusCode::NOT_FOUND
    );

    // Stop each purchase at INSERT, after ownership has already passed.
    sqlx::raw_sql("CREATE FUNCTION pause_purchase_insert() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_advisory_xact_lock(42525); RETURN NEW; END $$;
        CREATE TRIGGER pause_purchase_insert BEFORE INSERT ON coin_purchase_quotes FOR EACH ROW EXECUTE FUNCTION pause_purchase_insert();
        CREATE TRIGGER pause_purchase_insert BEFORE INSERT ON coin_purchase_orders FOR EACH ROW EXECUTE FUNCTION pause_purchase_insert();")
        .execute(&db.pool).await?;
    for generation in [4, 5] {
        assert_eq!(
            restore_app
                .clone()
                .oneshot(receipt(generation))
                .await?
                .status(),
            StatusCode::OK
        );
        let mut pause = db.pool.begin().await?;
        let pause_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *pause)
            .await?;
        sqlx::query("SELECT pg_advisory_xact_lock(42525)")
            .execute(&mut *pause)
            .await?;
        let purchase_request = if generation == 4 {
            request("GET", &catalogue, Some(&token), Body::empty())
        } else {
            request(
                "POST",
                &format!("{API}/orders"),
                Some(&token),
                Body::from(order.clone()),
            )
        };
        let purchasing = tokio::spawn(send(app.clone(), purchase_request));
        let purchase_pid = blocked_by(pause_pid).await??;
        let event = Uuid::now_v7();
        let restoring = tokio::spawn(restore_app.clone().oneshot(notice(event, generation)));
        blocked_by(purchase_pid).await??;
        pause.commit().await?;
        assert_eq!(purchasing.await?.0, StatusCode::OK);
        assert_eq!(restoring.await??.status(), StatusCode::OK);
        assert!(reopened(event).await?);
    }
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_quotes")
            .await?,
        2
    );
    let (status, replay) = post(app.clone(), &token, order).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "an existing order can still be replayed"
    );
    assert_eq!(
        get(app.clone(), &detail, &token).await,
        (StatusCode::OK, replay.clone())
    );
    let (status, catalogue) = get(app, &format!("{API}/catalogue"), &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&catalogue)["recent_orders"][0], json(&replay));
    assert!(
        json(&replay)["checkout_url"]
            .as_str()
            .unwrap()
            .starts_with(ORIGIN)
    );
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_quotes WHERE consumed_at IS NOT NULL")
            .await?,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_orders")
            .await?,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM payment_intents").await?,
        before + 1
    );
    db.close().await
}

#[tokio::test]
async fn lock_order_coin_webhook_prepares_account_before_intent() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open()
        .await?
        .ok_or("PostgreSQL required for lock-order regression")?;
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);
    let (_, intent, _) = awaiting_order(&db, &service, payer, &token).await?;
    let mut writer = db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(payer)
        .execute(&mut *writer)
        .await?;
    let effect = tokio::spawn(async move {
        deliver(
            &service,
            &coin_event(intent, "ordered-paid", EventState::Succeeded),
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND wait_event_type='Lock')")
                .bind(blocker).fetch_one(&db.pool).await?;
            if waiting { return Ok::<_, sqlx::Error>(()); }
            tokio::task::yield_now().await;
        }
    }).await.map_err(|_| "coin webhook did not reach observable account wait within 2 seconds")??;
    sqlx::query("SET LOCAL lock_timeout='250ms'")
        .execute(&mut *writer)
        .await?;
    let intent_lock = sqlx::query("SELECT id FROM payment_intents WHERE id=$1 FOR UPDATE")
        .bind(intent)
        .execute(&mut *writer)
        .await;
    writer.rollback().await?;
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(4), effect)
        .await
        .map_err(|_| "coin webhook did not finish after account release")??;
    db.close().await?;
    assert!(
        intent_lock.is_ok(),
        "coin webhook retained its intent before waiting for the account: {intent_lock:?}"
    );
    outcome?;
    Ok(())
}

/// Round 4 `coin_store.rs:535`: a create that passed eligibility and waits on
/// the payer claim must still see a hold that an insufficient-balance reversal
/// committed meanwhile; it is refused before any order or provider intent.
#[tokio::test]
async fn create_waiting_on_the_payer_claim_sees_a_reversal_hold() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);
    let (_, intent, _) = paid_order(&db, &service, payer).await?;
    let host = Host {
        pool: db.pool.clone(),
        oauth: db.config.clone(),
        projection: lcfa::Projection::new(
            db.pool.clone(),
            lcfa::Settings::default(),
            Arc::new(lcfa::DenyAccounts),
        ),
    };
    host.ledger().reserve(Uuid::now_v7(), payer, 100).await?;
    // The catalogue takes the payer claim too: quote before holding it.
    let quote = quote(db.app(&service), &token).await;
    let request = CoinOrderRequest::decode(order_body(Uuid::now_v7(), &quote, None).as_bytes())
        .ok_or("order body")?;
    let orders_before = db
        .count("SELECT count(*) FROM coin_purchase_orders")
        .await?;
    let intents_before = db.count("SELECT count(*) FROM payment_intents").await?;

    let mut claim = db.pool.begin().await?;
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *claim)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 90105))")
        .bind(payer)
        .execute(&mut *claim)
        .await?;
    let create = tokio::spawn({
        let service = service.clone();
        async move { service.create_order(payer, &request).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            assert!(!create.is_finished(), "create finished without the claim");
            tokio::task::yield_now().await;
        }
    })
    .await?;
    // Eligibility passed; the reversal of unavailable coins commits a hold.
    let refund = coin_event(
        intent,
        &format!("provider:{intent}:refund"),
        EventState::Refunded,
    );
    assert_eq!(deliver(&service, &refund).await?, WebhookOutcome::Applied);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM coin_purchase_holds WHERE account_id=$1"
        )
        .bind(payer)
        .fetch_one(&db.pool)
        .await?,
        1
    );
    claim.commit().await?;

    assert_eq!(create.await?, Err(CoinError::Conflict));
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_orders")
            .await?,
        orders_before
    );
    assert_eq!(
        db.count("SELECT count(*) FROM payment_intents").await?,
        intents_before
    );
    db.close().await
}

#[tokio::test]
async fn historical_fenced_native_refund_clears_only_matching_closure_obligation() -> TestResult {
    use oteryn_identity::termination::Error;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?.ok_or("PostgreSQL is required")?;
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);
    let (order, intent, _) = awaiting_order(&db, &service, payer, &token).await?;
    sqlx::query("UPDATE coin_purchase_orders SET state='processing',checkout_url=NULL,review_required=true WHERE id=$1")
        .bind(order).execute(&db.pool).await?;
    let mark_legacy_success = || async {
        sqlx::query("UPDATE payment_intents SET state='succeeded' WHERE id=$1")
            .bind(intent)
            .execute(&db.pool)
            .await
    };
    mark_legacy_success().await?;
    assert!(matches!(
        crate::account_lifecycle_http::request_test_termination(&db.pool, payer).await?,
        Err(Error::UnknownState)
    ));

    let refund = coin_event(intent, "historical-refund", EventState::Refunded);
    assert_eq!(deliver(&service, &refund).await?, WebhookOutcome::Applied);
    assert_eq!(top_ups(&db, payer).await, 0);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_reversals WHERE outcome='fenced'")
            .await?,
        1
    );
    // Recreate the historical intent state left by the old refund writer.
    mark_legacy_success().await?;
    crate::account_lifecycle_http::request_test_termination(&db.pool, payer).await??;
    db.close().await
}

#[tokio::test]
async fn finalized_closure_read_survives_a_chargeback_waiting_on_the_account() -> TestResult {
    use ed25519_dalek::{Signer, SigningKey};
    use oteryn_identity::termination::{
        Config as TerminationConfig, Terminations, WorkerResult,
        game_closure::{Intent, Projection, Receipt, Watermark, runtime},
    };
    const AUTHORITY: &str = "oteryn:character-authority:primary";
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?.ok_or("PostgreSQL is required")?;
    let payer = db.account().await?;
    let purchases = db.service(vec![]);
    let (order, payment, _) = paid_order(&db, &purchases, payer).await?;
    let host = Host {
        pool: db.pool.clone(),
        oauth: db.config.clone(),
        projection: lcfa::Projection::new(
            db.pool.clone(),
            lcfa::Settings::default(),
            Arc::new(lcfa::DenyAccounts),
        ),
    };
    let reservation = Uuid::now_v7();
    host.ledger().reserve(reservation, payer, 500).await?;
    host.ledger()
        .capture(Uuid::now_v7(), payer, reservation)
        .await?;
    assert_eq!(wallet_of(&purchases, payer).await.total_coins, 0);

    let key = SigningKey::from_bytes(&[0x42; 32]);
    let boundary = runtime::Config::load(|name| match name {
        "PORTAL_ACCOUNT_CLOSURE_ENABLED" => Some("true".into()),
        "PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION" => Some("3".into()),
        "OTERYN_LCFA_SOURCE_AUTHORITY" => Some(AUTHORITY.into()),
        "PORTAL_ACCOUNT_CLOSURE_PUBLIC_KEY_HEX" => Some(
            key.verifying_key()
                .to_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        ),
        _ => None,
    })?
    .boundary(
        Arc::new(crate::account_lifecycle_http::TerminationBoundary),
        true,
    )?
    .ok_or("closure boundary disabled")?;
    let terminations = Terminations::new(
        db.pool.clone(),
        TerminationConfig {
            enabled: true,
            ..Default::default()
        },
        boundary.clone(),
    )?;
    let password = "Closure race fixture password";
    let actor =
        crate::account_lifecycle_http::test_termination_actor(&db.pool, payer, password).await?;
    let termination = terminations
        .request(payer, &actor, password, "TERMINATE")
        .await?;
    sqlx::query("UPDATE account_terminations SET created_at=now()-interval '15 days',scheduled_for=now()-interval '1 day' WHERE id=$1")
        .bind(termination.id).execute(&db.pool).await?;
    assert_eq!(terminations.run_worker(100).await?.blocked, 1);
    let intent: Vec<u8> = sqlx::query_scalar("SELECT intent FROM plat3_closure_commands WHERE termination_id=$1 AND command='CloseAccount'")
        .bind(termination.id).fetch_one(&db.pool).await?;
    let intent = Intent::parse(&intent)?;

    let vectors: Value = serde_json::from_str(include_str!(
        "../../../crates/identity/src/termination/fixtures/closure.json"
    ))?;
    let fixture = |name: &str| {
        vectors["vectors"]
            .as_array()
            .and_then(|entries| entries.iter().find(|entry| entry["name"] == name))
            .and_then(|entry| entry["wire"].as_str())
            .map(str::as_bytes)
            .ok_or("missing closure fixture")
    };
    let mut receipt = Receipt::parse(fixture("closed_receipt")?)?;
    receipt.operation_id.clone_from(&intent.operation_id);
    receipt.decided_at.clone_from(&intent.issued_at_source);
    receipt
        .recovery_generation
        .clone_from(&intent.expected_recovery_generation);
    let result = receipt
        .result_data
        .as_mut()
        .ok_or("missing closure result")?;
    result.account_id.clone_from(&intent.account_id);
    result.termination_id.clone_from(&intent.termination_id);
    result
        .lifecycle_generation
        .clone_from(&intent.lifecycle_generation);
    let serialized = serde_json::to_string(result)?;
    let mut proof = serialized
        .split_once(",\"proof_sha256\":")
        .ok_or("missing proof hash")?
        .0
        .to_owned();
    proof.push('}');
    result.proof_sha256 = hex::encode(Sha256::digest(proof.as_bytes()));
    let proof_hash = result.proof_sha256.clone();
    let raw = serde_json::to_vec(&receipt)?;
    boundary
        .ingest_receipt(&db.pool, &raw, &key.sign(&raw).to_bytes())
        .await?;
    let mut projection = Projection::parse(fixture("closure_projection")?)?;
    projection.account_id.clone_from(&intent.account_id);
    projection
        .source_observed_at
        .clone_from(&intent.issued_at_source);
    let record = projection
        .closures
        .first_mut()
        .ok_or("missing closure projection record")?;
    record.termination_id.clone_from(&intent.termination_id);
    record.operation_id.clone_from(&intent.operation_id);
    record
        .lifecycle_generation
        .clone_from(&intent.lifecycle_generation);
    record.receipt_digest = hex::encode(Sha256::digest(&raw));
    record.proof_sha256 = proof_hash;
    let raw = serde_json::to_vec(&projection)?;
    boundary
        .ingest_projection(&db.pool, &raw, &key.sign(&raw).to_bytes())
        .await?;
    let now: i64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
        .fetch_one(&db.pool)
        .await?;
    let raw = serde_json::to_vec(&Watermark {
        contract_version: 2,
        operation: "PublishProjectionWatermarkV1".into(),
        source_authority: AUTHORITY.into(),
        family: "account_closure".into(),
        projection_epoch: "3".into(),
        complete_through: now.to_string(),
        observed_at: now.to_string(),
    })?;
    boundary
        .ingest_watermark(&db.pool, &raw, &key.sign(&raw).to_bytes())
        .await?;
    sqlx::query("UPDATE account_character_feed SET highest_epoch='3',watermark_epoch='3',source_authority=$1,complete_through=$2,observed_at=$2 WHERE id=1")
        .bind(AUTHORITY).bind(now).execute(&db.pool).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,$2,'3','12',$3,$4)")
        .bind(payer).bind(AUTHORITY).bind(now).bind(Sha256::digest(b"empty test portfolio").to_vec()).execute(&db.pool).await?;

    // Pause the real closure transaction just before commit, with the account
    // row still locked. Observe the real webhook waiting on that transaction.
    sqlx::raw_sql("CREATE FUNCTION test_pause_finalization() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_advisory_xact_lock(hashtextextended(current_schema(),691782004)); RETURN NEW; END $$;
        CREATE TRIGGER test_pause_finalization BEFORE INSERT ON account_termination_events
        FOR EACH ROW WHEN (NEW.kind='finalized') EXECUTE FUNCTION test_pause_finalization()")
        .execute(&db.pool).await?;
    let mut barrier = db.pool.begin().await?;
    let controller: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *barrier)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended(current_schema(),691782004))")
        .execute(&mut *barrier)
        .await?;
    let closure = tokio::spawn(async move { terminations.run_worker(100).await });
    let mut wait_for = async |blocker: i32| -> Result<i32, Box<dyn std::error::Error>> {
        Ok(tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                sqlx::query("SELECT pg_stat_clear_snapshot()").execute(&mut *barrier).await?;
                let blocked: Option<i32> = sqlx::query_scalar("SELECT pid FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) LIMIT 1")
                    .bind(blocker).fetch_optional(&mut *barrier).await?;
                if let Some(pid) = blocked {
                    return Ok::<_, sqlx::Error>(pid);
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }).await??)
    };
    let closure_backend = wait_for(controller).await?;
    let chargeback = coin_event(
        payment,
        "chargeback-after-finalization",
        EventState::Chargeback,
    );
    let webhook = tokio::spawn(async move { deliver(&purchases, &chargeback).await });
    assert_ne!(wait_for(closure_backend).await?, closure_backend);
    barrier.commit().await?;
    assert_eq!(
        closure.await??,
        WorkerResult {
            finalized: 1,
            blocked: 0
        }
    );
    assert_eq!(webhook.await??, WebhookOutcome::Applied);
    let debt: i64 = sqlx::query_scalar(
        "SELECT owed FROM coin_outstanding_debts WHERE account_id=$1 AND order_id=$2",
    )
    .bind(payer)
    .bind(order)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(debt, 500);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_holds").await?,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM payment_events WHERE state='chargeback'")
            .await?,
        1
    );
    assert_eq!(audits(&db, "coin_purchase.reversal_recorded").await, 1);
    assert_eq!(db.count("SELECT count(*) FROM account_terminations t JOIN accounts a ON a.id=t.account_id WHERE a.status='closed' AND t.finalized_at IS NOT NULL").await?, 1);
    let request = format!(
        r#"{{"contract_version":2,"operation":"ReadAccountClosureLifecycleV1","source_authority":"{AUTHORITY}","account_id":"{payer}","termination_id":"{}","recovery_generation":"3","audience":"OTERYN_PLATFORM_CHARACTER_AUTHORITY"}}"#,
        termination.id,
    );
    let observation: Value = serde_json::from_slice(
        &boundary
            .read_lifecycle(&db.pool, request.as_bytes())
            .await?,
    )?;
    assert_eq!(observation["phase"], "FINALIZE");
    assert_eq!(observation["financial_obligations_clear"], true);
    db.close().await
}

#[tokio::test]
async fn expired_sandbox_order_releases_capacity_and_fences_late_events() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let payer = db.account().await?;
    let service = db.service(vec![]);
    let token = db.token(payer).await?;
    let (_, intent, expired_request) = awaiting_order(&db, &service, payer, &token).await?;
    let spare = quote(db.app(&service), &token).await;

    // Fill the order cap with processing rows that expiry must never reclaim.
    sqlx::query(
        "INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at,consumed_at,created_at)
         SELECT uuidv7(),payer_account_id,package_id,coins,minor_units,currency,exponent,environment,now()-interval '1 minute',now(),now()-interval '2 hours'
         FROM coin_purchase_quotes CROSS JOIN generate_series(1,99) WHERE consumed_at IS NOT NULL",
    )
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,environment,payment_intent_id,state,code)
         SELECT uuidv7(),q.payer_account_id,uuidv7(),q.id,q.package_id,q.coins,q.minor_units,q.currency,q.exponent,q.environment,uuidv7(),'processing','COIN_ORDER_REVIEW_REQUIRED'
         FROM coin_purchase_quotes q WHERE q.consumed_at IS NOT NULL
         AND NOT EXISTS (SELECT 1 FROM coin_purchase_orders o WHERE o.quote_id=q.id)",
    )
    .execute(&db.pool)
    .await?;
    let original = service.order(payer, expired_request).await?;
    sqlx::query("UPDATE coin_purchase_quotes SET expires_at=now()-interval '1 second' WHERE id=$1")
        .bind(original.quote_id)
        .execute(&db.pool)
        .await?;
    let expiry =
        oteryn_payments::order_expiry::OrderExpiry::configured(db.pool.clone(), |key| match key {
            "PORTAL_COIN_PURCHASES_ENABLED" => Some("true".into()),
            "OTERYN_ENV" => Some("testing".into()),
            "OTERYN_PUBLIC_ORIGIN" => Some(ORIGIN.into()),
            _ => None,
        })
        .ok_or("expiry fixture disabled")?;
    assert_eq!(expiry.run().await?, 0);
    assert_eq!(
        post(
            db.app(&service),
            &token,
            order_body(Uuid::now_v7(), &spare, None)
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(service.order(payer, expired_request).await?, original);
    sqlx::query("UPDATE coin_purchase_orders SET created_at=now()-interval '24 hours' WHERE id=$1")
        .bind(original.order_id)
        .execute(&db.pool)
        .await?;
    assert_eq!(expiry.run().await?, 1);
    assert_eq!(
        post(
            db.app(&service),
            &token,
            order_body(Uuid::now_v7(), &spare, None)
        )
        .await
        .0,
        StatusCode::OK
    );
    let expired = service.order(payer, expired_request).await?;
    assert_eq!(expired.state, OrderState::Failed);
    assert!(expired.checkout_url.is_none());
    assert!(expired.revision > original.revision);

    for (id, state) in [
        ("late-paid", EventState::Succeeded),
        ("second-late-paid", EventState::Succeeded),
        ("late-refund", EventState::Refunded),
    ] {
        let event = coin_event(intent, id, state);
        assert_eq!(deliver(&service, &event).await?, WebhookOutcome::Applied);
        assert_eq!(deliver(&service, &event).await?, WebhookOutcome::Replay);
    }
    assert_eq!(service.order(payer, expired_request).await?, expired);
    assert_eq!(top_ups(&db, payer).await, 0);
    assert_eq!(db.count("SELECT count(*) FROM invoices").await?, 0);
    assert_eq!(
        db.count(
            "SELECT count(*) FROM audit_log WHERE action='coin_purchase.expired_event_fenced'"
        )
        .await?,
        3
    );

    // The replacement checkout expires independently of the quote issuance window.
    sqlx::query("UPDATE coin_purchase_quotes SET expires_at=now()-interval '1 second', created_at=now()-interval '2 hours'")
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE coin_purchase_orders SET created_at=now()-interval '24 hours' WHERE state='awaiting_payment'")
        .execute(&db.pool).await?;
    assert_eq!(expiry.run().await?, 1);
    assert_ne!(quote(db.app(&service), &token).await, spare);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_orders WHERE state='processing'")
            .await?,
        99
    );
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_orders WHERE state='awaiting_payment'")
            .await?,
        0
    );
    db.close().await
}

#[tokio::test]
async fn payer_reconciles_verified_payment_once_when_eligible() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let other = db.token(db.account().await?).await?;
    let service = db.service(vec![]);
    let app = db.app(&service);
    let (_, intent, request_id) = awaiting_order(&db, &service, payer, &token).await?;
    let path = format!("{API}/requests/{request_id}/reconcile");
    let submit = |app: Router, token: Option<&str>| {
        app.oneshot(request("POST", &path, token, Body::empty()))
    };
    assert_eq!(
        submit(
            coin_http::router(db.pool.clone(), None),
            Some(token.as_str())
        )
        .await?
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        submit(app.clone(), None).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        submit(app.clone(), Some(other.as_str())).await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            app.clone(),
            request(
                "POST",
                &format!("{API}/requests/invalid/reconcile"),
                Some(&token),
                Body::empty()
            ),
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        submit(app.clone(), Some(token.as_str())).await?.status(),
        StatusCode::CONFLICT
    );

    sqlx::query(
        "UPDATE accounts SET email_change_blocked_until=now()+interval '1 day' WHERE id=$1",
    )
    .bind(payer)
    .execute(&db.pool)
    .await?;
    let event = coin_event(intent, "held-paid", EventState::Succeeded);
    assert_eq!(deliver(&service, &event).await?, WebhookOutcome::Applied);
    assert_eq!(
        submit(app.clone(), Some(token.as_str())).await?.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(top_ups(&db, payer).await, 0);

    sqlx::query("UPDATE accounts SET email_change_blocked_until=DEFAULT WHERE id=$1")
        .bind(payer)
        .execute(&db.pool)
        .await?;
    let (left, right) = tokio::join!(
        submit(app.clone(), Some(token.as_str())),
        submit(app.clone(), Some(token.as_str())),
    );
    for response in [left, right] {
        let response = response?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 65536).await?;
        let order = json(&body);
        assert_eq!(order["state"], "paid");
        assert_eq!(order["review_required"], false);
        assert!(order["receipt_id"].is_string());
    }
    assert_eq!(deliver(&service, &event).await?, WebhookOutcome::Replay);
    assert!(matches!(
        deliver(
            &service,
            &coin_event(intent, "second-paid", EventState::Succeeded)
        )
        .await,
        Err(PaymentError::IllegalTransition)
    ));
    assert_eq!(top_ups(&db, payer).await, 1);
    let order = service.order(payer, request_id).await?;
    let invoice: Uuid = sqlx::query_scalar("SELECT id FROM invoices WHERE intent_id=$1")
        .bind(intent)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(order.receipt_id, Some(invoice));
    assert_eq!(db.count("SELECT count(*) FROM invoices").await?, 1);
    assert_eq!(
        db.count("SELECT count(*) FROM audit_log WHERE action='coin_purchase.payment_reconciled'")
            .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM wallet_operations WHERE account_id=$1 AND kind='top_up'"
        )
        .bind(payer)
        .fetch_one(&db.pool)
        .await?,
        intent
    );
    db.close().await
}

/// The pinned Game contract (`fixtures/game-coin-purchase-v1/SOURCE.md`).
const GAME_COIN_PURCHASE_V1: &str =
    include_str!("fixtures/game-coin-purchase-v1/OTERYN_COIN_PURCHASE_V1.md");

/// The backticked names in the first sentence of the contract paragraph that
/// starts with `prefix` (a *Types* bullet or the `States:` line).
fn contract_names(prefix: &str) -> std::collections::BTreeSet<String> {
    let mut lines = GAME_COIN_PURCHASE_V1.lines();
    let first = lines
        .find(|line| line.starts_with(prefix))
        .unwrap_or_else(|| panic!("contract has no {prefix}"));
    let mut text = first[prefix.len()..].to_owned();
    for line in lines.take_while(|line| !line.trim().is_empty() && !line.starts_with("- ")) {
        text.push(' ');
        text.push_str(line.trim());
    }
    let sentence = text.split(". ").next().unwrap_or_default();
    sentence
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}
fn member_names(value: &Value) -> std::collections::BTreeSet<String> {
    value.as_object().unwrap().keys().cloned().collect()
}

#[tokio::test]
async fn coin_purchase_delivery_matches_game_contract() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let price = contract_names("- Price:");
    let package = contract_names("- CoinPackage:");
    let catalogue_members = contract_names("- CoinCatalogue:");
    let balance_members = contract_names("- CoinBalance:");
    let order_members = contract_names("- CoinOrder:");
    let states = contract_names("States:");
    assert_eq!(states.len(), 6);
    let checkout = GAME_COIN_PURCHASE_V1
        .split('`')
        .find(|token| token.contains("coin-checkout"))
        .ok_or("contract has no checkout path")?;
    // The serialized wire types, without PostgreSQL.
    for state in &states {
        assert_eq!(
            OrderState::parse(state).map(OrderState::as_str),
            Some(state.as_str())
        );
    }
    let wire_price = oteryn_payments::coin::Price {
        minor_units: 499,
        currency: "EUR".into(),
        exponent: 2,
    };
    let wire_order = oteryn_payments::coin::CoinOrder {
        version: 1,
        order_id: Uuid::now_v7(),
        request_id: Uuid::now_v7(),
        revision: 1,
        package_id: Uuid::now_v7(),
        quote_id: Uuid::now_v7(),
        character_id: None,
        coins: 500,
        price: wire_price.clone(),
        sandbox: true,
        state: OrderState::AwaitingPayment,
        checkout_url: None,
        receipt_id: None,
        review_required: false,
        code: OrderState::AwaitingPayment.code().into(),
    };
    let wire_catalogue = oteryn_payments::coin::CoinCatalogue {
        version: 1,
        sandbox: true,
        character_id: None,
        packages: vec![oteryn_payments::coin::CoinPackage {
            id: Uuid::now_v7(),
            quote_id: Uuid::now_v7(),
            title: "500 coins".into(),
            coins: 500,
            price: wire_price.clone(),
            valid_for_seconds: 120,
        }],
        recent_orders: vec![wire_order.clone()],
    };
    let wire_balance = CoinBalance {
        version: 1,
        revision: 1,
        total_coins: 0,
        available_coins: 0,
        transferable_coins: 0,
        review_required: false,
    };
    let catalogue = serde_json::to_value(&wire_catalogue)?;
    assert_eq!(member_names(&catalogue), catalogue_members);
    assert_eq!(member_names(&catalogue["packages"][0]), package);
    assert_eq!(member_names(&catalogue["recent_orders"][0]), order_members);
    assert_eq!(member_names(&serde_json::to_value(&wire_price)?), price);
    assert_eq!(
        member_names(&serde_json::to_value(wire_balance)?),
        balance_members
    );

    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let payer = db.account().await?;
    let token = db.token(payer).await?;
    let service = db.service(vec![]);

    let (status, body) = get(db.app(&service), &format!("{API}/balance"), &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(member_names(&json(&body)), balance_members);
    let (status, body) = get(db.app(&service), &format!("{API}/catalogue"), &token).await;
    assert_eq!(status, StatusCode::OK);
    let catalogue = json(&body);
    assert_eq!(member_names(&catalogue), catalogue_members);
    assert_eq!(member_names(&catalogue["packages"][0]), package);
    assert_eq!(member_names(&catalogue["packages"][0]["price"]), price);
    let quoted = catalogue["packages"][0]["quote_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // The order Game's client receives, and its identical replay.
    let request_id = Uuid::now_v7();
    let (status, created) = post(
        db.app(&service),
        &token,
        order_body(request_id, &quoted, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let order = json(&created);
    assert_eq!(member_names(&order), order_members);
    assert_eq!(member_names(&order["price"]), price);
    let order_id = order["order_id"].as_str().unwrap().to_owned();
    assert!(states.contains(order["state"].as_str().unwrap()));
    assert_eq!(
        order["checkout_url"],
        format!("{ORIGIN}{}", checkout.replace("{order_id}", &order_id))
    );
    let code = order["code"].as_str().unwrap();
    assert!((1..=96).contains(&code.len()));
    let (status, replayed) = post(
        db.app(&service),
        &token,
        order_body(request_id, &quoted, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replayed, created);
    // On the native listener the hosted page is on the origin the client calls.
    const NATIVE: &str = "https://login.example.test";
    let native = || {
        db.app(&service)
            .layer(axum::Extension(oteryn_web::staff_host::NativeOrigin(
                NATIVE.into(),
            )))
    };
    let mut on_native = json(&created);
    on_native["checkout_url"] =
        format!("{NATIVE}{}", checkout.replace("{order_id}", &order_id)).into();
    let (status, replayed) = post(native(), &token, order_body(request_id, &quoted, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&replayed), on_native);
    let (status, body) = get(native(), &format!("{API}/requests/{request_id}"), &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body), on_native);
    let (status, body) = get(native(), &format!("{API}/orders"), &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)[0], on_native);
    let (status, body) = get(
        db.app(&service),
        &format!("{API}/requests/{request_id}"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body), order);
    let changed = quote(db.app(&service), &token).await;
    let (status, _) = post(
        db.app(&service),
        &token,
        order_body(request_id, &changed, None),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        db.count("SELECT count(*) FROM coin_purchase_orders")
            .await?,
        1
    );

    // Payment credits once; redelivery and request replays credit nothing.
    let order_id = Uuid::parse_str(&order_id)?;
    assert_eq!(
        service.sandbox_complete(payer, order_id, true).await?.state,
        OrderState::Paid
    );
    assert_eq!(top_ups(&db, payer).await, 1);
    let intent: Uuid =
        sqlx::query_scalar("SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1")
            .bind(order_id)
            .fetch_one(&db.pool)
            .await?;
    let paid = coin_event(
        intent,
        &format!("coin-checkout:{intent}:paid"),
        EventState::Succeeded,
    );
    assert_eq!(deliver(&service, &paid).await?, WebhookOutcome::Replay);
    let (status, body) = post(
        db.app(&service),
        &token,
        order_body(request_id, &quoted, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let replay = json(&body);
    assert_eq!(member_names(&replay), order_members);
    assert_eq!(replay["order_id"], order_id.to_string());
    assert_eq!(replay["state"], "paid");
    assert!(states.contains("paid"));
    assert_eq!(top_ups(&db, payer).await, 1);
    assert_eq!(wallet_of(&service, payer).await.total_coins, 500);

    // Reversal refusals change nothing (Platform's codes; the contract names none).
    let refund = coin_event(
        intent,
        &format!("provider:{intent}:refund"),
        EventState::Refunded,
    );
    let mut amount = refund.clone();
    amount.amount.minor_units = 498;
    assert!(matches!(
        deliver(&service, &amount).await,
        Err(PaymentError::InvalidInput)
    ));
    let raw = serde_json::to_vec(&refund)?;
    assert!(matches!(
        service.webhook(&raw, &[0; 32]).await,
        Err(PaymentError::BadSignature)
    ));
    let unknown = coin_event(Uuid::now_v7(), "provider:unknown", EventState::Refunded);
    assert!(matches!(
        deliver(&service, &unknown).await,
        Err(PaymentError::NotFound)
    ));
    let pending = coin_event(intent, "provider:pending", EventState::Pending);
    assert!(matches!(
        deliver(&service, &pending).await,
        Err(PaymentError::IllegalTransition)
    ));
    assert_eq!(reversal_debits(&db, payer).await, 0);
    assert_eq!(wallet_of(&service, payer).await.total_coins, 500);

    // A full refund reverses once; its redelivery is a replay.
    assert_eq!(deliver(&service, &refund).await?, WebhookOutcome::Applied);
    assert_eq!(deliver(&service, &refund).await?, WebhookOutcome::Replay);
    let (status, body) = get(
        db.app(&service),
        &format!("{API}/requests/{request_id}"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let refunded = json(&body);
    assert_eq!(member_names(&refunded), order_members);
    assert_eq!(refunded["state"], "refunded");
    assert!(states.contains("refunded"));
    assert_eq!(refunded["code"], "COIN_ORDER_REFUNDED");
    assert_eq!(reversal_debits(&db, payer).await, 1);
    assert_eq!(top_ups(&db, payer).await, 1);
    assert_eq!(wallet_of(&service, payer).await.total_coins, 0);
    db.close().await
}
