#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! PostgreSQL tests of the Store purchase route as `Routes::configured` mounts
//! it, with the production account and Wallet adapters, through the internal
//! listener adapter. Answers are compared with `docs/contracts/fixtures/store-wire-v1/`.
use super::*;
use axum::http::{StatusCode, header};
use oteryn_internal_api::guard::VerifiedClient;
use oteryn_store::catalog::{
    AccountState as CatalogState, Action, Catalog, CatalogAccess, CatalogFlags, CatalogStore,
};
use oteryn_wallet::{
    AccountState as WalletState, AccountStateReader, AdjustmentAudit, AuditHook, Ledger,
    TransferBlockCheck, TransferPermission, WalletFlags,
};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, postgres::PgPoolOptions};
use uuid::Uuid;

const ACCOUNT: &str = "0192b6a0-4c00-7000-8000-000000000101";
const MODERATOR: &str = "0192b6a0-4c00-7000-8000-000000000102";
const STORE: &str = "store.oteryn.internal";
const PREMIUM: &str = "premium.oteryn.internal";
const STRANGER: &str = "stranger.oteryn.internal";
const SOURCE: &str = "oteryn-game/store-consumer";
const PURCHASE: &str = oteryn_store::purchase::http::PURCHASE_PATH;
const BALANCE: &str = oteryn_store::purchase::http::BALANCE_PATH;
const PRICE_LIST: &str =
    include_str!("../../../../docs/contracts/fixtures/store-price-list-v1/price-list.valid.json");

fn values() -> Values {
    [
        ("OTERYN_ENV", "testing"),
        ("APP_ENV", "testing"),
        ("PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED", "true"),
        ("PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED", "true"),
        ("PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY", SOURCE),
        (
            "PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS",
            r#"["ITEM"]"#,
        ),
        (
            "PRODUCTS_ENTITLEMENTS_STORE_PURCHASES_PER_ACCOUNT_PER_MINUTE",
            "60",
        ),
        (STORE_IDENTITY, STORE),
        (PREMIUM_IDENTITY, PREMIUM),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect()
}

#[tokio::test]
async fn staff_store_refunds_need_the_exchange_that_the_game_routes_mount() {
    let pool = oteryn_db::lazy_pool("postgres://unused@127.0.0.1:1/unused").unwrap();
    let with = |key: &str, value: Option<&str>| {
        let mut values = values();
        match value {
            Some(value) => values.insert(key.into(), value.into()),
            None => values.remove(key),
        };
        values
    };
    let delivery = "PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED";
    let purchase = "PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED";
    let (testing, production) = (Environment::Testing, Environment::Production);
    for (name, values, environment, listener, available) in [
        ("complete", values(), testing, true, true),
        (
            "sale off",
            with(purchase, Some("false")),
            testing,
            true,
            true,
        ),
        ("no listener", values(), testing, false, false),
        ("production", values(), production, true, false),
        ("delivery off", with(delivery, None), testing, true, false),
        (
            "no Store peer",
            with(STORE_IDENTITY, None),
            testing,
            true,
            false,
        ),
        // Valid variables whose route is still unavailable.
        (
            "opaque Store peer",
            with(STORE_IDENTITY, Some("oteryn:store")),
            testing,
            true,
            false,
        ),
        (
            "shared identity",
            with(PREMIUM_IDENTITY, Some(STORE)),
            testing,
            true,
            false,
        ),
    ] {
        let settings = Configuration::new(values)
            .unwrap()
            .staff_store_settings(environment, listener);
        assert_eq!(
            delivery::Delivery::new(pool.clone(), settings).enabled(),
            available,
            "{name}"
        );
    }
}

#[tokio::test]
async fn db_browser_store_requires_delivery_and_premium_snapshot_for_fresh_checkout() {
    use axum::http::Request;
    const FORBIDDEN: StatusCode = StatusCode::FORBIDDEN;
    const SEE_OTHER: StatusCode = StatusCode::SEE_OTHER;
    const SERVICE_UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
    let mut db = Database::new().await.expect("PostgreSQL required");
    db.fund(100).await;
    let account: Uuid = ACCOUNT.parse().unwrap();
    let character = Uuid::now_v7();
    let world = Uuid::now_v7();
    let roster = "fixture-roster";
    let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    let csrf = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    let cookie = format!("{}={token}", oteryn_web::session::COOKIE_NAME);
    sqlx::query("INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,$2,id,'test',now()+interval '30 minutes',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$3")
        .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(&csrf).bind(account).execute(&db.pool).await.unwrap();
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority=$1,complete_through=floor(extract(epoch FROM clock_timestamp()))::bigint,observed_at=floor(extract(epoch FROM clock_timestamp()))::bigint WHERE id=1")
        .bind(roster).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,$2,'1','1',floor(extract(epoch FROM clock_timestamp()))::bigint,decode(repeat('00',32),'hex'))")
        .bind(account).bind(roster).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Store Buyer','AVAILABLE')")
        .bind(account).bind(character).bind(world).execute(&db.pool).await.unwrap();
    let operation = Uuid::now_v7();
    // Only Premium Time has passed the browser offer rollout gate.
    let premium = PRICE_LIST
        .replace("oteryn.test_supply", "oteryn.premium_time")
        .replace(
            r#""grant_key":"test-supply""#,
            r#""grant_key":"premium_time""#,
        )
        .replace("ITEM", "PREMIUM_TIME");
    let catalog = CatalogStore::new(db.pool.clone(), CatalogFlags { enabled: true });
    let actor = MODERATOR.parse().unwrap();
    db.revision = catalog
        .import(premium.as_bytes(), actor, &Funding)
        .await
        .unwrap();
    catalog
        .activate(&db.revision, actor, &Funding)
        .await
        .unwrap();
    let offer = Catalog::parse(premium.as_bytes()).unwrap().offers()[0].clone();
    for (identity, listener, snapshot, revision, replay, fresh_status, answers) in [
        (Some(STORE), true, true, true, false, SERVICE_UNAVAILABLE, 0),
        (
            Some(PREMIUM),
            false,
            true,
            true,
            false,
            SERVICE_UNAVAILABLE,
            0,
        ),
        (Some(PREMIUM), true, false, true, false, FORBIDDEN, 1),
        (None, true, true, true, false, FORBIDDEN, 2),
        (Some(PREMIUM), true, true, false, false, FORBIDDEN, 3),
        (Some(PREMIUM), true, true, true, false, SEE_OTHER, 4),
        (Some(PREMIUM), true, false, true, true, FORBIDDEN, 4),
        (Some(STORE), true, true, true, true, SERVICE_UNAVAILABLE, 4),
    ] {
        let checkout = fresh_status == SEE_OTHER;
        let committed = checkout || replay;
        let operation = if committed { operation } else { Uuid::now_v7() };
        let mut values = values();
        values.insert(
            "PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS".into(),
            r#"["PREMIUM_TIME"]"#.into(),
        );
        if let Some(identity) = identity {
            values.insert(PREMIUM_IDENTITY.into(), identity.into());
        } else {
            values.remove(PREMIUM_IDENTITY);
        }
        values.insert(
            "PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_ENABLED".into(),
            snapshot.to_string(),
        );
        values.insert(
            "PLATFORM_BUILD_REVISION".into(),
            if revision {
                "a".repeat(40)
            } else {
                "invalid".into()
            },
        );
        let config = Configuration::new(values).unwrap();
        let settings = config.browser_store_settings(Environment::Testing, listener);
        let app = oteryn_store::web::configured_router_with_topups_from(
            db.pool.clone(),
            None,
            settings,
            |key| match key {
                "OTERYN_SHOP_ENABLED" | "OTERYN_LCFA_ENABLED" | "OTERYN_PREMIUM_ENABLED" => {
                    Some("true".into())
                }
                "OTERYN_LCFA_SOURCE_AUTHORITY" => Some(roster.into()),
                "PORTAL_LCFA_INTERNAL_IDENTITY" => Some("roster-fixture-peer".into()),
                "OTERYN_PUBLIC_ORIGIN" => Some("https://portal.test".into()),
                _ => None,
            },
        );
        let read = app
            .clone()
            .oneshot(
                Request::get("/en/shop")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(read.status(), StatusCode::OK);
        let html = to_bytes(read.into_body(), 100_000).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&html).contains("name=\"offer\""),
            checkout
        );
        for (token, expected) in [
            ("bad-token", FORBIDDEN),
            (csrf.as_str(), if replay { SEE_OTHER } else { fresh_status }),
        ] {
            let form = format!(
                "_csrf={token}&operation={operation}&character={character}&world={world}&revision={}&offer={}&price={}&quantity=1",
                db.revision, offer.offer_key, offer.unit_price
            );
            let post = app
                .clone()
                .oneshot(
                    Request::post("/en/shop")
                        .header("cookie", &cookie)
                        .header("origin", "https://portal.test")
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(Body::from(form))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(post.status(), expected);
        }
        assert_eq!(db.available().await, if committed { 75 } else { 100 });
        let effects = i64::from(committed);
        assert_eq!(
            db.written().await,
            [effects, effects, effects, answers, effects]
        );
        assert_eq!(
            db.count("SELECT count(*) FROM premium_ledger").await,
            effects
        );
    }
    db.finish().await;
}

fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../docs/contracts/fixtures/store-wire-v1")
        .join(name);
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}
fn decode(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}
fn set(value: &mut Value, key: &str, new: Value) {
    let Value::Object(members) = value else {
        panic!("object required")
    };
    members.iter_mut().find(|(k, _)| k == key).unwrap().1 = new;
}
fn text(value: impl ToString) -> Value {
    Value::String(value.to_string())
}
fn result(bytes: &[u8]) -> String {
    match decode(bytes).get("result") {
        Some(Value::String(result)) => result.clone(),
        other => panic!("result required: {other:?}"),
    }
}
/// The fixture's request at the active revision, under a fresh or given id.
fn request(revision: &str, id: Option<&str>) -> Vec<u8> {
    request_for(revision, id, ACCOUNT)
}
/// As `request`, for the given buyer.
fn request_for(revision: &str, id: Option<&str>, account: &str) -> Vec<u8> {
    let mut value = fixture("purchase-request.valid.json");
    set(&mut value, "offer_key", text("test-supply"));
    set(&mut value, "unit_price", text("25"));
    set(&mut value, "account_id", text(account));
    set(&mut value, "catalog_revision", text(revision));
    if let Some(id) = id {
        set(&mut value, "purchase_request_id", text(id));
    } else {
        set(&mut value, "purchase_request_id", text(Uuid::now_v7()));
    }
    canonical::encode(&value).unwrap()
}
/// The fixture answer with the members a run generates taken from `actual`.
fn golden(name: &str, actual: &[u8], generated: &[&str]) -> Vec<u8> {
    let actual = decode(actual);
    let mut expected = fixture(name);
    for key in generated {
        set(&mut expected, key, actual.get(key).unwrap().clone());
    }
    canonical::encode(&expected).unwrap()
}
/// Expected answer for the 25-coin item. Only the per-run identifiers and timestamp vary.
fn accepted_item_answer(actual: &[u8]) -> Vec<u8> {
    let decoded = decode(actual);
    let mut expected = decode(&golden(
        "purchase-answer.accepted.json",
        actual,
        &["request_digest", "order_id", "decided_at"],
    ));
    set(&mut expected, "total_price", text("25"));
    set(&mut expected, "available_after", text("1225"));
    let Value::Object(members) = &mut expected else {
        panic!("object required")
    };
    let Some((_, Value::Array(units))) = members.iter_mut().find(|(k, _)| k == "units") else {
        panic!("units required")
    };
    let Some(Value::Array(actual_units)) = decoded.get("units") else {
        panic!("actual units required: {decoded:?}")
    };
    for (unit, actual) in units.iter_mut().zip(actual_units) {
        set(unit, "unit_kind", text("ITEM"));
        for key in ["entitlement_id", "delivery_operation_id"] {
            set(unit, key, actual.get(key).unwrap().clone());
        }
    }
    canonical::encode(&expected).unwrap()
}

/// Wallet policy for funding only; the route under test never uses it.
#[derive(Debug, Clone, Copy)]
struct Funding;
impl AccountStateReader for Funding {
    async fn state(&self, _: &mut PgConnection, _: Uuid) -> WalletState {
        WalletState::Active
    }
}
impl TransferBlockCheck for Funding {
    async fn permission(&self, _: &mut PgConnection, _: Uuid) -> TransferPermission {
        TransferPermission::Blocked
    }
}
impl AuditHook for Funding {
    async fn adjustment(&self, _: &mut PgConnection, _: &AdjustmentAudit) -> bool {
        true
    }
}
impl CatalogAccess for Funding {
    async fn account_state(
        &self,
        _: Uuid,
        _: &mut PgConnection,
    ) -> Result<CatalogState, oteryn_store::catalog::Error> {
        Ok(CatalogState::Active)
    }
    async fn permitted(
        &self,
        _: Uuid,
        _: Action,
        _: &mut PgConnection,
    ) -> Result<bool, oteryn_store::catalog::Error> {
        Ok(true)
    }
}

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
    revision: String,
}
impl Database {
    async fn new() -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!(
                "SKIPPED store purchase route PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset"
            );
            return None;
        };
        let admin = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        // A fixed prefix and generated hex only.
        let schema = format!("store_route_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let search = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(16)
            .after_connect(move |c, _| {
                let search = search.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(search)
                        .execute(c)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        oteryn_db::migrate(&pool).await.unwrap();
        for (id, email) in [
            (ACCOUNT, "buyer@example.test"),
            (MODERATOR, "moderator@example.test"),
        ] {
            sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,$2,now(),'x','active','en')")
                .bind(Uuid::parse_str(id).unwrap()).bind(email).execute(&pool).await.unwrap();
        }
        let revision = Catalog::parse(PRICE_LIST.as_bytes())
            .unwrap()
            .revision()
            .to_owned();
        let catalog = CatalogStore::new(pool.clone(), CatalogFlags { enabled: true });
        let actor = Uuid::parse_str(MODERATOR).unwrap();
        catalog
            .import(PRICE_LIST.as_bytes(), actor, &Funding)
            .await
            .unwrap();
        catalog.activate(&revision, actor, &Funding).await.unwrap();
        Some(Self {
            pool,
            admin,
            schema,
            revision,
        })
    }
    async fn app(&self, values: &Values) -> Router {
        Routes::configured(self.pool.clone(), values, super::tests::environment(values))
            .await
            .mount(Router::new())
    }
    fn wallet(&self) -> Ledger<Funding, Funding, Funding> {
        Ledger::new(
            self.pool.clone(),
            WalletFlags { enabled: true },
            Funding,
            Funding,
            Funding,
        )
    }
    async fn fund(&self, amount: i64) {
        self.fund_account(ACCOUNT, amount).await;
    }
    async fn fund_account(&self, account: &str, amount: i64) {
        self.wallet()
            .adjust(
                Uuid::now_v7(),
                Uuid::parse_str(account).unwrap(),
                amount,
                Uuid::parse_str(MODERATOR).unwrap(),
                "test funding",
            )
            .await
            .unwrap();
    }
    async fn available(&self) -> i64 {
        self.available_of(ACCOUNT).await
    }
    async fn available_of(&self, account: &str) -> i64 {
        self.wallet()
            .balance(Uuid::parse_str(account).unwrap())
            .await
            .unwrap()
            .available
    }
    async fn count(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.pool).await.unwrap()
    }
    /// Debits, orders, intents, stored answers and purchase audit rows.
    async fn written(&self) -> [i64; 5] {
        [
            self.count("SELECT COUNT(*) FROM wallet_operations WHERE kind='store_purchase'")
                .await,
            self.count("SELECT COUNT(*) FROM store_orders").await,
            self.count("SELECT COUNT(*) FROM store_operations").await,
            self.count("SELECT COUNT(*) FROM store_purchase_requests")
                .await,
            self.count("SELECT COUNT(*) FROM audit_log WHERE action='store.purchase.debited'")
                .await,
        ]
    }
    async fn finish(self) {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema)
            .await
            .unwrap();
        self.admin.close().await;
    }
}

async fn call(app: &Router, san: &str, path: &str, body: &[u8]) -> (StatusCode, Vec<u8>) {
    native_call(app, san, path, body, None).await
}

async fn native_call(
    app: &Router,
    san: &str,
    path: &str,
    body: &[u8],
    token: Option<&str>,
) -> (StatusCode, Vec<u8>) {
    store_capability_call(app, san, path, body, token, None).await
}

async fn store_capability_call(
    app: &Router,
    san: &str,
    path: &str,
    body: &[u8],
    token: Option<&str>,
    capability: Option<&str>,
) -> (StatusCode, Vec<u8>) {
    let client = VerifiedClient::from_verified_tls13_http11(Identity::san(san).unwrap());
    let scoped = crate::internal_tls::scoped(
        app.clone(),
        Some(client),
        None,
        "127.0.0.1:9".parse().unwrap(),
    );
    let mut request =
        axum::http::Request::post(path).header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(capability) = capability {
        request = request.header("oteryn-store-capability", capability);
    }
    let request = request.body(Body::from(body.to_vec())).unwrap();
    let response = scoped.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    (status, bytes.to_vec())
}

#[tokio::test]
async fn db_mounted_purchase_accepts_once_replays_bytes_and_refuses_conflicts() {
    let Some(db) = Database::new().await else {
        return;
    };
    db.fund(1250).await;
    let app = db.app(&values()).await;
    let balance = canonical::encode(&fixture("balance-request.valid.json")).unwrap();
    let (status, bytes) = call(&app, STORE, BALANCE, &balance).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        bytes,
        golden("balance-response.valid.json", &bytes, &["read_at"])
    );
    let raw = request(&db.revision, Some("0192b6a0-4c00-7000-8000-000000000401"));
    use crate::internal_tls::tests::{call as tls_call, listener_with, post_request};
    use rcgen::ExtendedKeyUsagePurpose::ClientAuth;

    let listener = listener_with(app.clone(), None).await.unwrap();
    let (cert, key) = listener.ca.issue(&[STORE], ClientAuth).unwrap();
    let wire = post_request(PURCHASE, std::str::from_utf8(&raw).unwrap());
    let response = tls_call(&listener, Some((&cert, &key)), &wire)
        .await
        .unwrap()
        .unwrap();
    let (headers, first) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{headers}");
    let first = first.as_bytes().to_vec();
    // Generated per run: the order id and the decision time; the digest is
    // checked against the raw request below.
    assert_eq!(first, accepted_item_answer(&first));
    assert_eq!(
        decode(&first).get("request_digest"),
        Some(&text(hex::encode(Sha256::digest(&raw))))
    );
    assert_eq!(db.written().await, [1, 1, 1, 1, 1]);
    assert_eq!(db.available().await, 1225);

    // Reconnect with an unusable SAN: even replay must pass peer authorization.
    for names in [&[][..], &[STORE, PREMIUM]] {
        let (cert, key) = listener.ca.issue(names, ClientAuth).unwrap();
        let response = tls_call(&listener, Some((&cert, &key)), &wire)
            .await
            .unwrap()
            .unwrap();
        assert!(response.starts_with("HTTP/1.1 401 "), "{response}");
        assert!(response.ends_with("\r\n\r\n"));
    }
    // Lost response: the identical retry returns the stored bytes, no second debit.
    let replay = tls_call(&listener, Some((&cert, &key)), &wire)
        .await
        .unwrap()
        .unwrap();
    let (headers, body) = replay.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{headers}");
    assert_eq!(body.as_bytes(), first);
    // The same id with another binding writes nothing.
    let mut changed = decode(&raw);
    set(&mut changed, "quantity", Value::Unsigned(2));
    assert_eq!(
        call(&app, STORE, PURCHASE, &canonical::encode(&changed).unwrap()).await,
        (StatusCode::CONFLICT, Vec::new())
    );
    assert_eq!(db.written().await, [1, 1, 1, 1, 1]);
    assert_eq!(db.available().await, 1225);

    // Guard order on the mounted route: identity, then transport and body.
    assert_eq!(
        call(&app, STRANGER, PURCHASE, &request(&db.revision, None)).await,
        (StatusCode::UNAUTHORIZED, Vec::new())
    );
    assert_eq!(
        call(&app, PREMIUM, PURCHASE, &request(&db.revision, None)).await,
        (StatusCode::UNAUTHORIZED, Vec::new())
    );
    for body in [
        &b"not json"[..],
        b"{}",
        &[raw.clone(), b"\n".to_vec()].concat(),
    ] {
        assert_eq!(
            call(&app, STORE, PURCHASE, body).await,
            (StatusCode::BAD_REQUEST, Vec::new())
        );
    }
    assert_eq!(db.written().await, [1, 1, 1, 1, 1]);

    db.finish().await;
}

#[tokio::test]
async fn db_concurrent_overspend_accepts_exactly_one_and_never_goes_negative() {
    let Some(db) = Database::new().await else {
        return;
    };
    let app = db.app(&values()).await;
    for round in 1..=8 {
        db.fund(25).await;
        let tasks: Vec<_> = (0..2)
            .map(|_| {
                let app = app.clone();
                let raw = request(&db.revision, None);
                tokio::spawn(async move { call(&app, STORE, PURCHASE, &raw).await })
            })
            .collect();
        let mut results = Vec::new();
        for task in tasks {
            let (status, bytes) = task.await.unwrap();
            assert_eq!(status, StatusCode::OK);
            results.push(result(&bytes));
        }
        results.sort();
        assert_eq!(
            results,
            ["ACCEPTED", "INSUFFICIENT_BALANCE"],
            "round {round}"
        );
        assert_eq!(db.available().await, 0);
        assert_eq!(db.written().await, [round, round, round, 2 * round, round]);
    }
    db.finish().await;
}

#[tokio::test]
async fn db_refusals_and_failures_roll_back() {
    let Some(db) = Database::new().await else {
        return;
    };
    let app = db.app(&values()).await;

    // A refusal stores only its answer and stays terminal after a top-up.
    let raw = request(&db.revision, None);
    let (status, refused) = call(&app, STORE, PURCHASE, &raw).await;
    assert_eq!(status, StatusCode::OK);
    // Only the decision time is generated; the id and digest bind the request.
    let mut expected = fixture("purchase-answer.insufficient-balance.json");
    set(
        &mut expected,
        "decided_at",
        decode(&refused).get("decided_at").unwrap().clone(),
    );
    set(
        &mut expected,
        "purchase_request_id",
        decode(&raw).get("purchase_request_id").unwrap().clone(),
    );
    set(
        &mut expected,
        "request_digest",
        text(hex::encode(Sha256::digest(&raw))),
    );
    assert_eq!(refused, canonical::encode(&expected).unwrap());
    assert_eq!(db.written().await, [0, 0, 0, 1, 0]);
    db.fund(1000).await;
    assert_eq!(
        call(&app, STORE, PURCHASE, &raw).await,
        (StatusCode::OK, refused)
    );
    assert_eq!(db.written().await, [0, 0, 0, 1, 0]);

    // A failure after the debit rolls the debit, its audit row and the answer back.
    sqlx::raw_sql("CREATE FUNCTION store_route_fail() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RAISE EXCEPTION 'injected'; END$$; CREATE TRIGGER store_route_fail BEFORE INSERT ON store_orders FOR EACH ROW EXECUTE FUNCTION store_route_fail()")
        .execute(&db.pool).await.unwrap();
    let raw = request(&db.revision, None);
    assert_eq!(
        call(&app, STORE, PURCHASE, &raw).await,
        (StatusCode::SERVICE_UNAVAILABLE, Vec::new())
    );
    assert_eq!(db.written().await, [0, 0, 0, 1, 0]);
    assert_eq!(db.available().await, 1000);
    sqlx::raw_sql("DROP TRIGGER store_route_fail ON store_orders")
        .execute(&db.pool)
        .await
        .unwrap();
    let (status, accepted) = call(&app, STORE, PURCHASE, &raw).await;
    assert_eq!(
        (status, result(&accepted).as_str()),
        (StatusCode::OK, "ACCEPTED")
    );
    assert_eq!(db.written().await, [1, 1, 1, 2, 1]);
    assert_eq!(db.available().await, 975);

    // The production account adapter: an active restriction bars buying.
    sqlx::query("INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES($1,'restriction','active','test',now()-interval '1 minute',now()+interval '1 day',$2)")
        .bind(Uuid::parse_str(ACCOUNT).unwrap()).bind(Uuid::parse_str(MODERATOR).unwrap()).execute(&db.pool).await.unwrap();
    let (status, bytes) = call(&app, STORE, PURCHASE, &request(&db.revision, None)).await;
    assert_eq!(
        (status, result(&bytes).as_str()),
        (StatusCode::OK, "ACCOUNT_RESTRICTED")
    );
    assert_eq!(db.written().await, [1, 1, 1, 3, 1]);
    assert_eq!(db.available().await, 975);
    db.finish().await;
}

#[tokio::test]
async fn db_surface_off_or_production_answers_503_and_writes_nothing() {
    let Some(db) = Database::new().await else {
        return;
    };
    db.fund(1000).await;
    for (key, value) in [
        ("PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED", None),
        ("OTERYN_ENV", Some("production")),
        ("APP_ENV", Some("production")),
        ("APP_ENV", None),
        (STORE_IDENTITY, Some(PREMIUM)),
    ] {
        let mut values = values();
        match value {
            Some(value) => values.insert(key.into(), value.into()),
            None => values.remove(key),
        };
        let app = db.app(&values).await;
        assert_eq!(
            call(&app, STORE, PURCHASE, &request(&db.revision, None)).await,
            (StatusCode::SERVICE_UNAVAILABLE, Vec::new()),
            "{key}={value:?}"
        );
    }
    assert_eq!(db.written().await, [0, 0, 0, 0, 0]);
    assert_eq!(db.count("SELECT COUNT(*) FROM store_wire_limits").await, 0);
    assert_eq!(db.available().await, 1000);
    db.finish().await;
}

#[tokio::test]
async fn db_preproduction_app_env_accepts() {
    let Some(db) = Database::new().await else {
        return;
    };
    db.fund(1000).await;
    let mut values = values();
    values.insert("APP_ENV".into(), "preproduction".into());
    let app = db.app(&values).await;
    let (status, bytes) = call(&app, STORE, PURCHASE, &request(&db.revision, None)).await;
    assert_eq!(
        (status, result(&bytes).as_str()),
        (StatusCode::OK, "ACCEPTED")
    );
    assert_eq!(db.written().await, [1, 1, 1, 1, 1]);
    assert_eq!(db.available().await, 975);
    db.finish().await;
}

/// One buyer state for the production account gate, set up on a fresh buyer.
#[derive(Debug, Clone, Copy)]
enum Buyer {
    Suspended,
    Restricted,
    TypedBan,
    LiftedTypedBan,
    ExpiredTypedBan,
    ExpiredSuspension,
    PendingSuspension,
    UnknownCategory,
    UnknownStatus,
    NotActive,
    EmailNotVerified,
    EmailChangeCooldown,
    Unknown,
}

impl Database {
    /// A fresh funded buyer in the given state; `Unknown` has no account row.
    async fn buyer(&self, state: Buyer) -> String {
        let account = Uuid::now_v7();
        if matches!(state, Buyer::Unknown) {
            return account.to_string();
        }
        sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,$2,now(),'x','active','en')")
            .bind(account).bind(format!("{}@example.test", account.simple())).execute(&self.pool).await.unwrap();
        self.fund_account(&account.to_string(), 1000).await;
        let moderator = Uuid::parse_str(MODERATOR).unwrap();
        let sanction = |category: &str, status: &str, effective: &str, expires: &str| {
            format!(
                "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES($1,'{category}','{status}','test',now()+interval '{effective}',now()+interval '{expires}',$2)"
            )
        };
        // Typed ban revisions, oldest first: (active, decided, expires).
        let ban: &[(bool, &str, Option<&str>)] = match state {
            Buyer::TypedBan => &[(true, "0 seconds", None)],
            // The latest revision lifts the ban.
            Buyer::LiftedTypedBan => &[(true, "-2 days", None), (false, "-1 day", None)],
            Buyer::ExpiredTypedBan => &[(true, "-2 days", Some("-1 day"))],
            _ => &[],
        };
        if !ban.is_empty() {
            let id = Uuid::now_v7();
            sqlx::query("INSERT INTO support_sanction_identities(sanction_id,account_id,kind) VALUES($1,$2,'ban')")
                .bind(id).bind(account).execute(&self.pool).await.unwrap();
            for (revision, (active, decided, expires)) in (1_i64..).zip(ban) {
                sqlx::query("INSERT INTO support_sanction_revisions(account_id,revision,sanction_id,intent,active,decision_at,expires_at) VALUES($1,$2,$3,'{}',$4,now()+$5::interval,now()+$6::interval)")
                    .bind(account).bind(revision).bind(id).bind(active).bind(decided).bind(expires)
                    .execute(&self.pool).await.unwrap();
            }
            return account.to_string();
        }
        let sql = match state {
            Buyer::Suspended => sanction("suspension", "active", "-1 minute", "1 day"),
            Buyer::Restricted => sanction("restriction", "active", "-1 minute", "1 day"),
            Buyer::ExpiredSuspension => sanction("suspension", "active", "-2 days", "-1 day"),
            Buyer::PendingSuspension => sanction("suspension", "active", "1 day", "2 days"),
            Buyer::UnknownCategory => {
                // A category this build does not know must bar buying.
                sqlx::raw_sql("ALTER TABLE sanctions DROP CONSTRAINT IF EXISTS sanctions_category_check")
                    .execute(&self.pool)
                    .await
                    .unwrap();
                sanction("future-category", "active", "-1 minute", "1 day")
            }
            Buyer::UnknownStatus => {
                // A status this build does not know must bar buying, even on a
                // warning, which never bars by itself.
                sqlx::raw_sql("ALTER TABLE sanctions DROP CONSTRAINT IF EXISTS sanctions_status_check")
                    .execute(&self.pool)
                    .await
                    .unwrap();
                sanction("warning", "future-status", "-1 minute", "1 day")
            }
            Buyer::TypedBan | Buyer::LiftedTypedBan | Buyer::ExpiredTypedBan => {
                panic!("handled above")
            }
            Buyer::NotActive => {
                "UPDATE accounts SET status='suspended' WHERE id=$1 AND $2::uuid IS NOT NULL".to_owned()
            }
            Buyer::EmailNotVerified => {
                "UPDATE accounts SET email_verified_at=NULL WHERE id=$1 AND $2::uuid IS NOT NULL"
                    .to_owned()
            }
            Buyer::EmailChangeCooldown => "UPDATE accounts SET email_change_blocked_until=now()+interval '1 day' WHERE id=$1 AND $2::uuid IS NOT NULL".to_owned(),
            Buyer::Unknown => panic!("handled above"),
        };
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(account)
            .bind(moderator)
            .execute(&self.pool)
            .await
            .unwrap();
        account.to_string()
    }
}

#[tokio::test]
async fn db_account_gate_refuses_every_barred_buyer_and_writes_nothing() {
    let Some(db) = Database::new().await else {
        return;
    };
    let app = db.app(&values()).await;
    for state in [
        Buyer::Suspended,
        Buyer::Restricted,
        Buyer::TypedBan,
        Buyer::UnknownCategory,
        Buyer::UnknownStatus,
        Buyer::NotActive,
        Buyer::EmailNotVerified,
        Buyer::EmailChangeCooldown,
        Buyer::Unknown,
    ] {
        let buyer = db.buyer(state).await;
        let before = db.written().await;
        let (status, bytes) = call(
            &app,
            STORE,
            PURCHASE,
            &request_for(&db.revision, None, &buyer),
        )
        .await;
        assert_eq!(
            (status, result(&bytes).as_str()),
            (StatusCode::OK, "ACCOUNT_RESTRICTED"),
            "{state:?}"
        );
        // Only the refusal's own stored answer: no debit, order, intent or audit row.
        let [debits, orders, intents, answers, audits] = before;
        assert_eq!(
            db.written().await,
            [debits, orders, intents, answers + 1, audits],
            "{state:?}"
        );
        if !matches!(state, Buyer::Unknown) {
            assert_eq!(db.available_of(&buyer).await, 1000, "{state:?}");
        }
    }
    // A sanction that has expired, is not yet effective or was lifted does not
    // bar buying.
    for state in [
        Buyer::ExpiredSuspension,
        Buyer::PendingSuspension,
        Buyer::LiftedTypedBan,
        Buyer::ExpiredTypedBan,
    ] {
        let buyer = db.buyer(state).await;
        let (status, bytes) = call(
            &app,
            STORE,
            PURCHASE,
            &request_for(&db.revision, None, &buyer),
        )
        .await;
        assert_eq!(
            (status, result(&bytes).as_str()),
            (StatusCode::OK, "ACCEPTED"),
            "{state:?}"
        );
        assert_eq!(db.available_of(&buyer).await, 975, "{state:?}");
    }
    db.finish().await;
}

#[tokio::test]
async fn db_preprod_core_environment_accepts_purchase() {
    let started = std::time::Instant::now();
    let db = Database::new()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    db.fund(1000).await;
    let mut values = values();
    values.insert("OTERYN_ENV".into(), "preprod".into());
    values.insert("APP_ENV".into(), "preproduction".into());
    let config = oteryn_core::Config::from_lookup(|key| {
        if key == "OTERYN_DATABASE_URL" {
            std::env::var("PORTAL_TEST_DATABASE_URL").ok()
        } else {
            values.get(key).cloned()
        }
    })
    .unwrap();
    let configuration = Configuration::new(values).unwrap();
    let app = build(db.pool.clone(), config.environment, configuration)
        .await
        .mount(Router::new());
    let (status, bytes) = call(&app, STORE, PURCHASE, &request(&db.revision, None)).await;
    assert_eq!(
        (status, result(&bytes).as_str()),
        (StatusCode::OK, "ACCEPTED")
    );
    assert_eq!(db.written().await, [1, 1, 1, 1, 1]);
    assert_eq!(db.available().await, 975);
    db.finish().await;
    eprintln!(
        "PG db_preprod_core_environment_accepts_purchase duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn db_binary_refuses_restore_with_committed_store_generation_seven() {
    let started = std::time::Instant::now();
    let db = Database::new()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    db.fund(1000).await;
    let mut values = values();
    let app = db.app(&values).await;
    let (status, bytes) = call(&app, STORE, PURCHASE, &request(&db.revision, None)).await;
    assert_eq!(
        (status, result(&bytes).as_str()),
        (StatusCode::OK, "ACCEPTED")
    );
    let intent: Vec<u8> = sqlx::query_scalar("SELECT intent_bytes FROM store_operations")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let intent_value = decode(&intent);
    let mut receipt = fixture("receipt.deliver-item.committed.json");
    set(&mut receipt, "product_id", text("oteryn.test_supply"));
    set(&mut receipt, "product_version", text("1"));
    set(&mut receipt, "delivered_quantity", Value::Unsigned(5));
    for key in ["operation_id", "entitlement_id", "account_id"] {
        set(&mut receipt, key, intent_value.get(key).unwrap().clone());
    }
    set(
        &mut receipt,
        "binding_digest",
        text(hex::encode(Sha256::digest(&intent))),
    );
    let delivery = delivery::Delivery::new(
        db.pool.clone(),
        purchase::Settings::from_lookup(|key| values.get(key).cloned()),
    );
    delivery
        .receipt(&canonical::encode(&receipt).unwrap())
        .await
        .unwrap();
    let generation: String = sqlx::query_scalar(
        "SELECT recovery_generation::text FROM store_receipts WHERE outcome='COMMITTED'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(generation, "7");
    // Publish enforcement receipts while enabled, then restart with the flag off.
    // The highest revision survives both cuts, even though a late lower revision
    // is at the same generation as the Store receipt.
    let command = include_str!(
        "../../../../docs/contracts/fixtures/game-enforcement-wire-v1/command-apply.json"
    );
    sqlx::query(
        "INSERT INTO support_enforcement_commands(position,operation_id,sanction_stream_id,decision_revision,intent,profile,account_id,character_id,command,command_digest)
         SELECT 1,operation_id,sanction_stream_id,decision_revision,intent,profile,
                account_id,character_id,convert_to($1,'UTF8'),$2
         FROM jsonb_to_record($1::text::jsonb) AS c(operation_id uuid,sanction_stream_id uuid,
             decision_revision bigint,intent text,profile text,account_id uuid,character_id uuid)",
    )
    .bind(command)
    .bind(enforcement::digest(command.as_bytes()))
    .execute(&db.pool)
    .await
    .unwrap();
    let results_peer = "enforcement-results.oteryn.internal";
    let result = include_str!(
        "../../../../docs/contracts/fixtures/game-enforcement-wire-v1/result-applied.json"
    );
    let terminal = result.replace("\"receipt_revision\":1", "\"receipt_revision\":2");
    let pending = result
        .replace("\"state\":\"APPLIED\"", "\"state\":\"ACCEPTED_PENDING\"")
        .replace(
            "\"result_code\":\"OK\"",
            "\"result_code\":\"PENDING_RUNTIME\"",
        )
        .replace("\"recovery_generation\":1", "\"recovery_generation\":7");
    let mut enforcement_values = values.clone();
    enforcement_values.extend([
        ("PORTAL_GAME_ENFORCEMENT_ENABLED".into(), "true".into()),
        (
            "PORTAL_GAME_ENFORCEMENT_PROFILES".into(),
            r#"["MUTE"]"#.into(),
        ),
        (
            enforcement::READER_IDENTITY.into(),
            "enforcement-reader.oteryn.internal".into(),
        ),
        (enforcement::RESULTS_IDENTITY.into(), results_peer.into()),
    ]);
    let enforcement_app = db.app(&enforcement_values).await;
    for body in [terminal.as_bytes(), pending.as_bytes()] {
        assert_eq!(
            call(
                &enforcement_app,
                results_peer,
                enforcement::RESULTS_PATH,
                body
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    drop(enforcement_app);
    values.insert("PORTAL_GAME_ENFORCEMENT_ENABLED".into(), "false".into());
    values.insert(enforcement::RESULTS_IDENTITY.into(), results_peer.into());
    values.insert("PORTAL_GAME_RESTORE_NOTICE_ENABLED".into(), "true".into());
    values.insert(RESTORE_IDENTITY.into(), "restore.oteryn.internal".into());
    assert!(Configuration::new(values.clone()).is_err());
    values.insert(
        "PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED".into(),
        "false".into(),
    );
    values.insert(
        "PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED".into(),
        "false".into(),
    );
    values.insert(
        "PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY".into(),
        "oteryn-game-eu1".into(),
    );
    Configuration::new(values.clone()).unwrap();
    let app = db.app(&values).await;
    assert_eq!(
        call(
            &app,
            results_peer,
            enforcement::RESULTS_PATH,
            terminal.as_bytes()
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let notice = include_bytes!("../../../crates/characters/src/restore/fixtures/notice.json");
    let (status, _) = call(
        &app,
        "restore.oteryn.internal",
        "/internal/v1/game-auth/game-restore/notice",
        notice,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        db.count(
            "SELECT count(*) FROM character_restore_notices WHERE acknowledged_at IS NOT NULL"
        )
        .await,
        0
    );
    assert_eq!(
        db.count(
            "SELECT count(*) FROM store_receipts WHERE superseded_by_restore_event_id IS NULL"
        )
        .await,
        1
    );
    let mut opaque = values.clone();
    opaque.insert(
        "PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED".into(),
        "true".into(),
    );
    opaque.insert(STORE_IDENTITY.into(), "oteryn:store".into());
    Configuration::new(opaque.clone()).unwrap();
    let opaque_app = db.app(&opaque).await;
    assert_eq!(
        call(
            &opaque_app,
            "restore.oteryn.internal",
            restore::PATH,
            notice
        )
        .await,
        (StatusCode::SERVICE_UNAVAILABLE, Vec::new())
    );
    assert_eq!(
        db.count("SELECT count(*) FROM character_restore_notices")
            .await,
        0
    );
    assert_eq!(
        db.count("SELECT count(*) FROM store_operations WHERE state='COMMITTED'")
            .await,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM character_restore_queue WHERE reason='character_authority.restore_notice_store_exchange_unavailable'").await,
        1
    );
    // The same committed receipt is harmless when the restore cut is later.
    let surviving = std::str::from_utf8(notice)
        .unwrap()
        .replace(
            r#""restored_generation":"3""#,
            r#""restored_generation":"8""#,
        )
        .replace(
            r#""new_recovery_generation":"4""#,
            r#""new_recovery_generation":"9""#,
        )
        .replace(
            "018f2a10-0000-7000-8000-000000000001",
            &Uuid::now_v7().to_string(),
        );
    let (status, body) = call(
        &app,
        "restore.oteryn.internal",
        restore::PATH,
        surviving.as_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let observed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(observed["status"], "ACKNOWLEDGED");
    assert_eq!(observed["reopened"], 0);
    assert_eq!(
        call(
            &app,
            STORE,
            delivery::http::RECEIPT_PATH,
            &canonical::encode(&receipt).unwrap()
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    values.insert(
        "PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED".into(),
        "true".into(),
    );
    let notice = std::str::from_utf8(notice)
        .unwrap()
        .replace(
            r#""restored_generation":"3""#,
            r#""restored_generation":"7""#,
        )
        .replace(
            r#""new_recovery_generation":"4""#,
            r#""new_recovery_generation":"10""#,
        );
    // Seed a character receipt through the real history writer. Its replacement
    // will settle before Store receives a replacement.
    let character_intent = include_str!(
        "../../../../docs/contracts/fixtures/character-create-v2/create-intent-knight.json"
    );
    let value = decode(character_intent.as_bytes());
    let field = |key| {
        Uuid::parse_str(oteryn_internal_api::playerdata::text(value.get(key).unwrap()).unwrap())
            .unwrap()
    };
    let command = field("operation_id");
    sqlx::query(
        "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
         VALUES ($1,$2,'mixed-restore','CreateCharacter',$3,'{}',$4)",
    )
    .bind(command).bind(field("issuer_decision_id")).bind(field("account_id")).bind(character_intent)
    .execute(&db.pool).await.unwrap();
    let character_receipt = |generation: u64| {
        serde_json::json!({"recovery_generation":generation.to_string(),"outcome":"COMMITTED"})
            .to_string()
    };
    sqlx::query("UPDATE character_commands SET receipt_json=$2,state='TERMINAL' WHERE id=$1")
        .bind(command)
        .bind(character_receipt(9))
        .execute(&db.pool)
        .await
        .unwrap();
    values.insert(
        "PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY".into(),
        "oteryn-game-eu1".into(),
    );
    values.insert(
        CHARACTER_COMMAND_IDENTITIES.into(),
        r#"{"commands.oteryn.internal":[]}"#.into(),
    );
    values.insert(
        "PORTAL_CHARACTER_SERVICES_EXCHANGE_ENABLED".into(),
        "true".into(),
    );
    let app = db.app(&values).await;
    assert_eq!(
        call(&app, STORE, PURCHASE, &request(&db.revision, None))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let blocked = notice.replace(
        r#""restored_generation":"7""#,
        r#""restored_generation":"1""#,
    );
    assert_eq!(
        call(
            &app,
            "restore.oteryn.internal",
            restore::PATH,
            blocked.as_bytes()
        )
        .await,
        (StatusCode::SERVICE_UNAVAILABLE, Vec::new())
    );
    assert_eq!(
        db.count("SELECT count(*) FROM character_restore_notices")
            .await,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM character_commands WHERE state='TERMINAL'")
            .await,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM store_operations WHERE state='COMMITTED'")
            .await,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM character_restore_queue WHERE reason='character_authority.restore_notice_exchange_unavailable'").await,
        1
    );
    let pending_page = canonical::encode(&fixture("pending-request.valid.json")).unwrap();
    let mut reconcile = fixture("reconcile-request.valid.json");
    set(&mut reconcile, "after_source_revision", text("0"));
    set(&mut reconcile, "after_operation_id", text(Uuid::nil()));
    let reconcile = canonical::encode(&reconcile).unwrap();
    let mut read = fixture("read-request.valid.json");
    set(&mut read, "operation_kind", text("DELIVER"));
    let operation_id = intent_value.get("operation_id").unwrap();
    set(&mut read, "operation_id", operation_id.clone());
    let read = canonical::encode(&read).unwrap();
    let operation_id = oteryn_internal_api::playerdata::text(operation_id).unwrap();
    let shop = oteryn_store::web::configured_router_with_topups_from(
        db.pool.clone(),
        None,
        purchase::Settings::default(),
        |key| (key == "OTERYN_SHOP_ENABLED").then(|| "true".into()),
    );
    let mut sessions = Vec::new();
    for account in [ACCOUNT, MODERATOR] {
        let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,idle_expires_at,absolute_expires_at)
             VALUES($1,$2,$3,'test',now()+interval '30 minutes',now()+interval '1 day')",
        )
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(token.clone())
        .bind(Uuid::parse_str(account).unwrap())
        .execute(&db.pool)
        .await
        .unwrap();
        sessions.push(format!("{}={token}", oteryn_web::session::COOKIE_NAME));
    }
    let history = async |lang: &str, cookie: &str| {
        let request = axum::http::Request::get(format!("/{lang}/shop/history"))
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap();
        let response = shop.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        String::from_utf8(
            to_bytes(response.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    };
    for outstanding in [2, 1] {
        if outstanding == 1 {
            sqlx::query(
                "UPDATE character_commands SET receipt_json=$2,state='TERMINAL' WHERE id=$1",
            )
            .bind(command)
            .bind(character_receipt(10))
            .execute(&db.pool)
            .await
            .unwrap();
            assert_eq!(
                db.count(
                    "SELECT count(*) FROM character_restore_notices WHERE acknowledged_at IS NULL"
                )
                .await,
                1
            );
        }
        let (status, body) = call(
            &app,
            "restore.oteryn.internal",
            restore::PATH,
            notice.as_bytes(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let observed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(observed["status"], "RECONCILING");
        assert_eq!(observed["reopened"], 2);
        assert_eq!(observed["outstanding"], outstanding);
        if outstanding == 2 {
            let (status, body) =
                call(&app, STORE, delivery::http::PENDING_PATH, &pending_page).await;
            assert_eq!(status, StatusCode::OK);
            let observed: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                observed["pending"][0]["operation_id"].as_str(),
                Some(operation_id)
            );
            let (status, body) =
                call(&app, STORE, delivery::http::RECONCILE_PATH, &reconcile).await;
            assert_eq!(status, StatusCode::OK);
            let observed: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(observed["operations"][0]["state"], "REOPENED");
            assert_eq!(
                call(&app, STORE, delivery::http::READ_PATH, &read).await,
                (StatusCode::OK, intent.clone())
            );
            for (lang, message) in [
                ("en", "Awaiting Game reconciliation after restore"),
                ("pl", "Oczekuje na ponowne uzgodnienie po odtworzeniu gry"),
            ] {
                let owner = history(lang, &sessions[0]).await;
                assert!(owner.contains(message));
                assert!(owner.contains(operation_id));
                assert!(!history(lang, &sessions[1]).await.contains(operation_id));
            }
        }
    }
    let (status, _) = call(
        &app,
        STORE,
        delivery::http::RECEIPT_PATH,
        &canonical::encode(&receipt).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    set(&mut receipt, "recovery_generation", text("10"));
    let (status, _) = call(
        &app,
        STORE,
        delivery::http::RECEIPT_PATH,
        &canonical::encode(&receipt).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        db.count("SELECT count(*) FROM character_restore_notices WHERE acknowledged_at IS NULL")
            .await,
        0
    );
    let (status, body) = call(
        &app,
        "restore.oteryn.internal",
        restore::PATH,
        notice.as_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let observed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(observed["status"], "ACKNOWLEDGED");
    assert_eq!(observed["outstanding"], 0);
    let (status, body) = call(&app, STORE, delivery::http::RECONCILE_PATH, &reconcile).await;
    assert_eq!(status, StatusCode::OK);
    let observed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(observed["operations"][0]["state"], "COMMITTED");
    assert_eq!(observed["operations"][0]["recovery_generation"], "10");
    assert_eq!(observed["operations"][1]["operation_kind"], "CLAIM");
    assert_eq!(observed["operations"][1]["state"], "PENDING");
    for (lang, message) in [
        ("en", "Awaiting Game claim"),
        ("pl", "Oczekuje na odbiór w grze"),
    ] {
        assert!(history(lang, &sessions[0]).await.contains(message));
    }
    assert_eq!(
        db.count(
            "SELECT count(*) FROM character_restore_notices WHERE acknowledged_at IS NOT NULL"
        )
        .await,
        2
    );
    // The surviving terminal revision stays current; the lost lower revision at
    // the restored generation keeps the restore event that superseded it.
    assert_eq!(
        db.count("SELECT count(*) FROM support_enforcement_results WHERE superseded_by_restore_event_id IS NULL AND receipt_revision=2")
            .await,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM support_enforcement_results WHERE superseded_by_restore_event_id IS NOT NULL AND receipt_revision=1")
            .await,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM support_enforcement_reopens")
            .await,
        0
    );
    db.finish().await;
    eprintln!(
        "PG db_binary_refuses_restore_with_committed_store_generation_seven duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn db_g9_revision3_goldens_through_binary_router() {
    g9_goldens_case("all").await;
}
#[tokio::test]
async fn db_l8_orphan_drop_blocks_application() {
    g9_goldens_case("orphan").await;
}
#[tokio::test]
async fn db_l8_transfer_straddling_segment_is_refused() {
    g9_goldens_case("transfer").await;
}
#[tokio::test]
async fn db_l8_g9_binding_alarms_are_durable_and_deduplicated() {
    g9_goldens_case("alarms").await;
}
#[tokio::test]
async fn db_l8_g9_tombstones_expire_without_replay() {
    g9_goldens_case("retention").await;
}
#[tokio::test]
async fn db_l8_g9_mixed_retention_closes_generation() {
    g9_goldens_case("retention_mixed").await;
}
#[tokio::test]
async fn db_g9_replay_issues_and_reconciles_one_intent() {
    g9_goldens_case("replay_lifecycle").await;
}
#[tokio::test]
async fn db_g9_replay_fences_pending_and_read_but_preserves_receipt_retries() {
    g9_goldens_case("replay_fences").await;
}
async fn g9_goldens_case(regression: &str) {
    let started = std::time::Instant::now();
    let db = Database::new().await.expect("real PostgreSQL is required");
    let contract = include_str!(
        "../../../../docs/contracts/OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md"
    );
    let golden = |needle: &str| {
        contract
            .lines()
            .find(|line| line.starts_with('{') && line.contains(needle))
            .unwrap()
            .as_bytes()
            .to_vec()
    };
    // Records older than 90 days are refused, so move the golden records to the
    // last hour and keep their start, drop and end intervals.
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let recent = |record: Vec<u8>| {
        let moved = [1793836800_i64, 1793836830, 1793836860].iter().fold(
            String::from_utf8(record.clone()).unwrap(),
            |text, at| {
                let moved = now - 3600 + at - 1793836860;
                text.replace(&format!("\"{at}\""), &format!("\"{moved}\""))
            },
        );
        assert_ne!(moved.as_bytes(), record, "golden record times changed");
        moved.into_bytes()
    };
    let segment = recent(golden("\"record_kind\":\"HUNT_SEGMENT\""));
    let drop = recent(golden("\"record_kind\":\"RARE_DROP\""));
    let intent = golden("\"command\":\"ReplayGameJournalRecords\"");
    let account = "019a5000-0000-7000-8000-000000000002";
    let generation = "019a5000-0000-7000-8000-000000000001";
    let character = "019a5000-0000-7000-8000-000000000005";
    let world = "019a5000-0000-7000-8000-000000000006";
    let san = "sessions.oteryn.internal";
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1::uuid,'g9@example.test','x','active','en')").bind(account).execute(&db.pool).await.unwrap();
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='test',complete_through=floor(extract(epoch FROM statement_timestamp()))::bigint,observed_at=floor(extract(epoch FROM statement_timestamp()))::bigint WHERE id=1").execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1::uuid,'test','1','1',0,decode(repeat('00',32),'hex'))").bind(account).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1::uuid,$2::uuid,$3::uuid,'G9 Fixture','AVAILABLE')").bind(account).bind(character).bind(world).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at) VALUES($1::uuid,$2::uuid,$3::uuid,1,1,1,1,1,to_timestamp(1793836700))").bind(character).bind(account).bind(world).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO pd_g9_streams(source_authority,account_id,stream_generation,admitted) VALUES('game.test',$1::uuid,$2::uuid,true)").bind(account).bind(generation).execute(&db.pool).await.unwrap();
    for key in ["vocation:knight", "place:cave", "item:ruby", "rarity:rare"] {
        sqlx::query("INSERT INTO pd_g9_catalogue_keys VALUES('game.test','fixture.v1',$1)")
            .bind(key)
            .execute(&db.pool)
            .await
            .unwrap();
    }
    let settings: Values = [
        ("OTERYN_ENV", "testing"),
        (sessions::IDENTITY, san),
        ("PORTAL_PLAYERDATA_G9_INGEST_ENABLED", "true"),
        ("PORTAL_PLAYERDATA_G9_REPLAY_COMMANDS_ENABLED", "true"),
        ("PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY", "game.test"),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), v.into()))
    .collect();
    let app = db.app(&settings).await;
    let accepted = br#"{"contract_version":1,"result":"accepted"}"#.to_vec();
    if regression == "all" {
        for (path, valid) in [
            (
                sessions::RECORDS,
                String::from_utf8(segment.clone()).unwrap(),
            ),
            (
                sessions::COMMANDS[0],
                String::from_utf8(G9_PENDING.to_vec()).unwrap(),
            ),
            (
                sessions::COMMANDS[1],
                g9_read("019a5000-0000-7000-8000-000000000001"),
            ),
            (
                sessions::COMMANDS[2],
                g9_receipt(
                    "019a5000-0000-7000-8000-000000000001",
                    &intent,
                    "1793836800",
                ),
            ),
        ] {
            let bad = r#"{"source_authority":"wrong.test"}"#;
            assert_eq!(
                call(&app, san, path, bad.as_bytes()).await,
                (StatusCode::BAD_REQUEST, Vec::new()),
                "{path}"
            );
            let wrong_source = valid.replace(
                r#""source_authority":"game.test""#,
                r#""source_authority":"wrong.test""#,
            );
            assert_ne!(valid, wrong_source);
            assert_eq!(
                call(&app, san, path, wrong_source.as_bytes()).await,
                (StatusCode::UNAUTHORIZED, Vec::new()),
                "{path}"
            );
        }
    }
    if regression == "replay_lifecycle" {
        g9_replay_lifecycle(&db, &app, &settings, san, &segment, &drop, &intent).await;
        db.finish().await;
        return;
    }
    if regression == "replay_fences" {
        g9_replay_fences(&db, &app, san, account, &intent).await;
        db.finish().await;
        return;
    }
    let mut ingest_settings = settings.clone();
    ingest_settings.remove("PORTAL_PLAYERDATA_G9_REPLAY_COMMANDS_ENABLED");
    let ingest_only = db.app(&ingest_settings).await;
    if matches!(regression, "all" | "orphan") {
        // L8-001: a sealed unrelated segment cannot resolve an orphan drop.
        let orphan = String::from_utf8(drop.clone()).unwrap().replace(
            "019a5000-0000-7000-8000-000000000004",
            "019a5000-0000-7000-8000-000000000044",
        );
        let empty_segment = String::from_utf8(segment.clone())
            .unwrap()
            .replace("\"rare_drop_count\":1", "\"rare_drop_count\":0");
        assert_ne!(orphan.as_bytes(), drop);
        assert_ne!(empty_segment.as_bytes(), segment);
        assert_eq!(
            call(&ingest_only, san, sessions::RECORDS, orphan.as_bytes())
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            call(
                &ingest_only,
                san,
                sessions::RECORDS,
                empty_segment.as_bytes()
            )
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(
            db.count("SELECT count(*) FROM pd_g9_records WHERE resolved")
                .await,
            0
        );
        assert_eq!(
            db.count("SELECT applied_through::bigint FROM pd_g9_streams")
                .await,
            0
        );
        sqlx::query("DELETE FROM pd_g9_records")
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE pd_g9_streams SET highest_seen=0,stored_through=0,applied_through=0")
            .execute(&db.pool)
            .await
            .unwrap();
    }
    if matches!(regression, "all" | "transfer") {
        // L8-002: the authoritative cut lies inside this otherwise valid segment.
        let parsed: serde_json::Value = serde_json::from_slice(&segment).unwrap();
        let start = parsed["record"]["started_at"]
            .as_str()
            .unwrap()
            .parse::<i64>()
            .unwrap();
        let end = parsed["record"]["ended_at"]
            .as_str()
            .unwrap()
            .parse::<i64>()
            .unwrap();
        let transfer = Uuid::now_v7().to_string();
        let receipt = serde_json::json!({"outcome":"COMMITTED","result_code":"CHAR_CMD_OK","from_account_id":MODERATOR,"to_account_id":account,"character_revision":"2","from_projection_revision":"1","to_projection_revision":"2","projection_epoch":"1","recovery_generation":"1","decided_at":((start+end)/2).to_string()}).to_string();
        sqlx::query("UPDATE pd_ownership_baselines SET account_id=$1::uuid")
            .bind(MODERATOR)
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE account_character_snapshots SET projection_revision='2' WHERE account_id=$1::uuid").bind(account).execute(&db.pool).await.unwrap();
        // The seller's publication covers the transfer cut, so ownership is
        // proven and the refusal below is the straddle, not missing evidence.
        sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1::uuid,'test','1','1',0,decode(repeat('00',32),'hex'))").bind(MODERATOR).execute(&db.pool).await.unwrap();
        sqlx::query("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json,receipt_json,state) VALUES($1::uuid,$1::uuid,$1,'TransferCharacterOwnership',$2::uuid,$3::uuid,json_build_object('character_id',$4::text)::text,'',$5,'TERMINAL')")
        .bind(&transfer).bind(MODERATOR).bind(account).bind(character).bind(receipt).execute(&db.pool).await.unwrap();
        let straddling = String::from_utf8(segment.clone()).unwrap().replace(
            "\"character_revision\":\"1\"",
            "\"character_revision\":\"2\"",
        );
        assert_eq!(
            call(&ingest_only, san, sessions::RECORDS, straddling.as_bytes())
                .await
                .0,
            StatusCode::CONFLICT
        );
        assert_eq!(db.count("SELECT count(*) FROM pd_g9_records").await, 0);
        assert_eq!(db.count("SELECT highest_seen::bigint+stored_through::bigint+applied_through::bigint FROM pd_g9_streams").await, 0);
        sqlx::query("DELETE FROM character_commands WHERE id=$1::uuid")
            .bind(transfer)
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE pd_ownership_baselines SET account_id=$1::uuid")
            .bind(account)
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE account_character_snapshots SET projection_revision='1' WHERE account_id=$1::uuid").bind(account).execute(&db.pool).await.unwrap();
    }
    // Out-of-order delivery stores evidence but cannot claim a contiguous prefix.
    assert_eq!(
        call(&ingest_only, san, sessions::RECORDS, &drop).await,
        (StatusCode::OK, accepted.clone())
    );
    let stored: String = sqlx::query_scalar("SELECT stored_through::text FROM pd_g9_streams")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(stored, "0");
    for bytes in [&segment, &drop, &segment] {
        assert_eq!(
            call(&ingest_only, san, sessions::RECORDS, bytes).await,
            (StatusCode::OK, accepted.clone())
        );
    }
    let stored: String = sqlx::query_scalar("SELECT stored_through::text FROM pd_g9_streams")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(stored, "2");
    let applied: String = sqlx::query_scalar("SELECT applied_through::text FROM pd_g9_streams")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(applied, "2");
    sqlx::query("UPDATE pd_g9_streams SET admitted=false")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        call(&ingest_only, san, sessions::RECORDS, &segment).await.0,
        StatusCode::OK
    );
    let late = String::from_utf8(segment.clone())
        .unwrap()
        .replace("\"source_revision\":\"1\"", "\"source_revision\":\"3\"");
    assert_eq!(
        call(&ingest_only, san, sessions::RECORDS, late.as_bytes())
            .await
            .0,
        StatusCode::CONFLICT
    );
    sqlx::query("UPDATE pd_g9_streams SET admitted=true")
        .execute(&db.pool)
        .await
        .unwrap();
    sessions::enqueue(&db.pool, "game.test", &intent)
        .await
        .unwrap();
    if matches!(regression, "all" | "alarms") {
        let changed_intent = String::from_utf8(intent.clone())
            .unwrap()
            .replace("\"source_revision\":\"1\"", "\"source_revision\":\"2\"");
        assert_ne!(changed_intent.as_bytes(), intent);
        for _ in 0..2 {
            assert_eq!(
                sessions::enqueue(&db.pool, "game.test", changed_intent.as_bytes()).await,
                Err(StatusCode::CONFLICT)
            );
        }
        assert_eq!(
            db.count(
                "SELECT count(*) FROM audit_log WHERE action='ops.playerdata_binding_conflict'"
            )
            .await,
            1
        );
    }
    let pending=br#"{"contract_version":1,"operation":"ListPendingGameJournalCommandsV1","source_authority":"game.test","after_source_revision":"0","after_operation_id":"00000000-0000-0000-0000-000000000000","max_entries":32}"#;
    assert_eq!(call(&app,san,sessions::COMMANDS[0],pending).await,(StatusCode::OK,br#"{"contract_version":1,"entries":[{"operation_id":"019a5000-0000-7000-8000-000000000009","source_revision":"1"}]}"#.to_vec()));
    let read=br#"{"contract_version":1,"operation":"ReadGameJournalCommandIntentV1","source_authority":"game.test","issuer_authority":"OTERYN_PLATFORM_GAME_JOURNAL","operation_id":"019a5000-0000-7000-8000-000000000009"}"#;
    assert_eq!(
        call(&app, san, sessions::COMMANDS[1], read).await,
        (StatusCode::OK, intent.clone())
    );
    let digest: String = Sha256::digest(&intent)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let receipt = format!(
        r#"{{"contract_version":1,"operation":"PublishGameJournalCommandReceiptV1","source_authority":"game.test","issuer_authority":"OTERYN_PLATFORM_GAME_JOURNAL","operation_id":"019a5000-0000-7000-8000-000000000009","binding_digest":"{digest}","outcome":"COMMITTED","result_code":"JOURNAL_REPLAY_QUEUED","decided_at":"1793836950"}}"#
    );
    for _ in 0..2 {
        assert_eq!(
            call(&app, san, sessions::COMMANDS[2], receipt.as_bytes()).await,
            (StatusCode::OK, accepted.clone())
        );
    }
    let changed = receipt.replace("1793836950", "1793836951");
    assert_eq!(
        call(&app, san, sessions::COMMANDS[2], changed.as_bytes())
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(&app, san, sessions::COMMANDS[0], pending).await,
        (
            StatusCode::OK,
            br#"{"contract_version":1,"entries":[]}"#.to_vec()
        )
    );
    let conflict = String::from_utf8(segment.clone()).unwrap().replace(
        "\"experience_gained\":\"100\"",
        "\"experience_gained\":\"101\"",
    );
    assert_eq!(
        call(&app, san, sessions::RECORDS, conflict.as_bytes())
            .await
            .0,
        StatusCode::CONFLICT
    );
    if matches!(regression, "all" | "alarms") {
        for _ in 0..2 {
            assert_eq!(
                call(&app, san, sessions::RECORDS, conflict.as_bytes())
                    .await
                    .0,
                StatusCode::CONFLICT
            );
            assert_eq!(
                call(&app, san, sessions::COMMANDS[2], changed.as_bytes())
                    .await
                    .0,
                StatusCode::CONFLICT
            );
        }
        let wrong_binding = receipt.replace(&digest, &"0".repeat(64));
        for _ in 0..2 {
            assert_eq!(
                call(&app, san, sessions::COMMANDS[2], wrong_binding.as_bytes())
                    .await
                    .0,
                StatusCode::CONFLICT
            );
        }
        assert_eq!(
            db.count(
                "SELECT count(*) FROM audit_log WHERE action='ops.playerdata_binding_conflict'"
            )
            .await,
            3
        );
        // Same non-null fields consumed by the durable operator alert reader.
        let alerts: Vec<(String,String,String)> = sqlx::query_as("SELECT after->>'authority',after->>'family',after->>'record_id' FROM audit_log WHERE action='ops.playerdata_binding_conflict'").fetch_all(&db.pool).await.unwrap();
        assert_eq!(alerts.len(), 3);
        assert!(
            alerts
                .iter()
                .all(|(authority, family, reference)| authority == "game.test"
                    && family == "G9"
                    && reference.len() == 64)
        );
        let original: Vec<u8> =
            sqlx::query_scalar("SELECT canonical_bytes FROM pd_g9_records WHERE source_revision=1")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(original, segment);
        let original: Vec<u8> = sqlx::query_scalar("SELECT receipt FROM pd_g9_commands")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(original, receipt.as_bytes());
    }
    let fenced = String::from_utf8(segment.clone())
        .unwrap()
        .replace(generation, "019a5000-0000-7000-8000-000000000099");
    assert_eq!(
        call(&app, san, sessions::RECORDS, fenced.as_bytes())
            .await
            .0,
        StatusCode::CONFLICT
    );
    for (path, limit) in [
        (sessions::RECORDS, 1048576),
        (sessions::COMMANDS[0], 512),
        (sessions::COMMANDS[1], 512),
        (sessions::COMMANDS[2], 1024),
    ] {
        assert_eq!(
            call(&app, san, path, &vec![b'x'; limit + 1]).await.0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            call(&app, STRANGER, path, &vec![b'x'; limit + 1]).await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(db.count("SELECT count(*) FROM pd_g9_records").await, 2);
    if matches!(regression, "all" | "retention") {
        // L8-007: retain until 120 days after the later purge, then drop digests.
        sqlx::query("UPDATE pd_g9_records SET canonical_bytes=NULL,record=NULL,purged_at=floor(extract(epoch FROM clock_timestamp()))::bigint-120*86400+3600").execute(&db.pool).await.unwrap();
        oteryn_playerdata::retention::Retention(db.pool.clone())
            .expire_batch()
            .await
            .unwrap();
        assert_eq!(db.count("SELECT count(*) FROM pd_g9_records").await, 2);
        sqlx::query("UPDATE pd_g9_records SET purged_at=purged_at-7200")
            .execute(&db.pool)
            .await
            .unwrap();
        oteryn_playerdata::retention::Retention(db.pool.clone())
            .expire_batch()
            .await
            .unwrap();
        assert_eq!(db.count("SELECT count(*) FROM pd_g9_records").await, 0);
        sqlx::query("UPDATE pd_g9_streams SET conflicted=false")
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(
            call(&app, san, sessions::RECORDS, &segment).await.0,
            StatusCode::CONFLICT
        );
    }
    if regression == "retention_mixed" {
        sqlx::query("UPDATE pd_g9_records SET canonical_bytes=NULL,record=NULL,purged_at=floor(extract(epoch FROM clock_timestamp()))::bigint-121*86400 WHERE source_revision=2").execute(&db.pool).await.unwrap();
        oteryn_playerdata::retention::Retention(db.pool.clone())
            .expire_batch()
            .await
            .unwrap();
        assert_eq!(db.count("SELECT count(*) FROM pd_g9_records").await, 1);
        assert_eq!(db.count("SELECT count(*) FROM pd_g9_streams WHERE blocked AND NOT admitted AND retention_floor=2 AND stored_through=2 AND applied_through=2").await, 1);
        sqlx::query("UPDATE pd_g9_streams SET conflicted=false")
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(
            call(&app, san, sessions::RECORDS, &drop).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(db.count("SELECT count(*) FROM pd_g9_records").await, 1);
    }
    db.finish().await;
    eprintln!(
        "PG g9_goldens_case/{regression} {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

const G9_PENDING: &[u8] = br#"{"contract_version":1,"operation":"ListPendingGameJournalCommandsV1","source_authority":"game.test","after_source_revision":"0","after_operation_id":"00000000-0000-0000-0000-000000000000","max_entries":32}"#;
const G9_EMPTY: &[u8] = br#"{"contract_version":1,"entries":[]}"#;

fn g9_read(operation: &str) -> String {
    format!(
        r#"{{"contract_version":1,"operation":"ReadGameJournalCommandIntentV1","source_authority":"game.test","issuer_authority":"OTERYN_PLATFORM_GAME_JOURNAL","operation_id":"{operation}"}}"#
    )
}

fn g9_receipt(operation: &str, intent: &[u8], decided_at: &str) -> String {
    let digest: String = Sha256::digest(intent)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!(
        r#"{{"contract_version":1,"operation":"PublishGameJournalCommandReceiptV1","source_authority":"game.test","issuer_authority":"OTERYN_PLATFORM_GAME_JOURNAL","operation_id":"{operation}","binding_digest":"{digest}","outcome":"COMMITTED","result_code":"JOURNAL_REPLAY_QUEUED","decided_at":"{decided_at}"}}"#
    )
}

async fn g9_replay_lifecycle(
    db: &Database,
    app: &Router,
    settings: &Values,
    san: &str,
    segment: &[u8],
    drop: &[u8],
    golden_intent: &[u8],
) {
    let mut disabled = settings.clone();
    disabled.remove("PORTAL_PLAYERDATA_G9_REPLAY_COMMANDS_ENABLED");
    let ingest_only = db.app(&disabled).await;
    assert_eq!(
        call(&ingest_only, san, sessions::RECORDS, drop).await.0,
        StatusCode::OK
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_g9_commands").await, 0);
    assert_eq!(
        call(&ingest_only, san, sessions::COMMANDS[0], G9_PENDING)
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );

    let (first, second) = tokio::join!(
        call(app, san, sessions::RECORDS, drop),
        call(app, san, sessions::RECORDS, drop)
    );
    assert_eq!(first.0, StatusCode::OK);
    assert_eq!(second.0, StatusCode::OK);
    assert_eq!(db.count("SELECT count(*) FROM pd_g9_commands").await, 1);
    let (status, page) = call(app, san, sessions::COMMANDS[0], G9_PENDING).await;
    assert_eq!(status, StatusCode::OK);
    let page: serde_json::Value = serde_json::from_slice(&page).unwrap();
    let operation = page["entries"][0]["operation_id"].as_str().unwrap();
    let read = g9_read(operation);
    let (status, intent) = call(app, san, sessions::COMMANDS[1], read.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    let parsed: serde_json::Value = serde_json::from_slice(&intent).unwrap();
    let issued = parsed["issued_at"].as_str().unwrap();
    let expiry = (issued.parse::<u64>().unwrap() + 300).to_string();
    let expected = String::from_utf8(golden_intent.to_vec())
        .unwrap()
        .replace("019a5000-0000-7000-8000-000000000009", operation)
        .replace(r#""through_revision":"2""#, r#""through_revision":"1""#)
        .replace("1793836900", issued)
        .replace("1793837200", &expiry);
    assert_eq!(intent, expected.as_bytes());
    assert_eq!(
        call(app, san, sessions::RECORDS, drop).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(app, san, sessions::COMMANDS[1], read.as_bytes())
            .await
            .1,
        intent
    );

    let receipt = g9_receipt(operation, &intent, issued);
    assert_eq!(
        call(app, san, sessions::COMMANDS[2], receipt.as_bytes())
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        call(app, san, sessions::COMMANDS[0], G9_PENDING).await.1,
        G9_EMPTY
    );
    assert_eq!(
        db.count("SELECT applied_through::bigint FROM pd_g9_streams")
            .await,
        0
    );
    assert_eq!(
        db.count("SELECT count(*) FROM pd_g9_commands WHERE reconciled_at IS NOT NULL")
            .await,
        0
    );
    assert_eq!(
        call(app, san, sessions::RECORDS, segment).await.0,
        StatusCode::OK
    );
    assert_eq!(
        db.count("SELECT applied_through::bigint FROM pd_g9_streams")
            .await,
        2
    );
    assert_eq!(
        db.count("SELECT count(*) FROM pd_g9_commands WHERE reconciled_at IS NOT NULL")
            .await,
        1
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_g9_commands").await, 1);
    // A second gap starts at the new prefix and requests at most 10,000 records.
    let far_drop = String::from_utf8(drop.to_vec())
        .unwrap()
        .replace(r#""source_revision":"2""#, r#""source_revision":"10004""#)
        .replace(
            "019a5000-0000-7000-8000-000000000003",
            "019a5000-0000-7000-8000-000000000033",
        )
        .replace(
            "019a5000-0000-7000-8000-000000000004",
            "019a5000-0000-7000-8000-000000000034",
        )
        .replace(
            "019a5000-0000-7000-8000-000000000008",
            "019a5000-0000-7000-8000-000000000038",
        );
    assert_eq!(
        call(app, san, sessions::RECORDS, far_drop.as_bytes())
            .await
            .0,
        StatusCode::OK
    );
    let (next_operation, next_intent): (Uuid, Vec<u8>) =
        sqlx::query_as("SELECT operation_id,intent FROM pd_g9_commands WHERE source_revision=2")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let next: serde_json::Value = serde_json::from_slice(&next_intent).unwrap();
    assert_eq!(next["from_revision"], "3");
    assert_eq!(next["through_revision"], "10002");
    let rejected = g9_receipt(
        &next_operation.to_string(),
        &next_intent,
        next["issued_at"].as_str().unwrap(),
    )
    .replace("COMMITTED", "REJECTED")
    .replace("JOURNAL_REPLAY_QUEUED", "JOURNAL_RANGE_UNAVAILABLE");
    assert_eq!(
        call(app, san, sessions::COMMANDS[2], rejected.as_bytes())
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        call(app, san, sessions::RECORDS, far_drop.as_bytes())
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(db.count("SELECT count(*) FROM pd_g9_commands").await, 2);
    assert_eq!(
        db.count("SELECT count(*) FROM pd_g9_commands WHERE reconciled_at IS NOT NULL")
            .await,
        1
    );
}

async fn g9_replay_fences(db: &Database, app: &Router, san: &str, account: &str, intent: &[u8]) {
    let committed = "019a5000-0000-7000-8000-000000000009";
    let pending = "019a5000-0000-7000-8000-000000000019";
    sessions::enqueue(&db.pool, "game.test", intent)
        .await
        .unwrap();
    let other = String::from_utf8(intent.to_vec())
        .unwrap()
        .replace(committed, pending)
        .replace(r#""source_revision":"1""#, r#""source_revision":"2""#);
    sessions::enqueue(&db.pool, "game.test", other.as_bytes())
        .await
        .unwrap();
    let read = g9_read(pending);
    let receipt = g9_receipt(committed, intent, "1793836950");
    assert_eq!(
        call(app, san, sessions::COMMANDS[1], read.as_bytes())
            .await
            .1,
        other.as_bytes()
    );
    assert_eq!(
        call(app, san, sessions::COMMANDS[2], receipt.as_bytes())
            .await
            .0,
        StatusCode::OK
    );

    for (fence, clear) in [
        (
            "UPDATE pd_g9_streams SET admitted=false",
            "UPDATE pd_g9_streams SET admitted=true",
        ),
        (
            "INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation) VALUES(uuidv7(),'{}','00000000000000000002')",
            "UPDATE character_restore_notices SET acknowledged_at=now()",
        ),
        ("SELECT 1", "DELETE FROM character_restore_notices"),
        (
            "INSERT INTO pd_erasure_jobs(account_id) SELECT account_id::text FROM pd_g9_streams",
            "DELETE FROM pd_erasure_jobs",
        ),
        (
            "INSERT INTO pd_deleted_scopes(scope_digest,deleted_ms,expires_ms) SELECT sha256(convert_to('13:deleted-scope|36:'||account_id||'|-','UTF8')),0,9223372036854775807 FROM pd_g9_streams",
            "DELETE FROM pd_deleted_scopes",
        ),
        (
            "UPDATE pd_g9_streams SET conflicted=true",
            "UPDATE pd_g9_streams SET conflicted=false",
        ),
        (
            "UPDATE pd_g9_streams SET blocked=true",
            "UPDATE pd_g9_streams SET blocked=false",
        ),
    ] {
        sqlx::query(fence).execute(&db.pool).await.unwrap();
        assert_eq!(
            call(app, san, sessions::COMMANDS[0], G9_PENDING).await,
            (StatusCode::OK, G9_EMPTY.to_vec()),
            "{fence}"
        );
        assert_eq!(
            call(app, san, sessions::COMMANDS[1], read.as_bytes())
                .await
                .0,
            StatusCode::NOT_FOUND,
            "{fence}"
        );
        assert_eq!(
            call(app, san, sessions::COMMANDS[2], receipt.as_bytes())
                .await
                .0,
            StatusCode::OK,
            "{fence}"
        );
        sqlx::query(clear).execute(&db.pool).await.unwrap();
    }
    assert_eq!(
        call(app, san, sessions::COMMANDS[1], read.as_bytes())
            .await
            .0,
        StatusCode::OK
    );
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1::uuid")
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        call(app, san, sessions::COMMANDS[1], read.as_bytes())
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn l8_composed_refusals_preserve_wire_and_cache() {
    let started = std::time::Instant::now();
    let pool = oteryn_db::lazy_pool("postgres://unused@127.0.0.1/unused").unwrap();
    let mut values = values();
    values.insert(PREMIUM_IDENTITY.into(), STORE.into());
    let coins = oteryn_wallet::wire::router(
        Ledger::new(
            pool.clone(),
            WalletFlags { enabled: true },
            Funding,
            Funding,
            Funding,
        ),
        oteryn_wallet::wire::Flags {
            transfers: true,
            market: true,
        },
        IdentityMap::new(vec![Binding {
            identity: Identity::san(STORE).unwrap(),
            group: "game-coins".into(),
        }])
        .unwrap(),
    );
    let app = Routes::configured(pool, &values, oteryn_core::Environment::Testing)
        .await
        .mount(coins);
    for (path, cache, expected) in [
        (
            "/internal/v1/coins/transfers",
            "no-store",
            br#"{"result":"unavailable"}"#.as_slice(),
        ),
        (
            "/internal/v1/coins/market/offers",
            "no-store",
            br#"{"result":"unavailable"}"#.as_slice(),
        ),
        (
            "/internal/v1/game-auth/character-commands/pending",
            "no-store, private",
            b"".as_slice(),
        ),
        (
            oteryn_playerdata::sessions::RECORDS,
            "no-store",
            b"".as_slice(),
        ),
        (
            "/internal/v1/game-auth/game-restore/notice",
            "no-store, private",
            b"".as_slice(),
        ),
        (
            "/internal/v2/game-auth/character-services/state",
            "no-store, private",
            b"".as_slice(),
        ),
        (
            "/internal/v1/game-auth/character-bootstrap-intents/read",
            "no-store, private",
            b"".as_slice(),
        ),
        (
            "/internal/v1/products-entitlements/premium-snapshots/read",
            "no-store, private",
            b"".as_slice(),
        ),
        (
            "/internal/v1/products-entitlements/loyalty-snapshots/read",
            "no-store, private",
            b"".as_slice(),
        ),
        (
            "/internal/v1/products-entitlements/profile-b/authority/read",
            "no-store, private",
            b"".as_slice(),
        ),
        (
            "/internal/v1/products-entitlements/store/operations/pending",
            "no-store",
            b"".as_slice(),
        ),
        (
            "/internal/v1/products-entitlements/store/purchases",
            "no-store",
            b"".as_slice(),
        ),
        (
            "/internal/v1/playerdata/progress/record",
            "no-store",
            b"".as_slice(),
        ),
        (
            "/internal/v2/game-public/character-online-session",
            "no-store, private",
            b"".as_slice(),
        ),
        (
            "/internal/v2/game-public/watermark",
            "private, no-store, max-age=0",
            b"".as_slice(),
        ),
    ] {
        for san in [STORE, STRANGER] {
            let client = VerifiedClient::from_verified_tls13_http11(Identity::san(san).unwrap());
            let scoped = crate::internal_tls::scoped(
                app.clone(),
                Some(client),
                None,
                "127.0.0.1:9".parse().unwrap(),
            );
            let response = scoped
                .oneshot(
                    axum::http::Request::post(path)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from("not json"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
            assert_eq!(response.headers()[header::CACHE_CONTROL], cache, "{path}");
            if path.contains("/coins/") {
                assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            }
            assert_eq!(
                to_bytes(response.into_body(), 4096).await.unwrap().as_ref(),
                expected
            );
        }
    }
    eprintln!(
        "l8_composed_refusals_preserve_wire_and_cache {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn w3_c06_001_production_watermark_dispatch_shared_publisher_budget() {
    let started = std::time::Instant::now();
    let db = Database::new().await.expect("PostgreSQL required");
    let mut config = values();
    for (key, value) in [
        ("PORTAL_PUBLIC_PROJECTIONS_ENABLED", "true"),
        ("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY", "oteryn:game:primary"),
        ("PORTAL_STATS_WORLD_TOTALS_ENABLED", "true"),
        ("PORTAL_G4_SKILLS_INGEST_ENABLED", "true"),
        (PUBLIC_IDENTITY, "public.oteryn.internal"),
    ] {
        config.insert(key.into(), value.into());
    }
    config.insert("APP_ENV".into(), "testing".into());
    let routes =
        Routes::configured(db.pool.clone(), &config, super::tests::environment(&config)).await;
    let identities = Arc::new(
        IdentityMap::new(vec![Binding {
            identity: Identity::san("public.oteryn.internal").unwrap(),
            group: "game-public".into(),
        }])
        .unwrap(),
    );
    let guild = oteryn_community::guilds::ingest_router(
        db.pool.clone(),
        identities.clone(),
        oteryn_community::guilds::IngestConfig {
            enabled: true,
            source_authority: "oteryn:game:primary".into(),
        },
    );
    let house = oteryn_community::houses::router(
        db.pool.clone(),
        identities.clone(),
        Arc::new(oteryn_community::houses::DenyOwners),
        oteryn_community::houses::Config {
            ingest: oteryn_community::ingest::Config {
                enabled: true,
                source_authority: "oteryn:game:primary".into(),
            },
            serving_enabled: false,
        },
    );
    let deaths = oteryn_community::deaths::ingest_router(
        db.pool.clone(),
        identities.clone(),
        oteryn_community::deaths::IngestConfig {
            enabled: true,
            source_authority: "oteryn:game:primary".into(),
            requests_per_minute: 6000,
        },
    );
    let daily = oteryn_community::today::router(
        db.pool.clone(),
        identities,
        oteryn_community::today::Config::default(),
    );
    let app = routes.mount(oteryn_community::v2_watermark::router(
        deaths, guild, house, daily,
    ));
    // Fill all but the last slot, then consume the last slot through the guild dispatcher.
    let mut publisher = vec![1, u8::try_from("public.oteryn.internal".len()).unwrap()];
    publisher.extend_from_slice("public.oteryn.internal".as_bytes());
    sqlx::query("INSERT INTO community_ingest_budgets(publisher,route,admitted_at) SELECT $1,'v2/watermark',array_fill(extract(epoch FROM clock_timestamp())::double precision,ARRAY[5999])").bind(publisher).execute(&db.pool).await.unwrap();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    for (family, expected) in [
        ("guild", StatusCode::OK),
        ("house", StatusCode::TOO_MANY_REQUESTS),
        ("character_deaths", StatusCode::TOO_MANY_REQUESTS),
        ("character_skills", StatusCode::TOO_MANY_REQUESTS),
        ("world_daily_kills", StatusCode::TOO_MANY_REQUESTS),
    ] {
        let body = format!(
            r#"{{"contract_version":2,"operation":"PublishPublicProjectionWatermarkV2","source_authority":"oteryn:game:primary","family":"{family}","projection_epoch":"1","complete_through":"{now}","observed_at":"{now}"}}"#
        );
        let (status, _) = call(
            &app,
            "public.oteryn.internal",
            oteryn_community::v2_watermark::PATH,
            body.as_bytes(),
        )
        .await;
        assert_eq!(status, expected, "{family}");
    }
    db.finish().await;
    eprintln!(
        "w3_c06_001_production_watermark_dispatch_shared_publisher_budget {:?}",
        started.elapsed()
    );
}

const NATIVE_CLIENT: &str = "native-commerce-test";
const NATIVE_REDIRECT: &str = "http://127.0.0.1:5791/callback";
const NATIVE_OAUTH: &str = r#"{"enabled":true,"clients":[{"client_id":"native-commerce-test","redirect_uris":["http://127.0.0.1:5791/callback"]}]}"#;

async fn native_token(db: &Database, scope: &str) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use oteryn_gameauth::oauth;
    let mut config: oauth::Config = serde_json::from_str(NATIVE_OAUTH).unwrap();
    // oauth::Config::scope gates the ticket used as a wrong-scope control.
    config.game_ticket_enabled = true;
    let verifier = "n".repeat(43);
    let code = oauth::authorize(
        &db.pool,
        &config,
        Uuid::parse_str(ACCOUNT).unwrap(),
        &oauth::Authorization {
            response_type: "code".into(),
            client_id: NATIVE_CLIENT.into(),
            redirect_uri: NATIVE_REDIRECT.into(),
            scope: scope.into(),
            state: "native-commerce-test-state".into(),
            code_challenge: URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
            code_challenge_method: "S256".into(),
        },
    )
    .await
    .unwrap();
    oauth::exchange(
        &db.pool,
        &config,
        &oauth::TokenRequest {
            grant_type: "authorization_code".into(),
            client_id: NATIVE_CLIENT.into(),
            redirect_uri: NATIVE_REDIRECT.into(),
            code,
            code_verifier: verifier,
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .access_token
}

fn intent_envelope(
    request: Value,
    options: impl IntoIterator<Item = (&'static str, Value)>,
) -> Vec<u8> {
    let mut fields = vec![("request".to_owned(), request)];
    fields.extend(
        options
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value)),
    );
    canonical::encode(&Value::Object(fields)).unwrap()
}

fn issued(reply: (StatusCode, Vec<u8>), route: &str) -> Value {
    assert_eq!(
        reply.0,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&reply.1)
    );
    let response = decode(&reply.1);
    assert_eq!(response.get("path"), Some(&text(route)));
    response.get("request").unwrap().clone()
}

fn store_quote_v2(db: &Database, id: Uuid) -> Value {
    let mut quote = decode(&request(&db.revision, Some(&id.to_string())));
    set(&mut quote, "contract_version", Value::Unsigned(2));
    set(&mut quote, "operation", text("PurchaseStoreOfferV2"));
    quote
}

fn configure_store_v2(db: &Database, config: &mut Values) -> String {
    let quote = store_quote_v2(db, Uuid::now_v7());
    let Some(Value::String(world)) = quote.get("world_id") else {
        panic!("missing quote world");
    };
    config.insert("OTERYN_COINS_V2_WIRE".into(), "true".into());
    config.insert(
        "PRODUCTS_ENTITLEMENTS_STORE_V2_CAPABILITY".into(),
        serde_json::json!({
            "contract_version": 2,
            "peer_identity": STORE,
            "source_authority": SOURCE,
            "world_id": world,
            "catalog_revision": db.revision,
        })
        .to_string(),
    );
    format!("oteryn.store.maturity.v2/{world}/{}", db.revision)
}

async fn assert_store_delivery_version(
    db: &Database,
    app: &Router,
    capability: &str,
    answer: &[u8],
) -> Vec<u8> {
    use oteryn_store::delivery::http::{PENDING_PATH, READ_PATH, RECEIPT_PATH, RECONCILE_PATH};
    let answer = decode(answer);
    let Some(Value::Array(units)) = answer.get("units") else {
        panic!("missing units");
    };
    let id = units[0].get("delivery_operation_id").unwrap();
    let Value::String(operation) = id else {
        panic!("missing delivery ID");
    };
    let intent_bytes: Vec<u8> =
        sqlx::query_scalar("SELECT intent_bytes FROM store_operations WHERE operation_id=$1")
            .bind(Uuid::parse_str(operation).unwrap())
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let intent = decode(&intent_bytes);
    for (path, name, fields) in [
        (PENDING_PATH, "pending-request.valid.json", "pending"),
        (RECONCILE_PATH, "reconcile-request.valid.json", "operations"),
    ] {
        let mut request = fixture(name);
        set(&mut request, "after_source_revision", text("0"));
        set(&mut request, "after_operation_id", text(Uuid::nil()));
        let response = call(app, STORE, path, &canonical::encode(&request).unwrap()).await;
        assert_eq!(response.0, StatusCode::OK);
        assert_eq!(decode(&response.1).get(fields), Some(&Value::Array(vec![])));

        let Value::String(operation) = request.get("operation").unwrap() else {
            panic!("missing operation");
        };
        let operation = operation.replace("V1", "V2");
        set(&mut request, "operation", text(operation));
        set(&mut request, "contract_version", Value::Unsigned(2));
        let v2_path = path.replace("/v1/", "/v2/");
        let body = canonical::encode(&request).unwrap();
        assert_eq!(
            call(app, STORE, &v2_path, &body).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let page = store_capability_call(app, STORE, &v2_path, &body, None, Some(capability)).await;
        assert_eq!(page.0, StatusCode::OK);
        let page = decode(&page.1);
        let Some(Value::Array(entries)) = page.get(fields) else {
            panic!("missing delivery page");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].get("operation_id"), Some(id));
    }

    let mut read = fixture("read-request.valid.json");
    set(&mut read, "operation_kind", text("DELIVER"));
    set(&mut read, "operation_id", id.clone());
    assert_eq!(
        call(app, STORE, READ_PATH, &canonical::encode(&read).unwrap())
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let mut receipt = fixture("receipt.deliver-item.committed.json");
    for field in [
        "operation_id",
        "account_id",
        "entitlement_id",
        "product_id",
        "product_version",
    ] {
        set(&mut receipt, field, intent.get(field).unwrap().clone());
    }
    set(
        &mut receipt,
        "delivered_quantity",
        intent.get("quantity").unwrap().clone(),
    );
    set(
        &mut receipt,
        "binding_digest",
        text(hex::encode(Sha256::digest(&intent_bytes))),
    );
    assert_eq!(
        call(
            app,
            STORE,
            RECEIPT_PATH,
            &canonical::encode(&receipt).unwrap()
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(db.count("SELECT count(*) FROM store_receipts").await, 0);

    assert_eq!(intent.get("contract_version"), Some(&Value::Unsigned(2)));
    set(&mut read, "contract_version", Value::Unsigned(2));
    set(&mut read, "operation", text("ReadStoreOperationIntentV2"));
    let read_path = READ_PATH.replace("/v1/", "/v2/");
    let read = canonical::encode(&read).unwrap();
    assert_eq!(
        store_capability_call(app, STORE, &read_path, &read, None, Some(capability)).await,
        (StatusCode::OK, intent_bytes)
    );
    set(&mut receipt, "contract_version", Value::Unsigned(2));
    set(
        &mut receipt,
        "operation",
        text("PublishStoreDeliveryReceiptV2"),
    );
    let receipt_path = RECEIPT_PATH.replace("/v1/", "/v2/");
    let receipt = canonical::encode(&receipt).unwrap();
    for _ in 0..2 {
        let reply =
            store_capability_call(app, STORE, &receipt_path, &receipt, None, Some(capability))
                .await;
        assert_eq!(
            reply,
            (
                StatusCode::OK,
                br#"{"contract_version":2,"result":"accepted"}"#.to_vec()
            )
        );
    }
    assert_eq!(db.count("SELECT count(*) FROM store_receipts").await, 1);
    let claim: Vec<u8> = sqlx::query_scalar(
        "SELECT intent_bytes FROM store_operations WHERE operation_kind='CLAIM'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        decode(&claim).get("contract_version"),
        Some(&Value::Unsigned(2))
    );
    receipt
}

#[tokio::test]
async fn db_mounted_native_store_v2_retains_funding_deadlines_after_proof_expiry() {
    const ISSUE: &str = "/internal/v2/products-entitlements/store/intents";
    const BUY: &str = "/internal/v2/products-entitlements/store/purchases";
    let db = Database::new().await.expect("PostgreSQL fixture required");
    let account = Uuid::parse_str(ACCOUNT).unwrap();
    let credit = Uuid::now_v7();
    db.wallet()
        .adjust(credit, account, 100, account, "test funding")
        .await
        .unwrap();
    let maturity: time::OffsetDateTime = sqlx::query_scalar(
        "INSERT INTO wallet_purchase_lots(purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
         SELECT $1,$2,$1,'test','capture','test:sandbox',true,t,t+interval '30 days',30,'test',100,100
         FROM (SELECT date_trunc('second', clock_timestamp()) t) clock RETURNING matures_at"
    ).bind(credit).bind(account).fetch_one(&db.pool).await.unwrap();
    let mut config = values();
    config.insert("PORTAL_OAUTH_CONFIG".into(), NATIVE_OAUTH.into());
    let capability = configure_store_v2(&db, &mut config);
    let app = db.app(&config).await;
    let token = native_token(&db, oteryn_gameauth::oauth::ACCOUNT_SERVICES_SCOPE).await;
    let mut stored = Vec::new();
    for (code, transferable, eligible_at) in [
        ("coins_pending_maturity", "0", maturity),
        (
            "outgoing_recovery_hold",
            "25",
            maturity - time::Duration::days(29),
        ),
    ] {
        if transferable == "25" {
            db.fund(25).await;
            sqlx::query(
                "INSERT INTO wallet_credential_holds(account_id,event_key,changed_at,hold_until)
                 VALUES($1,'test-hold',$2::timestamptz-interval '24 hours',$2)",
            )
            .bind(account)
            .bind(eligible_at)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        let id = Uuid::now_v7();
        let envelope = intent_envelope(store_quote_v2(&db, id), []);
        let payload = issued(
            store_capability_call(
                &app,
                STORE,
                ISSUE,
                &envelope,
                Some(&token),
                Some(&capability),
            )
            .await,
            BUY,
        );
        let request = canonical::encode(&payload).unwrap();
        let refusal =
            store_capability_call(&app, STORE, BUY, &request, None, Some(&capability)).await;
        assert_eq!(refusal.0, StatusCode::OK);
        let answer = decode(&refusal.1);
        assert_eq!(answer.get("result"), Some(&text(code)));
        assert_eq!(answer.get("transferable"), Some(&text(transferable)));
        let Some(Value::String(deadline)) = answer.get("eligible_at") else {
            panic!("missing eligibility deadline");
        };
        assert!(deadline.ends_with(".000000000Z"));
        assert_eq!(
            time::OffsetDateTime::parse(deadline, &time::format_description::well_known::Rfc3339)
                .unwrap(),
            eligible_at
        );
        stored.push((request, refusal));
    }
    assert_eq!(db.written().await, [0, 0, 0, 2, 0]);
    assert_eq!(db.available().await, 125);
    assert_eq!(
        db.count("SELECT count(*) FROM wallet_coin_wire_intents WHERE consumed_at IS NOT NULL")
            .await,
        0
    );

    let unemitted = intent_envelope(store_quote_v2(&db, Uuid::now_v7()), []);
    let unemitted = issued(
        store_capability_call(
            &app,
            STORE,
            ISSUE,
            &unemitted,
            Some(&token),
            Some(&capability),
        )
        .await,
        BUY,
    );
    let mut tx = db.pool.begin().await.unwrap();
    // Advance the fixture's proof expiry without simulating a renewal.
    sqlx::raw_sql(
        "ALTER TABLE wallet_coin_wire_intents DISABLE TRIGGER wallet_coin_wire_intent_renewal;
         UPDATE wallet_coin_wire_intents SET expires_at=clock_timestamp()-interval '1 second';
         ALTER TABLE wallet_coin_wire_intents ENABLE TRIGGER wallet_coin_wire_intent_renewal;",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let no_decision = canonical::encode(&unemitted).unwrap();
    assert_eq!(
        store_capability_call(&app, STORE, BUY, &no_decision, None, Some(&capability))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    for (request, refusal) in &stored {
        assert_eq!(
            store_capability_call(&app, STORE, BUY, request, None, Some(&capability)).await,
            *refusal
        );
    }
    let mut changed = decode(&stored[0].0);
    set(&mut changed, "quantity", Value::Unsigned(2));
    assert_eq!(
        store_capability_call(
            &app,
            STORE,
            BUY,
            &canonical::encode(&changed).unwrap(),
            None,
            Some(&capability)
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let Value::String(family) = unemitted.get("session_id").unwrap() else {
        panic!("missing OAuth family");
    };
    sqlx::query("UPDATE oauth_token_families SET revoked_at=clock_timestamp() WHERE id=$1")
        .bind(Uuid::parse_str(family).unwrap())
        .execute(&db.pool)
        .await
        .unwrap();
    for (request, _) in &stored {
        assert_eq!(
            store_capability_call(&app, STORE, BUY, request, None, Some(&capability))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(db.written().await, [0, 0, 0, 2, 0]);
    assert_eq!(db.available().await, 125);
    db.finish().await;
}

#[tokio::test]
async fn db_mounted_native_store_v2_requires_exact_live_capability() {
    const ISSUE: &str = "/internal/v2/products-entitlements/store/intents";
    const PURCHASE_V2: &str = "/internal/v2/products-entitlements/store/purchases";
    let db = Database::new().await.expect("PostgreSQL fixture required");
    db.fund(100).await;
    let token = native_token(&db, oteryn_gameauth::oauth::ACCOUNT_SERVICES_SCOPE).await;
    let ticket = native_token(&db, oteryn_gameauth::oauth::TICKET_SCOPE).await;
    let mut config = values();
    config.insert("PORTAL_OAUTH_CONFIG".into(), NATIVE_OAUTH.into());
    let disabled = db.app(&config).await;
    assert_eq!(
        call(&disabled, STORE, PURCHASE_V2, b"{}").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    config.insert("OTERYN_COINS_V2_WIRE".into(), "true".into());
    let unnegotiated = db.app(&config).await;
    let capability = configure_store_v2(&db, &mut config);
    let app = db.app(&config).await;
    let id = Uuid::now_v7();
    let original = store_quote_v2(&db, id);
    let envelope = intent_envelope(original.clone(), []);
    assert_eq!(
        store_capability_call(&app, STORE, ISSUE, &envelope, None, Some(&capability))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        store_capability_call(
            &app,
            STORE,
            ISSUE,
            &envelope,
            Some(&ticket),
            Some(&capability)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        store_capability_call(
            &app,
            STRANGER,
            ISSUE,
            &envelope,
            Some(&token),
            Some(&capability)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        store_capability_call(
            &app,
            STORE,
            PURCHASE_V2,
            &canonical::encode(&original).unwrap(),
            None,
            Some(&capability)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let stale_capability = capability.replace(&db.revision, &"0".repeat(64));
    let wrong_world_capability = format!(
        "oteryn.store.maturity.v2/{}/{}",
        Uuid::now_v7(),
        db.revision
    );
    for (router, evidence) in [
        (&unnegotiated, Some(capability.as_str())),
        (&app, None),
        (&app, Some(stale_capability.as_str())),
        (&app, Some(wrong_world_capability.as_str())),
        (&app, Some("oteryn.store.maturity.v1")),
    ] {
        assert_eq!(
            store_capability_call(router, STORE, ISSUE, &envelope, Some(&token), evidence)
                .await
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert_eq!(
        db.count("SELECT count(*) FROM wallet_coin_wire_intents")
            .await,
        0
    );
    for field in ["world_id", "catalog_revision"] {
        let mut mismatched = original.clone();
        let value = if field == "world_id" {
            Uuid::now_v7().to_string()
        } else {
            "0".repeat(64)
        };
        set(&mut mismatched, field, text(value));
        let envelope = intent_envelope(mismatched, []);
        assert_eq!(
            store_capability_call(
                &app,
                STORE,
                ISSUE,
                &envelope,
                Some(&token),
                Some(&capability)
            )
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
    }
    let payload = issued(
        store_capability_call(
            &app,
            STORE,
            ISSUE,
            &envelope,
            Some(&token),
            Some(&capability),
        )
        .await,
        PURCHASE_V2,
    );
    let mut other_world = payload.clone();
    set(&mut other_world, "world_id", text(Uuid::now_v7()));
    assert_eq!(
        store_capability_call(
            &app,
            STORE,
            PURCHASE_V2,
            &canonical::encode(&other_world).unwrap(),
            None,
            Some(&capability)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let mut wrong_id = payload.clone();
    set(&mut wrong_id, "intent_id", text(Uuid::now_v7()));
    assert_eq!(
        store_capability_call(
            &app,
            STORE,
            PURCHASE_V2,
            &canonical::encode(&wrong_id).unwrap(),
            None,
            Some(&capability)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &app,
            STORE,
            PURCHASE,
            &request(&db.revision, Some(&id.to_string()))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );

    let stale_token = native_token(&db, oteryn_gameauth::oauth::ACCOUNT_SERVICES_SCOPE).await;
    let stale_envelope = intent_envelope(store_quote_v2(&db, Uuid::now_v7()), []);
    let stale = issued(
        store_capability_call(
            &app,
            STORE,
            ISSUE,
            &stale_envelope,
            Some(&stale_token),
            Some(&capability),
        )
        .await,
        PURCHASE_V2,
    );
    let Value::String(family) = stale.get("session_id").unwrap() else {
        panic!("missing OAuth family");
    };
    sqlx::query("UPDATE oauth_token_families SET revoked_at=clock_timestamp() WHERE id=$1")
        .bind(Uuid::parse_str(family).unwrap())
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        store_capability_call(
            &app,
            STORE,
            PURCHASE_V2,
            &canonical::encode(&stale).unwrap(),
            None,
            Some(&capability)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(db.written().await, [0; 5]);
    assert_eq!(db.available().await, 100);

    let bytes = canonical::encode(&payload).unwrap();
    assert_eq!(
        store_capability_call(&app, STRANGER, PURCHASE_V2, &bytes, None, Some(&capability))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    for (router, evidence) in [
        (&unnegotiated, Some(capability.as_str())),
        (&app, None),
        (&app, Some(stale_capability.as_str())),
        (&app, Some(wrong_world_capability.as_str())),
    ] {
        assert_eq!(
            store_capability_call(router, STORE, PURCHASE_V2, &bytes, None, evidence)
                .await
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert_eq!(db.written().await, [0; 5]);
    let accepted =
        store_capability_call(&app, STORE, PURCHASE_V2, &bytes, None, Some(&capability)).await;
    assert_eq!(accepted.0, StatusCode::OK);
    assert_eq!(result(&accepted.1), "ACCEPTED");
    assert_eq!(
        decode(&accepted.1).get("contract_version"),
        Some(&Value::Unsigned(2))
    );
    assert_eq!(
        store_capability_call(&app, STORE, PURCHASE_V2, &bytes, None, Some(&capability)).await,
        accepted
    );
    assert_eq!(db.available().await, 75);
    assert_eq!(db.written().await, [1; 5]);
    assert_eq!(db.count("SELECT count(*) FROM wallet_coin_wire_intents WHERE route='store/purchases' AND consumed_at IS NOT NULL").await, 1);
    let receipt = assert_store_delivery_version(&db, &app, &capability, &accepted.1).await;
    assert_restore_replay_checks_store_scope(&db, config, &capability, &receipt).await;
    db.finish().await;
}

#[tokio::test]
async fn db_mounted_native_store_v2_pause_allows_only_authorized_replay() {
    use oteryn_store::purchase::http::{INTENT_V2_PATH, PURCHASE_V2_PATH};

    let db = Database::new().await.expect("PostgreSQL fixture required");
    db.fund(100).await;
    let token = native_token(&db, oteryn_gameauth::oauth::ACCOUNT_SERVICES_SCOPE).await;
    let mut config = values();
    config.insert("PORTAL_OAUTH_CONFIG".into(), NATIVE_OAUTH.into());
    let capability = configure_store_v2(&db, &mut config);
    let app = db.app(&config).await;
    let envelope = || intent_envelope(store_quote_v2(&db, Uuid::now_v7()), []);
    let issue = async |app: &Router, body: &[u8]| {
        store_capability_call(
            app,
            STORE,
            INTENT_V2_PATH,
            body,
            Some(&token),
            Some(&capability),
        )
        .await
    };
    let committed = issued(issue(&app, &envelope()).await, PURCHASE_V2_PATH);
    let fresh = issued(issue(&app, &envelope()).await, PURCHASE_V2_PATH);
    let committed_bytes = canonical::encode(&committed).unwrap();
    let buy = async |app: &Router, body: &[u8]| {
        store_capability_call(app, STORE, PURCHASE_V2_PATH, body, None, Some(&capability)).await
    };
    let accepted = buy(&app, &committed_bytes).await;
    assert_eq!(accepted.0, StatusCode::OK);
    assert_eq!(result(&accepted.1), "ACCEPTED");

    config.insert("OTERYN_COINS_V2_WIRE".into(), "false".into());
    let paused = db.app(&config).await;
    assert_eq!(buy(&paused, &committed_bytes).await, accepted);
    assert_eq!(
        issue(&paused, &envelope()).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        buy(&paused, &canonical::encode(&fresh).unwrap()).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        store_capability_call(
            &paused,
            STRANGER,
            PURCHASE_V2_PATH,
            &committed_bytes,
            None,
            Some(&capability)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&paused, STORE, PURCHASE_V2_PATH, &committed_bytes)
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let mut modified = committed.clone();
    set(&mut modified, "intent_id", text(Uuid::now_v7()));
    assert_eq!(
        buy(&paused, &canonical::encode(&modified).unwrap()).await.0,
        StatusCode::CONFLICT
    );

    let Some(Value::String(family)) = committed.get("session_id") else {
        panic!("missing OAuth family");
    };
    sqlx::query("UPDATE oauth_token_families SET revoked_at=clock_timestamp() WHERE id=$1")
        .bind(Uuid::parse_str(family).unwrap())
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        buy(&paused, &committed_bytes).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(db.written().await, [1; 5]);
    assert_eq!(db.available().await, 75);
    assert_eq!(
        db.count("SELECT count(*) FROM wallet_coin_wire_intents WHERE consumed_at IS NOT NULL")
            .await,
        1
    );
    db.finish().await;
}

#[tokio::test]
async fn db_mounted_native_store_refuses_cosmetic_before_debit() {
    use oteryn_store::purchase::http::{INTENT_V2_PATH, PURCHASE_V2_PATH};

    let mut db = Database::new().await.expect("PostgreSQL fixture required");
    db.fund(100).await;
    let token = native_token(&db, oteryn_gameauth::oauth::ACCOUNT_SERVICES_SCOPE).await;
    let mut config = values();
    config.insert("PORTAL_OAUTH_CONFIG".into(), NATIVE_OAUTH.into());
    config.insert(
        "PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS".into(),
        r#"["ITEM","COSMETIC"]"#.into(),
    );
    let catalog = CatalogStore::new(db.pool.clone(), CatalogFlags { enabled: true });
    let cosmetic = PRICE_LIST
        .replace("oteryn.test_supply", "oteryn.store.outfit_unlock")
        .replace("ITEM", "COSMETIC");
    let actor = MODERATOR.parse().unwrap();
    let item_revision = db.revision.clone();
    let cosmetic_revision = catalog
        .import(cosmetic.as_bytes(), actor, &Funding)
        .await
        .unwrap();
    for (revision, expected) in [
        (cosmetic_revision, "PURCHASE_DISABLED"),
        (item_revision, "ACCEPTED"),
    ] {
        catalog.activate(&revision, actor, &Funding).await.unwrap();
        db.revision = revision;
        let capability = configure_store_v2(&db, &mut config);
        let app = db.app(&config).await;
        let envelope = intent_envelope(store_quote_v2(&db, Uuid::now_v7()), []);
        let purchase = issued(
            store_capability_call(
                &app,
                STORE,
                INTENT_V2_PATH,
                &envelope,
                Some(&token),
                Some(&capability),
            )
            .await,
            PURCHASE_V2_PATH,
        );
        let purchase = canonical::encode(&purchase).unwrap();
        let reply = store_capability_call(
            &app,
            STORE,
            PURCHASE_V2_PATH,
            &purchase,
            None,
            Some(&capability),
        )
        .await;
        assert_eq!(reply.0, StatusCode::OK);
        assert_eq!(result(&reply.1), expected);
        assert_eq!(
            store_capability_call(
                &app,
                STORE,
                PURCHASE_V2_PATH,
                &purchase,
                None,
                Some(&capability)
            )
            .await,
            reply
        );
        if expected == "PURCHASE_DISABLED" {
            assert_eq!(db.written().await, [0, 0, 0, 1, 0]);
            assert_eq!(db.available().await, 100);
            assert_eq!(
                db.count(
                    "SELECT count(*) FROM wallet_coin_wire_intents WHERE consumed_at IS NOT NULL"
                )
                .await,
                0
            );
        }
    }
    assert_eq!(db.written().await, [1, 1, 1, 2, 1]);
    assert_eq!(db.available().await, 75);
    db.finish().await;
}

async fn assert_restore_replay_checks_store_scope(
    db: &Database,
    mut config: Values,
    capability: &str,
    receipt: &[u8],
) {
    const CAPABILITY: &str = "PRODUCTS_ENTITLEMENTS_STORE_V2_CAPABILITY";
    const RESTORE_PEER: &str = "restore.oteryn.internal";
    config.insert("PORTAL_GAME_RESTORE_NOTICE_ENABLED".into(), "true".into());
    config.insert(RESTORE_IDENTITY.into(), RESTORE_PEER.into());
    config.insert(
        "PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY".into(),
        "oteryn-game-eu1".into(),
    );
    let notice = include_str!("../../../crates/characters/src/restore/fixtures/notice.json")
        .replace(
            r#""restored_generation":"3""#,
            r#""restored_generation":"7""#,
        )
        .replace(
            r#""new_recovery_generation":"4""#,
            r#""new_recovery_generation":"8""#,
        );
    let notice = notice.as_bytes();
    let app = db.app(&config).await;
    let reply = call(&app, RESTORE_PEER, restore::PATH, notice).await;
    assert_eq!(reply.0, StatusCode::OK);
    let response: serde_json::Value = serde_json::from_slice(&reply.1).unwrap();
    assert_eq!(response["outstanding"], 1);
    let pending_path = delivery::http::PENDING_PATH;
    let pending_v2_path = pending_path.replacen("/v1/", "/v2/", 1);
    let mut pending = fixture("pending-request.valid.json");
    set(&mut pending, "after_source_revision", text("0"));
    set(&mut pending, "after_operation_id", text(Uuid::nil()));
    let pending_v1 = canonical::encode(&pending).unwrap();
    set(&mut pending, "contract_version", Value::Unsigned(2));
    set(
        &mut pending,
        "operation",
        text("ListPendingStoreOperationsV2"),
    );
    let pending_v2 = canonical::encode(&pending).unwrap();

    let exact = config.remove(CAPABILITY).unwrap();
    let without_capability = db.app(&config).await;
    let mut other_world: serde_json::Value = serde_json::from_str(&exact).unwrap();
    let world = Uuid::now_v7();
    other_world["world_id"] = serde_json::json!(world);
    config.insert(CAPABILITY.into(), other_world.to_string());
    let shifted = db.app(&config).await;
    for unreachable in [&without_capability, &shifted] {
        assert_eq!(
            call(unreachable, STORE, restore::PATH, notice).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(unreachable, STORE, pending_path, &pending_v1).await.0,
            StatusCode::OK
        );
        assert_eq!(
            store_capability_call(
                unreachable,
                STORE,
                &pending_v2_path,
                &pending_v2,
                None,
                Some(capability),
            )
            .await
            .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            call(unreachable, RESTORE_PEER, restore::PATH, notice).await,
            (StatusCode::SERVICE_UNAVAILABLE, vec![])
        );
        assert_eq!(
            db.count(
                "SELECT count(*) FROM store_reconcile_state WHERE resolved_receipt_id IS NULL"
            )
            .await,
            1
        );
    }
    let shifted_capability = format!("oteryn.store.maturity.v2/{world}/{}", db.revision);
    let page = store_capability_call(
        &shifted,
        STORE,
        &pending_v2_path,
        &pending_v2,
        None,
        Some(&shifted_capability),
    )
    .await;
    assert_eq!(page.0, StatusCode::OK);
    assert_eq!(decode(&page.1).get("pending"), Some(&Value::Array(vec![])));
    assert_eq!(
        db.count("SELECT count(*) FROM character_restore_notices WHERE acknowledged_at IS NULL")
            .await,
        1
    );
    assert_eq!(db.count("SELECT count(*) FROM store_receipts").await, 1);
    assert_eq!(
        db.count(
            "SELECT count(*) FROM character_restore_queue
                  WHERE reason='character_authority.restore_notice_store_exchange_unavailable'"
        )
        .await,
        1
    );
    assert_eq!(
        call(&app, STRANGER, restore::PATH, notice).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(call(&app, RESTORE_PEER, restore::PATH, notice).await, reply);
    let mut rolled: serde_json::Value = serde_json::from_str(&exact).unwrap();
    let next_price_list = PRICE_LIST.replace(r#""unit_price":"25""#, r#""unit_price":"35""#);
    let next_catalog = Catalog::parse(next_price_list.as_bytes()).unwrap();
    assert_ne!(next_catalog.revision(), db.revision);
    rolled["catalog_revision"] = serde_json::json!(next_catalog.revision());
    config.insert(CAPABILITY.into(), rolled.to_string());
    let rolled = db.app(&config).await;
    assert_eq!(
        call(&rolled, RESTORE_PEER, restore::PATH, notice).await,
        reply
    );
    let page = store_capability_call(
        &rolled,
        STORE,
        &pending_v2_path,
        &pending_v2,
        None,
        Some(capability),
    )
    .await;
    assert_eq!(page.0, StatusCode::OK);
    let page = decode(&page.1);
    let Value::Array(entries) = page.get("pending").unwrap() else {
        panic!("missing pending delivery operations");
    };
    assert_eq!(entries.len(), 2);
    let mut replacement = decode(receipt);
    assert!(entries.iter().any(|entry| {
        entry.get("operation_kind") == Some(&text("DELIVER"))
            && entry.get("operation_id") == replacement.get("operation_id")
    }));
    assert!(
        entries
            .iter()
            .any(|entry| entry.get("operation_kind") == Some(&text("CLAIM")))
    );
    assert_eq!(
        db.count(
            "SELECT count(*) FROM store_operations o JOIN store_reconcile_state r USING(operation_id)
             WHERE o.state='REOPENED' AND r.resolved_receipt_id IS NULL"
        )
        .await,
        1
    );
    set(&mut replacement, "recovery_generation", text("9"));
    let replacement = canonical::encode(&replacement).unwrap();
    let receipt_path = delivery::http::RECEIPT_PATH.replacen("/v1/", "/v2/", 1);
    for _ in 0..2 {
        assert_eq!(
            store_capability_call(
                &rolled,
                STORE,
                &receipt_path,
                &replacement,
                None,
                Some(capability)
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    assert_eq!(
        db.count("SELECT count(*) FROM store_reconcile_state WHERE resolved_receipt_id IS NULL")
            .await,
        0
    );
    let closed = call(&without_capability, RESTORE_PEER, restore::PATH, notice).await;
    let response: serde_json::Value = serde_json::from_slice(&closed.1).unwrap();
    assert_eq!(
        (closed.0, &response["status"]),
        (StatusCode::OK, &serde_json::json!("ACKNOWLEDGED"))
    );
    assert_eq!(
        call(&app, RESTORE_PEER, restore::PATH, notice).await,
        closed
    );
    assert_eq!(db.count("SELECT count(*) FROM store_receipts").await, 2);
    assert_eq!(db.available().await, 75);
}

#[tokio::test]
async fn db_mounted_store_v2_drains_committed_work_after_catalog_rollover() {
    const ISSUE: &str = "/internal/v2/products-entitlements/store/intents";
    const BUY: &str = "/internal/v2/products-entitlements/store/purchases";
    let mut db = Database::new().await.expect("PostgreSQL fixture required");
    db.fund(100).await;
    let token = native_token(&db, oteryn_gameauth::oauth::ACCOUNT_SERVICES_SCOPE).await;
    let mut config = values();
    config.insert("PORTAL_OAUTH_CONFIG".into(), NATIVE_OAUTH.into());
    let old_capability = configure_store_v2(&db, &mut config);
    let app = db.app(&config).await;

    let mut requests = Vec::new();
    for _ in 0..2 {
        let quote = store_quote_v2(&db, Uuid::now_v7());
        let envelope = intent_envelope(quote, []);
        let payload = issued(
            store_capability_call(
                &app,
                STORE,
                ISSUE,
                &envelope,
                Some(&token),
                Some(&old_capability),
            )
            .await,
            BUY,
        );
        requests.push(canonical::encode(&payload).unwrap());
    }
    let next_price_list = PRICE_LIST.replace(r#""unit_price":"25""#, r#""unit_price":"35""#);
    let next_revision = Catalog::parse(next_price_list.as_bytes())
        .unwrap()
        .revision()
        .to_owned();
    assert_ne!(next_revision, db.revision);
    let catalog = CatalogStore::new(db.pool.clone(), CatalogFlags { enabled: true });
    let actor = Uuid::parse_str(MODERATOR).unwrap();
    catalog
        .import(next_price_list.as_bytes(), actor, &Funding)
        .await
        .unwrap();
    assert!(matches!(
        catalog.activate(&next_revision, actor, &Funding).await,
        Err(oteryn_store::catalog::Error::Conflict)
    ));
    assert_eq!(
        catalog.active().await.unwrap().unwrap().revision(),
        db.revision
    );
    let quote = store_quote_v2(&db, Uuid::now_v7());
    issued(
        store_capability_call(
            &app,
            STORE,
            ISSUE,
            &intent_envelope(quote, []),
            Some(&token),
            Some(&old_capability),
        )
        .await,
        BUY,
    );
    let accepted =
        store_capability_call(&app, STORE, BUY, &requests[0], None, Some(&old_capability)).await;
    assert_eq!(accepted.0, StatusCode::OK);
    assert_eq!(result(&accepted.1), "ACCEPTED");
    assert_eq!(db.available().await, 75);
    assert_eq!(db.written().await, [1; 5]);

    drop(app);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            match catalog.activate(&next_revision, actor, &Funding).await {
                Err(oteryn_store::catalog::Error::Conflict) => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                result => break result,
            }
        }
    })
    .await
    .unwrap()
    .unwrap();
    db.revision = next_revision;
    let new_capability = configure_store_v2(&db, &mut config);
    assert_ne!(new_capability, old_capability);
    let app = db.app(&config).await;

    assert_eq!(
        store_capability_call(&app, STORE, BUY, &requests[0], None, Some(&old_capability)).await,
        accepted
    );
    assert_eq!(
        store_capability_call(&app, STORE, BUY, &requests[0], None, Some(&new_capability))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        store_capability_call(&app, STORE, BUY, &requests[1], None, Some(&old_capability))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(db.available().await, 75);
    assert_eq!(db.written().await, [1; 5]);
    assert_store_delivery_version(&db, &app, &old_capability, &accepted.1).await;
    let mut new_quote = store_quote_v2(&db, Uuid::now_v7());
    set(&mut new_quote, "unit_price", text("35"));
    let new_purchase = issued(
        store_capability_call(
            &app,
            STORE,
            ISSUE,
            &intent_envelope(new_quote, []),
            Some(&token),
            Some(&new_capability),
        )
        .await,
        BUY,
    );
    let bought = store_capability_call(
        &app,
        STORE,
        BUY,
        &canonical::encode(&new_purchase).unwrap(),
        None,
        Some(&new_capability),
    )
    .await;
    assert_eq!(bought.0, StatusCode::OK);
    assert_eq!(result(&bought.1), "ACCEPTED");
    assert_eq!(db.available().await, 40);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM store_order_lines WHERE catalog_revision=$1"
        )
        .bind(&db.revision)
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        1
    );
    db.finish().await;
}

#[tokio::test]
async fn db_native_coin_issuer_routes_and_binds_first_effect_and_settlement() {
    use oteryn_wallet::{native_intent::COIN_PATH, wire};
    const COINS: &str = "coins.oteryn.internal";
    const TRANSFER: &str = "/internal/v2/coins/transfers";
    const OFFER: &str = "/internal/v2/coins/market/offers";
    const SETTLEMENT: &str = "/internal/v2/coins/market/settlements";
    const GOLD_INTENT: &str = "/internal/v2/coins/market/inventory/gold-intent";
    const V1: &str = "/internal/v1/coins/transfers";
    let db = Database::new().await.expect("PostgreSQL fixture required");
    db.fund(100).await;
    let publisher = [
        vec![1, COINS.len().try_into().unwrap()],
        COINS.as_bytes().to_vec(),
    ]
    .concat();
    sqlx::query(
        "INSERT INTO wallet_market_scopes(publisher,authority,world,generation)
         VALUES ($1,'game','world','00000000000000000001')",
    )
    .bind(publisher)
    .execute(&db.pool)
    .await
    .unwrap();
    let buyer = Uuid::parse_str(MODERATOR).unwrap();
    let third = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'third@example.test',now(),'x','active','en')")
        .bind(third).execute(&db.pool).await.unwrap();
    let token = native_token(&db, oteryn_gameauth::oauth::ACCOUNT_SERVICES_SCOPE).await;
    let identities = IdentityMap::new(vec![Binding {
        identity: Identity::san(COINS).unwrap(),
        group: "game-coins".into(),
    }])
    .unwrap();
    let policy = wire::DatabasePolicy;
    let ledger = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        policy,
        policy,
        policy,
    );
    let legacy = wire::router(
        ledger.clone(),
        wire::Flags {
            transfers: true,
            market: true,
        },
        identities.clone(),
    );
    let internal = legacy
        .clone()
        .merge(ledger.coin_v2_router(true, identities.clone()))
        .merge(crate::coin_purchases::intent_router(
            db.pool.clone(),
            true,
            identities,
            serde_json::from_str(NATIVE_OAUTH).unwrap(),
        ));
    let transfer = |op: Uuid, amount: u32| {
        oteryn_internal_api::coins_v2::object([
            ("operation_id", text(op)),
            ("sender_account_id", text(ACCOUNT)),
            ("recipient_account_id", text(buyer)),
            ("amount", text(amount)),
        ])
    };
    let key = Uuid::now_v7();
    let gift = transfer(key, 5);
    let original = canonical::encode(&gift).unwrap();
    assert_eq!(
        call(&internal, COINS, TRANSFER, &original).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(
            &internal,
            COINS,
            COIN_PATH,
            &intent_envelope(gift.clone(), [])
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED,
    );
    let pending = native_call(
        &internal,
        COINS,
        COIN_PATH,
        &intent_envelope(gift.clone(), []),
        Some(&token),
    )
    .await;
    assert_eq!(pending.0, StatusCode::CONFLICT);
    assert_eq!(decode(&pending.1).get("factor"), Some(&text("email")));
    let mail: String = sqlx::query_scalar("SELECT text_body FROM email_outbox WHERE account_id=$1 AND subject='Confirm your coin operation'")
        .bind(Uuid::parse_str(ACCOUNT).unwrap()).fetch_one(&db.pool).await.unwrap();
    let code = mail.lines().last().unwrap().strip_prefix("Code: ").unwrap();
    assert_eq!(
        native_call(
            &internal,
            COINS,
            COIN_PATH,
            &intent_envelope(transfer(key, 6), [("confirmation", text(code))]),
            Some(&token)
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let gift = issued(
        native_call(
            &internal,
            COINS,
            COIN_PATH,
            &intent_envelope(gift, [("confirmation", text(code))]),
            Some(&token),
        )
        .await,
        TRANSFER,
    );
    let bytes = canonical::encode(&gift).unwrap();
    assert_eq!(
        call(&internal, COINS, V1, &bytes).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(&internal, COINS, V1, &original).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(db.available().await, 100);
    let mut wrong_key = gift.clone();
    set(&mut wrong_key, "operation_id", text(Uuid::now_v7()));
    let other = canonical::encode(&wrong_key).unwrap();
    let (one, two, reuse) = tokio::join!(
        call(&internal, COINS, TRANSFER, &bytes),
        call(&internal, COINS, TRANSFER, &bytes),
        call(&internal, COINS, TRANSFER, &other),
    );
    assert_eq!(
        (one.0, two.0, reuse.0),
        (StatusCode::OK, StatusCode::OK, StatusCode::CONFLICT)
    );
    let mut outcomes = [result(&one.1), result(&two.1)];
    outcomes.sort();
    assert_eq!(outcomes, ["ok", "replay"]);
    assert_eq!(decode(&one.1).get("receipt"), decode(&two.1).get("receipt"));
    assert_eq!(db.available().await, 95);
    assert_eq!(db.available_of(MODERATOR).await, 5);
    assert_eq!(db.count("SELECT count(*) FROM wallet_transfers").await, 1);
    assert_eq!(
        db.count("SELECT count(*) FROM wallet_coin_wire_intents WHERE consumed_at IS NOT NULL")
            .await,
        1
    );

    let offer_id = Uuid::now_v7();
    let offer = oteryn_internal_api::coins_v2::object([
        ("operation_id", text(offer_id)),
        ("seller_account_id", text(ACCOUNT)),
        ("amount", text(20)),
        ("gold_price", text(11)),
    ]);
    let reserve = issued(
        native_call(
            &internal,
            COINS,
            COIN_PATH,
            &intent_envelope(offer, [("buyer_account_id", text(buyer))]),
            Some(&token),
        )
        .await,
        OFFER,
    );
    assert_eq!(
        call(
            &internal,
            COINS,
            OFFER,
            &canonical::encode(&reserve).unwrap()
        )
        .await
        .0,
        StatusCode::OK
    );
    let settle = |key, reservation, buyer, amount| {
        canonical::encode(&oteryn_internal_api::coins_v2::object([
            ("operation_id", text(key)),
            ("reservation_id", text(reservation)),
            ("buyer_account_id", text(buyer)),
            ("amount", text(amount)),
        ]))
        .unwrap()
    };
    let trade = Uuid::now_v7();
    let wrong_buyer = Uuid::now_v7();
    let excess_amount = Uuid::now_v7();
    for (operation, recipient, amount) in [
        (trade, buyer, 8),
        (wrong_buyer, third, 8),
        (excess_amount, buyer, 21),
    ] {
        let intent = oteryn_internal_api::coins_v2::object([
            ("operation_id", text(operation)),
            ("authority", text("game")),
            ("world", text("world")),
            ("generation", text(1)),
            ("seller_account_id", text(ACCOUNT)),
            ("buyer_account_id", text(recipient)),
            ("seller_actor_id", text(123)),
            ("buyer_actor_id", text(456)),
            ("offer_id", text(offer_id)),
            ("reservation_id", text(offer_id)),
            ("parent_take_id", Value::Null),
            ("quantity", text(amount)),
            ("price", text(11)),
            ("gold_amount", text(11 * amount)),
            ("hold_source", text("take_escrow")),
            ("gold_debit", text(11 * amount)),
            ("seller_gold_credit", text(11 * amount)),
            ("fees", text(0)),
            ("price_improvement", text(0)),
            ("hold_evidence_digest", text("a".repeat(64))),
        ]);
        assert_eq!(
            call(
                &internal,
                COINS,
                GOLD_INTENT,
                &canonical::encode(&intent).unwrap()
            )
            .await
            .0,
            StatusCode::OK,
        );
    }
    for (body, expected) in [
        (
            settle(wrong_buyer, offer_id, third, 8),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            settle(excess_amount, offer_id, buyer, 21),
            StatusCode::CONFLICT,
        ),
        (
            settle(trade, key, buyer, 8),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(call(&internal, COINS, SETTLEMENT, &body).await.0, expected);
    }
    assert_eq!(db.available_of(MODERATOR).await, 5);
    assert_eq!(
        db.count("SELECT count(*) FROM wallet_operations WHERE kind='settlement'")
            .await,
        0
    );
    let fill = settle(trade, offer_id, buyer, 8);
    let accepted = call(&internal, COINS, SETTLEMENT, &fill).await;
    assert_eq!(
        accepted.0,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&accepted.1)
    );
    assert_eq!(
        call(
            &internal,
            COINS,
            SETTLEMENT,
            &settle(trade, offer_id, third, 8)
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(db.available_of(MODERATOR).await, 13);
    assert_eq!(
        db.count("SELECT count(*) FROM wallet_coin_wire_intents WHERE route='market/settlements'")
            .await,
        0
    );
    assert_eq!(db.count("SELECT count(*) FROM wallet_coin_wire_operations WHERE version=2 AND route IN ('transfers','market/offers','market/settlements')").await, 3);
    let legacy_bytes = canonical::encode(&transfer(Uuid::now_v7(), 2)).unwrap();
    assert_eq!(
        call(&internal, COINS, TRANSFER, &legacy_bytes).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(db.available_of(MODERATOR).await, 13);
    let result = call(&legacy, COINS, V1, &legacy_bytes).await;
    assert_eq!(result.0, StatusCode::OK);
    assert_eq!(
        decode(&result.1)
            .get("receipt")
            .unwrap()
            .get("non_transferable_after"),
        Some(&text(0))
    );
    assert_eq!(
        db.count(
            "SELECT count(*) FROM wallet_coin_wire_v1_operations WHERE version=1 AND route='transfers'"
        )
        .await,
        1
    );
    // A binary from before v1 metadata was introduced treats every row here as v2.
    assert_eq!(
        db.count("SELECT count(*) FROM wallet_coin_wire_operations")
            .await,
        3
    );
    let retained: Vec<u8> =
        sqlx::query_scalar("SELECT receipt FROM wallet_coin_wire_v1_operations WHERE version=1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(result.1, retained);
    let replay = call(&legacy, COINS, V1, &legacy_bytes).await;
    assert_eq!(
        replay.1,
        String::from_utf8(retained)
            .unwrap()
            .replacen(r#""ok""#, r#""replay""#, 1)
            .as_bytes()
    );
    db.finish().await;
}
#[tokio::test]
async fn db_native_timed_coin_operations_reauthorize_after_oauth_family_expiry() {
    use oteryn_gameauth::oauth::ACCOUNT_SERVICES_SCOPE;
    use oteryn_wallet::{native_intent::COIN_PATH, wire};
    const COINS: &str = "coins.oteryn.internal";
    let db = Database::new().await.expect("PostgreSQL fixture required");
    db.fund(100).await;
    let account = Uuid::parse_str(ACCOUNT).unwrap();
    let buyer = Uuid::parse_str(MODERATOR).unwrap();
    sqlx::query(
        "INSERT INTO wallet_purchase_lots(
            purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,
            sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
         SELECT uuidv7(),account_id,id,'test','native-retry-capture','test',true,
                clock.at,clock.at+interval '720 hours',30,'fixture',80,80
         FROM wallet_operations CROSS JOIN (SELECT clock_timestamp() AS at) clock
         WHERE account_id=$1 AND kind='adjustment'",
    )
    .bind(account)
    .execute(&db.pool)
    .await
    .unwrap();
    let publisher = [
        vec![1, COINS.len().try_into().unwrap()],
        COINS.as_bytes().to_vec(),
    ]
    .concat();
    sqlx::query(
        "INSERT INTO wallet_market_scopes(publisher,authority,world,generation)
         VALUES ($1,'game','world','00000000000000000001')",
    )
    .bind(publisher)
    .execute(&db.pool)
    .await
    .unwrap();
    let identities = IdentityMap::new(vec![Binding {
        identity: Identity::san(COINS).unwrap(),
        group: "game-coins".into(),
    }])
    .unwrap();
    let policy = wire::DatabasePolicy;
    let build = |enabled| {
        Ledger::new(
            db.pool.clone(),
            WalletFlags { enabled },
            policy,
            policy,
            policy,
        )
        .coin_v2_router(enabled, identities.clone())
        .merge(crate::coin_purchases::intent_router(
            db.pool.clone(),
            enabled,
            identities.clone(),
            serde_json::from_str(NATIVE_OAUTH).unwrap(),
        ))
    };
    let token = native_token(&db, ACCOUNT_SERVICES_SCOPE).await;
    let old_family: Uuid = sqlx::query_scalar(
        "SELECT id FROM oauth_token_families
         WHERE account_id=$1 AND expires_at=created_at+interval '1 hour'",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let app = build(true);
    let mut pending = Vec::new();
    for sell in [true, false] {
        let key = Uuid::now_v7();
        let (path, request) = if sell {
            (
                "/internal/v2/coins/market/offers",
                oteryn_internal_api::coins_v2::object([
                    ("operation_id", text(key)),
                    ("seller_account_id", text(account)),
                    ("amount", text(25)),
                    ("gold_price", text(15)),
                ]),
            )
        } else {
            (
                "/internal/v2/coins/transfers",
                oteryn_internal_api::coins_v2::object([
                    ("operation_id", text(key)),
                    ("sender_account_id", text(account)),
                    ("recipient_account_id", text(buyer)),
                    ("amount", text(25)),
                ]),
            )
        };
        assert_eq!(
            native_call(
                &build(false),
                COINS,
                COIN_PATH,
                &intent_envelope(request.clone(), []),
                Some(&token)
            )
            .await
            .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let mut options = if sell {
            vec![("buyer_account_id", text(buyer))]
        } else {
            vec![]
        };
        let action = native_call(
            &app,
            COINS,
            COIN_PATH,
            &intent_envelope(request.clone(), options.clone()),
            Some(&token),
        )
        .await;
        assert_eq!(decode(&action.1).get("factor"), Some(&text("email")));
        let mail: String = sqlx::query_scalar(
            "SELECT text_body FROM email_outbox WHERE account_id=$1
             AND text_body LIKE '%' || $2 || '%' ORDER BY id DESC LIMIT 1",
        )
        .bind(account)
        .bind(key.to_string())
        .fetch_one(&db.pool)
        .await
        .unwrap();
        options.push(("confirmation", text(mail.rsplit_once("Code: ").unwrap().1)));
        let proof = issued(
            native_call(
                &app,
                COINS,
                COIN_PATH,
                &intent_envelope(request.clone(), options),
                Some(&token),
            )
            .await,
            path,
        );
        let proof = canonical::encode(&proof).unwrap();
        let response = call(&app, COINS, path, &proof).await;
        assert_eq!(response.0, StatusCode::CONFLICT);
        assert_eq!(result(&response.1), "coins_pending_maturity");
        pending.push((sell, key, path, request, proof));
    }
    sqlx::query("UPDATE oauth_token_families SET expires_at=clock_timestamp()-interval '1 second' WHERE id=$1")
        .bind(old_family).execute(&db.pool).await.unwrap();
    // Age only the previous purchase lot. The newly issued OAuth family
    // and access token use their normal database defaults.
    sqlx::raw_sql(
        "BEGIN;
         ALTER TABLE wallet_purchase_lots DISABLE TRIGGER wallet_purchase_lot_evidence_immutable;
         UPDATE wallet_purchase_lots SET purchased_at=purchased_at-interval '31 days',
                                        matures_at=matures_at-interval '31 days';
         ALTER TABLE wallet_purchase_lots ENABLE TRIGGER wallet_purchase_lot_evidence_immutable;
         COMMIT;",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let new_token = native_token(&db, ACCOUNT_SERVICES_SCOPE).await;
    sqlx::query("UPDATE accounts SET mail_locale='pl' WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();
    let app = build(true);
    for (sell, key, path, request, old_proof) in pending {
        let options = if sell {
            vec![("buyer_account_id", text(buyer))]
        } else {
            vec![]
        };
        let envelope = intent_envelope(request.clone(), options.clone());
        assert_eq!(
            native_call(&app, COINS, COIN_PATH, &envelope, Some(&token))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        let mut changed = request.clone();
        set(
            &mut changed,
            if sell { "gold_price" } else { "amount" },
            text(26),
        );
        assert_eq!(
            result(
                &native_call(
                    &app,
                    COINS,
                    COIN_PATH,
                    &intent_envelope(changed, options.clone()),
                    Some(&new_token)
                )
                .await
                .1
            ),
            "idempotency_conflict"
        );
        if sell {
            assert_eq!(
                result(
                    &native_call(
                        &app,
                        COINS,
                        COIN_PATH,
                        &intent_envelope(request.clone(), []),
                        Some(&new_token)
                    )
                    .await
                    .1
                ),
                "idempotency_conflict"
            );
        }
        let renewed = native_call(&app, COINS, COIN_PATH, &envelope, Some(&new_token)).await;
        assert_eq!(decode(&renewed.1).get("factor"), Some(&text("email")));
        let mail: String = sqlx::query_scalar(
            "SELECT text_body FROM email_outbox WHERE account_id=$1
             AND text_body LIKE '%' || $2 || '%' AND text_body LIKE '%Kod: %' LIMIT 1",
        )
        .bind(account)
        .bind(key.to_string())
        .fetch_one(&db.pool)
        .await
        .unwrap();
        let mut options = options;
        options.push(("confirmation", text(mail.rsplit_once("Kod: ").unwrap().1)));
        let proof = issued(
            native_call(
                &app,
                COINS,
                COIN_PATH,
                &intent_envelope(request, options),
                Some(&new_token),
            )
            .await,
            path,
        );
        let proof = canonical::encode(&proof).unwrap();
        assert_ne!(proof, old_proof);
        assert_eq!(
            result(&call(&app, COINS, path, &old_proof).await.1),
            "outgoing_confirmation_required"
        );
        assert_eq!(result(&call(&app, COINS, path, &proof).await.1), "ok");
        assert_eq!(result(&call(&app, COINS, path, &proof).await.1), "replay");
    }
    assert_eq!(db.available().await, 50);
    assert_eq!(db.available_of(MODERATOR).await, 25);
    assert_eq!(db.count("SELECT count(*) FROM wallet_transfers").await, 1);
    assert_eq!(
        db.count("SELECT count(*) FROM wallet_reservations").await,
        1
    );
    db.finish().await;
}
