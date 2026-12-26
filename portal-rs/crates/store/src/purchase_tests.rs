#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use crate::catalog::{
    AccountState as CatalogAccountState, Action, Catalog, CatalogAccess, CatalogFlags,
    CatalogStore, Error as CatalogError,
};
use ::http::{Request, StatusCode};
use axum::{
    Router,
    body::{Body, to_bytes},
};
use oteryn_internal_api::{
    canonical::Value,
    guard::{Binding, Identity, VerifiedClient},
};
use oteryn_wallet::{
    AccountStateReader, AdjustmentAudit, AuditHook, Ledger, TransferBlockCheck, TransferPermission,
    WalletFlags,
};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row, postgres::PgPoolOptions};
use std::sync::Arc;
use tower::ServiceExt;
const ACCOUNT: &str = "0192b6a0-4c00-7000-8000-000000000101";
const PEER: &str = "store-test-peer";
const SOURCE: &str = "oteryn-game/store-consumer";
const PRICE_LIST: &str = r#"{"contract_version":1,"offers":[{"offer_key":"potion-pack-10","currency":"COINS","unit_price":"250","max_quantity":10,"purchasable":true,"units":[{"product_id":"oteryn.store.item_grant","product_version":"2","unit_kind":"ITEM","grant_key":"item:great_health_potion","grant_revision":"12","quantity":10}]}]}"#;
const PREMIUM_CATALOG: &[u8] = br#"{"contract_version":1,"offers":[{"offer_key":"premium-30d","currency":"COINS","unit_price":"250","max_quantity":13,"purchasable":true,"units":[{"product_id":"oteryn.premium_time","product_version":"1","unit_kind":"PREMIUM_TIME","grant_key":"premium_time","grant_revision":"1","quantity":30}]}]}"#;
fn settings() -> Settings {
    Settings {
        purchase_enabled: true,
        delivery_enabled: true,
        environment: "testing".into(),
        source_authority: SOURCE.into(),
        peer_identity: PEER.into(),
        enabled_unit_kinds: vec!["ITEM".into()],
        purchases_per_account_per_minute: 60,
        ..Settings::default()
    }
}
fn fixture(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../docs/contracts/fixtures/store-wire-v1")
        .join(name);
    canonical::encode(&serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap())
        .unwrap()
}
fn value(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}
fn set(value: &mut Value, key: &str, new: Value) {
    let Value::Object(members) = value else {
        panic!("object required")
    };
    let member = members.iter_mut().find(|(k, _)| k == key).unwrap();
    member.1 = new;
}
fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    let Some(Value::String(s)) = value.get(key) else {
        panic!("string required: {key}")
    };
    s
}
fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    let Some(Value::Array(values)) = value.get(key) else {
        panic!("array required: {key}")
    };
    values
}
fn request(revision: &str) -> Vec<u8> {
    let mut value = value(&fixture("purchase-request.valid.json"));
    // SOURCE: Oteryn/Oteryn-Game@857f15f376907c592bb28d854fccff18a15cdf87,
    // crates/gameplay/native-admission-source/src/store_wire.rs: catalog revisions
    // are SHA-256 after owner Q2, as in Laravel StorePurchaseInput.php.
    set(&mut value, "offer_key", text("potion-pack-10"));
    set(&mut value, "catalog_revision", text(revision));
    canonical::encode(&value).unwrap()
}
fn change(raw: &[u8], key: &str, new: Value) -> Vec<u8> {
    let mut value = value(raw);
    set(&mut value, key, new);
    canonical::encode(&value).unwrap()
}
fn unique(raw: &[u8]) -> Vec<u8> {
    change(raw, "purchase_request_id", text(Uuid::now_v7()))
}
fn read_request(history: bool, account: &str, before: &str, max: u8) -> Vec<u8> {
    let mut value = value(&fixture(if history {
        "history-request.valid.json"
    } else {
        "balance-request.valid.json"
    }));
    set(&mut value, "account_id", text(account));
    if history {
        set(&mut value, "before_entry_id", text(before));
        set(&mut value, "max_entries", number(u64::from(max)));
    }
    canonical::encode(&value).unwrap()
}
#[test]
fn wire_schemas_carry_owner_decision_d1() {
    let schema = |name: &str| -> serde_json::Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../docs/contracts/fixtures/store-wire-v1")
            .join(name);
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    };
    let pattern = serde_json::json!("^[a-z0-9][a-z0-9_.:-]{0,127}$");
    let coins = serde_json::json!(["COINS"]);
    for (name, pointer, expected) in [
        (
            "purchase-request.schema.json",
            "/properties/offer_key/pattern",
            &pattern,
        ),
        (
            "purchase-request.schema.json",
            "/properties/currency/enum",
            &coins,
        ),
        (
            "intent.schema.json",
            "/oneOf/0/properties/offer_key/pattern",
            &pattern,
        ),
        (
            "history-response.schema.json",
            "/properties/entries/items/properties/offer_key/oneOf/0/pattern",
            &pattern,
        ),
        (
            "history-response.schema.json",
            "/properties/entries/items/properties/currency/enum",
            &coins,
        ),
        (
            "purchase-answer.schema.json",
            "/oneOf/0/properties/currency/enum",
            &coins,
        ),
        (
            "balance-response.schema.json",
            "/properties/balances/items/properties/currency/enum",
            &coins,
        ),
        (
            "balance-response.schema.json",
            "/properties/balances/minItems",
            &serde_json::json!(1),
        ),
        (
            "balance-response.schema.json",
            "/properties/balances/maxItems",
            &serde_json::json!(1),
        ),
    ] {
        assert_eq!(
            schema(name).pointer(pointer),
            Some(expected),
            "{name}{pointer}"
        );
    }
}
#[test]
fn wire_requests_are_closed_canonical_and_bounded() {
    for history in [false, true] {
        let bytes = read_request(history, ACCOUNT, "18446744073709551615", 32);
        assert!(ReadRequest::decode(&bytes, history).is_ok());
        assert!(ReadRequest::decode(&[bytes.clone(), b"\n".to_vec()].concat(), history).is_err());
    }
    let raw = request(&"a".repeat(64));
    assert!(PurchaseRequest::decode(&raw).is_ok());
    // The shared fixture carries the hex64 revision (contract §15 Q2); the
    // obsolete numeric form is deliberately refused.
    assert!(PurchaseRequest::decode(&fixture("purchase-request.valid.json")).is_ok());
    assert!(PurchaseRequest::decode(&request("37")).is_err());
    // Game offer keys keep `:` and reach 128 bytes (owner D1, 2026-11-02).
    for key in [
        "store:exercise-sword".to_owned(),
        "0.a_b:c-d".to_owned(),
        format!("a{}", "b".repeat(127)),
    ] {
        assert!(
            PurchaseRequest::decode(&change(&raw, "offer_key", text(&key))).is_ok(),
            "{key}"
        );
    }
    for (key, new) in [
        ("currency", text("TRANSFERABLE_COINS")),
        ("offer_key", text("")),
        ("offer_key", text(":store")),
        ("offer_key", text("_store")),
        ("offer_key", text("store/sword")),
        ("offer_key", text("store sword")),
        ("offer_key", text(format!("a{}", "b".repeat(128)))),
        ("contract_version", number(2)),
        ("operation", text("Other")),
        ("source_authority", text("bad source")),
        (
            "purchase_request_id",
            text("0192B6A0-4c00-7000-8000-000000000401"),
        ),
        ("account_id", text(Uuid::nil())),
        ("character_id", text("invalid")),
        ("world_id", text("invalid")),
        ("catalog_revision", text("A".repeat(64))),
        ("offer_key", text("Upper")),
        ("currency", text("GOLD")),
        ("unit_price", text("0")),
        ("unit_price", text("01")),
        ("unit_price", text("9223372036854775808")),
        ("quantity", number(0)),
        ("quantity", number(101)),
        ("quantity", text("1")),
    ] {
        assert!(
            PurchaseRequest::decode(&change(&raw, key, new)).is_err(),
            "{key}"
        );
    }
    for bad in [
        format!("{}\n", String::from_utf8(raw.clone()).unwrap()),
        String::from_utf8(raw.clone()).unwrap().replacen(
            "\"contract_version\":1",
            "\"contract_version\":1,\"contract_version\":1",
            1,
        ),
        String::from_utf8(raw.clone())
            .unwrap()
            .replace("potion-pack-10", "potion\\u002dpack-10"),
    ] {
        assert!(PurchaseRequest::decode(bad.as_bytes()).is_err());
    }
    for before in ["01", "-1", "18446744073709551616"] {
        assert!(ReadRequest::decode(&read_request(true, ACCOUNT, before, 32), true).is_err());
    }
    for max in [0, 33] {
        assert!(ReadRequest::decode(&read_request(true, ACCOUNT, "0", max), true).is_err());
    }
    assert!(PurchaseRequest::decode(&vec![b' '; 1025]).is_err());
    assert!(PurchaseRequest::decode(&[]).is_err());
}
#[test]
fn configuration_is_default_off_and_fails_closed() {
    assert!(!Settings::default().valid());
    assert!(!Settings::from_lookup(|_| None).valid());
    assert!(!Settings::default().premium_snapshot_available);
    assert!(settings().valid());
    let mut cases = Vec::new();
    let mut s = settings();
    s.delivery_enabled = false;
    cases.push(s);
    let mut s = settings();
    s.environment = "production".into();
    cases.push(s);
    let mut s = settings();
    s.requests_per_minute = 0;
    cases.push(s);
    let mut s = settings();
    s.max_pending_operations = 100001;
    cases.push(s);
    for limit in [0, 100001] {
        let mut s = settings();
        s.max_pending_services = limit;
        cases.push(s);
    }
    let mut s = settings();
    s.source_authority.clear();
    cases.push(s);
    let mut s = settings();
    s.peer_identity = "\n".into();
    cases.push(s);
    let mut s = settings();
    s.enabled_unit_kinds = vec!["OTHER".into()];
    cases.push(s);
    let mut s = settings();
    s.enabled_unit_kinds.push("ITEM".into());
    cases.push(s);
    for s in cases {
        assert!(!s.valid());
    }
}
#[derive(Debug, Clone, Copy)]
struct TestAccounts;
impl Accounts for TestAccounts {
    async fn state(&self, c: &mut PgConnection, id: Uuid) -> Result<AccountState, Error> {
        let state: Option<String> =
            sqlx::query_scalar("SELECT state FROM purchase_test_accounts WHERE id=$1 FOR UPDATE")
                .bind(id)
                .fetch_optional(c)
                .await?;
        Ok(match state.as_deref() {
            Some("active") => AccountState::Active,
            Some("restricted") => AccountState::Restricted,
            None => AccountState::Missing,
            _ => AccountState::Unknown,
        })
    }
}
impl AccountStateReader for TestAccounts {
    async fn state(&self, c: &mut PgConnection, id: Uuid) -> oteryn_wallet::AccountState {
        match Accounts::state(self, c, id).await {
            Ok(AccountState::Active) => oteryn_wallet::AccountState::Active,
            Ok(AccountState::Restricted) => oteryn_wallet::AccountState::Inactive,
            _ => oteryn_wallet::AccountState::Unknown,
        }
    }
}
impl CatalogAccess for TestAccounts {
    async fn account_state(
        &self,
        _: Uuid,
        _: &mut PgConnection,
    ) -> Result<CatalogAccountState, crate::catalog::Error> {
        Ok(CatalogAccountState::Active)
    }
    async fn permitted(
        &self,
        _: Uuid,
        _: Action,
        _: &mut PgConnection,
    ) -> Result<bool, crate::catalog::Error> {
        Ok(true)
    }
}
#[derive(Debug, Clone, Copy)]
struct Blocks;
impl TransferBlockCheck for Blocks {
    async fn permission(&self, _: &mut PgConnection, _: Uuid) -> TransferPermission {
        TransferPermission::Blocked
    }
}
#[derive(Debug, Clone)]
struct Audit {
    deny: bool,
    pause: Option<Arc<tokio::sync::Semaphore>>,
}
impl AuditHook for Audit {
    async fn adjustment(&self, c: &mut PgConnection, event: &AdjustmentAudit) -> bool {
        if self.deny {
            return false;
        }
        if let Some(pause) = &self.pause {
            let permit = pause.acquire().await.unwrap();
            permit.forget();
        }
        sqlx::query("INSERT INTO purchase_test_audit(id) VALUES($1)")
            .bind(event.operation_id)
            .execute(c)
            .await
            .is_ok()
    }
}
type TestWallet = Ledger<TestAccounts, Blocks, Audit>;
type TestPurchases = Purchases<TestAccounts, Blocks, Audit, TestAccounts>;
struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
    revision: String,
}
impl Database {
    async fn new() -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED T29 PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let admin = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        let schema = format!("purchase_test_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let search = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(24)
            .after_connect(move |c, _| {
                let search = search.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(search)
                        .execute(&mut *c)
                        .await?;
                    sqlx::query("SET statement_timeout='15s'")
                        .execute(c)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        oteryn_db::migrate(&pool).await.unwrap();
        sqlx::raw_sql("CREATE TABLE purchase_test_accounts(id uuid PRIMARY KEY,state text NOT NULL);CREATE TABLE purchase_test_audit(id uuid PRIMARY KEY)").execute(&pool).await.unwrap();
        let catalog = Catalog::parse(PRICE_LIST.as_bytes()).unwrap();
        let db = Self {
            pool,
            admin,
            schema,
            revision: catalog.revision().into(),
        };
        db.account(ACCOUNT, "active").await;
        let store = CatalogStore::new(db.pool.clone(), CatalogFlags { enabled: true });
        let actor = uuid(ACCOUNT).unwrap();
        store
            .import(PRICE_LIST.as_bytes(), actor, &TestAccounts)
            .await
            .unwrap();
        store
            .activate(&db.revision, actor, &TestAccounts)
            .await
            .unwrap();
        Some(db)
    }
    async fn account(&self, id: &str, state: &str) {
        sqlx::query("INSERT INTO purchase_test_accounts(id,state) VALUES($1,$2) ON CONFLICT(id) DO UPDATE SET state=excluded.state").bind(uuid(id).unwrap()).bind(state).execute(&self.pool).await.unwrap();
    }
    fn wallet(&self) -> TestWallet {
        Ledger::new(
            self.pool.clone(),
            WalletFlags { enabled: true },
            TestAccounts,
            Blocks,
            Audit {
                deny: false,
                pause: None,
            },
        )
    }
    fn premium(&self, premium_enabled: bool) -> crate::premium::repository::Ledger {
        crate::premium::repository::Ledger::new(
            self.pool.clone(),
            std::sync::Arc::new(crate::loyalty::stream::http::DatabaseAccounts),
            premium_enabled,
        )
    }
    fn service(&self, s: Settings) -> TestPurchases {
        Purchases::new(
            self.pool.clone(),
            s,
            self.wallet(),
            TestAccounts,
            self.premium(true),
        )
    }
    async fn fund(&self, account: &str, amount: i64) {
        self.wallet()
            .adjust(
                Uuid::now_v7(),
                uuid(account).unwrap(),
                amount,
                Uuid::now_v7(),
                "test funding",
            )
            .await
            .unwrap();
    }
    async fn count(&self, table: &str) -> i64 {
        // Call sites pass only test-owned constant table identifiers.
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    async fn assert_only_house_wallet(&self) {
        let (player_wallets, house_wallets): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*) FILTER (WHERE account_id <> $1),
                    COUNT(*) FILTER (WHERE account_id = $1)
             FROM wallet_accounts",
        )
        .bind(Uuid::nil())
        .fetch_one(&self.pool)
        .await
        .unwrap();
        assert_eq!(player_wallets, 0, "no player wallet should be created");
        assert_eq!(house_wallets, 1, "the Bazaar house wallet must exist");
    }
    async fn finish(self) {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema)
            .await
            .unwrap();
        self.admin.close().await;
    }
}
#[tokio::test]
async fn db_wire_golden_purchase_balance_history_and_intent() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    db.fund(ACCOUNT, 1250).await;
    let service = db.service(settings());
    let balance = service
        .read(&read_request(false, ACCOUNT, "0", 32), false)
        .await
        .unwrap();
    let actual = value(&balance);
    let mut expected = value(&fixture("balance-response.valid.json"));
    set(
        &mut expected,
        "read_at",
        actual.get("read_at").unwrap().clone(),
    );
    assert_eq!(balance, canonical::encode(&expected).unwrap());
    let raw = request(&db.revision);
    let bytes = service.purchase(&raw).await.unwrap();
    let actual = value(&bytes);
    let mut expected = value(&fixture("purchase-answer.accepted.json"));
    for key in ["request_digest", "order_id", "units", "decided_at"] {
        set(&mut expected, key, actual.get(key).unwrap().clone());
    }
    assert_eq!(
        string(&actual, "request_digest"),
        hex::encode(Sha256::digest(&raw))
    );
    assert_eq!(bytes, canonical::encode(&expected).unwrap());
    assert_eq!(array(&actual, "units").len(), 1);
    let unit = &array(&actual, "units")[0];
    for key in ["entitlement_id", "delivery_operation_id"] {
        assert!(uuid(string(unit, key)).is_ok());
    }
    assert_eq!(string(unit, "unit_kind"), "ITEM");
    let row = sqlx::query("SELECT intent_bytes,binding_digest FROM store_operations")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let intent: Vec<u8> = row.get("intent_bytes");
    let v = value(&intent);
    let mut expected = value(&fixture("intent.deliver-item.json"));
    for key in [
        "source_revision",
        "operation_id",
        "order_id",
        "entitlement_id",
        "catalog_revision",
        "issued_at_source",
    ] {
        set(&mut expected, key, v.get(key).unwrap().clone());
    }
    assert_eq!(intent, canonical::encode(&expected).unwrap());
    assert_eq!(
        row.get::<String, _>("binding_digest"),
        hex::encode(Sha256::digest(&intent))
    );
    assert_eq!(
        string(&v, "operation_id"),
        string(unit, "delivery_operation_id")
    );
    assert_eq!(string(&v, "entitlement_id"), string(unit, "entitlement_id"));
    let history = service
        .read(&read_request(true, ACCOUNT, "0", 32), true)
        .await
        .unwrap();
    let v = value(&history);
    let entries = array(&v, "entries");
    assert_eq!(entries.len(), 2);
    let mut expected = value(&fixture("history-response.valid.json"));
    let mut gold = array(&expected, "entries").to_vec();
    for i in 0..2 {
        for key in ["entry_id", "created_at"] {
            set(&mut gold[i], key, entries[i].get(key).unwrap().clone());
        }
    }
    set(
        &mut gold[0],
        "order_id",
        actual.get("order_id").unwrap().clone(),
    );
    set(&mut gold[0], "offer_key", text("potion-pack-10"));
    set(&mut gold[1], "kind", text("OPERATOR_ADJUSTMENT"));
    set(&mut gold[1], "available_delta", text("1250"));
    set(&mut expected, "entries", Value::Array(gold));
    set(&mut expected, "next_before_entry_id", text("0"));
    assert_eq!(history, canonical::encode(&expected).unwrap());
    assert_eq!(db.count("store_orders").await, 1);
    assert_eq!(db.count("store_operations").await, 1);
    assert_eq!(db.count("wallet_operations").await, 2);
    assert_eq!(db.count("purchase_test_audit").await, 2);
    let kind: String = sqlx::query_scalar("SELECT kind FROM wallet_operations WHERE id=$1")
        .bind(uuid(string(&value(&raw), "purchase_request_id")).unwrap())
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(kind, "store_purchase");
    db.finish().await;
}
#[tokio::test]
async fn db_exact_replay_and_conflicting_reuse() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    db.fund(ACCOUNT, 1000).await;
    let service = db.service(settings());
    let raw = request(&db.revision);
    let first = service.purchase(&raw).await.unwrap();
    db.account(ACCOUNT, "restricted").await;
    sqlx::query("UPDATE store_active_catalog SET catalog_revision=NULL WHERE id=1")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(service.purchase(&raw).await.unwrap(), first);
    assert_eq!(
        service.purchase(&change(&raw, "quantity", number(2))).await,
        Err(Error::Conflict)
    );
    assert_eq!(
        service
            .purchase(&change(&raw, "account_id", text(Uuid::now_v7())))
            .await,
        Err(Error::Conflict)
    );
    assert_eq!(db.count("wallet_entries").await, 2);
    assert_eq!(db.count("store_purchase_requests").await, 1);
    assert_eq!(db.count("store_operations").await, 1);
    assert_eq!(db.count("purchase_test_audit").await, 2);
    db.finish().await;
}
// Oteryn/Oteryn-Game@cadfdd03dd5eb0fcef071d54162805336d301f50,
// rulesets/economy/store/catalogue.json. The digest is the Game D2(b) quote revision.
const GAME_CATALOGUE: &[u8] = include_bytes!("../tests/fixtures/game-runtime-catalogue.json");
const GAME_REVISION: &str = "451c944aa7b6ab9d27cfce868fcf4949c8996a7b6857cc2641e2c296fd415c8c";

#[tokio::test]
async fn db_purchase_accepts_active_game_catalogue_revision_and_rejects_mismatches() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    let store = CatalogStore::new(db.pool.clone(), CatalogFlags { enabled: true });
    let actor = uuid(ACCOUNT).unwrap();
    let revision = store
        .import(GAME_CATALOGUE, actor, &TestAccounts)
        .await
        .unwrap();
    assert_eq!(revision, GAME_REVISION);
    assert_eq!(
        store.active().await.unwrap().unwrap().revision(),
        db.revision
    );
    store
        .activate(GAME_REVISION, actor, &TestAccounts)
        .await
        .unwrap();
    assert_eq!(
        store.active().await.unwrap().unwrap().revision(),
        GAME_REVISION
    );

    db.fund(ACCOUNT, 100).await;
    let service = db.service(settings());
    let raw = change(
        &request(GAME_REVISION),
        "offer_key",
        text("store:exercise-sword"),
    );
    let raw = change(&raw, "unit_price", text("25"));
    let accepted = value(&service.purchase(&raw).await.unwrap());
    assert_eq!(string(&accepted, "result"), "ACCEPTED");
    let unit = &array(&accepted, "units")[0];
    let intent: Vec<u8> =
        sqlx::query_scalar("SELECT intent_bytes FROM store_operations WHERE operation_id=$1")
            .bind(uuid(string(unit, "delivery_operation_id")).unwrap())
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let intent = value(&intent);
    assert_eq!(string(&intent, "catalog_revision"), GAME_REVISION);
    assert_eq!(string(&intent, "grant_key"), "oteryn:item.tibia.i28552");
    assert_eq!(string(&intent, "grant_revision"), "1");
    assert_eq!(intent.get("quantity"), Some(&number(1)));

    let stale = change(&unique(&raw), "catalog_revision", text(&db.revision));
    let refused = service.purchase(&stale).await.unwrap();
    assert_eq!(string(&value(&refused), "result"), "STALE_QUOTE");
    assert_eq!(service.purchase(&stale).await.unwrap(), refused);
    assert_eq!(db.count("store_orders").await, 1);
    assert_eq!(db.count("wallet_entries").await, 2);
    db.finish().await;
}
#[tokio::test]
async fn db_refusals_are_terminal_and_create_only_answers() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    let service = db.service(settings());
    let raw = request(&db.revision);
    let insufficient = service.purchase(&raw).await.unwrap();
    let v = value(&insufficient);
    let mut golden = value(&fixture("purchase-answer.insufficient-balance.json"));
    for key in ["request_digest", "decided_at"] {
        set(&mut golden, key, v.get(key).unwrap().clone());
    }
    assert_eq!(insufficient, canonical::encode(&golden).unwrap());
    db.assert_only_house_wallet().await;
    assert_eq!(db.count("wallet_operations").await, 0);
    assert_eq!(db.count("purchase_test_audit").await, 0);
    db.fund(ACCOUNT, 1000).await;
    assert_eq!(service.purchase(&raw).await.unwrap(), insufficient);
    for (key, new, result) in [
        ("catalog_revision", text("0".repeat(64)), "STALE_QUOTE"),
        ("offer_key", text("missing"), "OFFER_UNAVAILABLE"),
        ("unit_price", text("251"), "STALE_QUOTE"),
        ("quantity", number(11), "OFFER_UNAVAILABLE"),
    ] {
        let input = change(&unique(&raw), key, new);
        let bytes = service.purchase(&input).await.unwrap();
        assert_eq!(string(&value(&bytes), "result"), result);
        assert_eq!(service.purchase(&input).await.unwrap(), bytes);
    }
    // D1: the Store wire carries `COINS` only, so another currency is a bad request.
    let answers = db.count("store_purchase_requests").await;
    let other = change(&unique(&raw), "currency", text("TRANSFERABLE_COINS"));
    assert!(matches!(
        service.purchase(&other).await,
        Err(Error::Invalid)
    ));
    assert_eq!(db.count("store_purchase_requests").await, answers);
    let mut off = settings();
    off.enabled_unit_kinds.clear();
    let bytes = db.service(off).purchase(&unique(&raw)).await.unwrap();
    assert_eq!(string(&value(&bytes), "result"), "PURCHASE_DISABLED");
    for state in ["restricted", "unknown"] {
        db.account(ACCOUNT, state).await;
        let bytes = service.purchase(&unique(&raw)).await.unwrap();
        assert_eq!(string(&value(&bytes), "result"), "ACCOUNT_RESTRICTED");
    }
    let bytes = service
        .purchase(&change(&unique(&raw), "account_id", text(Uuid::now_v7())))
        .await
        .unwrap();
    assert_eq!(string(&value(&bytes), "result"), "ACCOUNT_RESTRICTED");
    assert_eq!(db.count("store_orders").await, 0);
    assert_eq!(db.count("wallet_entries").await, 1);
    assert_eq!(db.count("store_operations").await, 0);
    db.finish().await;
}
#[tokio::test]
async fn db_concurrent_purchases_and_identical_retries_charge_once() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    db.fund(ACCOUNT, 1000).await;
    let service = Arc::new(db.service(settings()));
    let raw = request(&db.revision);
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let service = service.clone();
        let input = unique(&raw);
        tasks.push(tokio::spawn(async move {
            service.purchase(&input).await.unwrap()
        }));
    }
    let mut accepted = 0;
    let mut refused = 0;
    for task in tasks {
        match string(&value(&task.await.unwrap()), "result") {
            "ACCEPTED" => accepted += 1,
            "INSUFFICIENT_BALANCE" => refused += 1,
            other => panic!("{other}"),
        }
    }
    assert_eq!((accepted, refused), (4, 12));
    assert_eq!(
        db.wallet()
            .balance(uuid(ACCOUNT).unwrap())
            .await
            .unwrap()
            .available,
        0
    );
    db.fund(ACCOUNT, 250).await;
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let service = service.clone();
        let input = raw.clone();
        tasks.push(tokio::spawn(async move {
            service.purchase(&input).await.unwrap()
        }));
    }
    let mut answers = Vec::new();
    for task in tasks {
        answers.push(task.await.unwrap());
    }
    assert!(answers.iter().all(|a| a == &answers[0]));
    assert_eq!(string(&value(&answers[0]), "result"), "ACCEPTED");
    assert_eq!(db.count("store_orders").await, 5);
    assert_eq!(db.count("store_operations").await, 5);
    assert_eq!(db.count("wallet_entries").await, 7);
    assert_eq!(db.count("store_purchase_requests").await, 17);
    db.finish().await;
}

#[tokio::test]
async fn db_history_cursor_is_stable_private_and_zero_reads_do_not_create_rows() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    let service = db.service(settings());
    let zero = service
        .read(&read_request(false, ACCOUNT, "0", 32), false)
        .await
        .unwrap();
    assert_eq!(
        string(&array(&value(&zero), "balances")[0], "available"),
        "0"
    );
    db.assert_only_house_wallet().await;
    let empty = service
        .read(&read_request(true, ACCOUNT, "0", 32), true)
        .await
        .unwrap();
    assert!(array(&value(&empty), "entries").is_empty());
    db.assert_only_house_wallet().await;
    let other = Uuid::now_v7().to_string();
    db.account(&other, "active").await;
    db.fund(&other, 999).await;
    for _ in 0..3 {
        db.fund(ACCOUNT, 250).await;
    }
    service.purchase(&request(&db.revision)).await.unwrap();
    let first = value(
        &service
            .read(&read_request(true, ACCOUNT, "0", 1), true)
            .await
            .unwrap(),
    );
    assert_eq!(array(&first, "entries").len(), 1);
    let cursor = string(&first, "next_before_entry_id");
    assert_ne!(cursor, "0");
    assert!(cursor.parse::<u64>().is_ok());
    let raw = read_request(true, ACCOUNT, cursor, 2);
    let older = service.read(&raw, true).await.unwrap();
    db.fund(ACCOUNT, 25).await;
    assert_eq!(service.read(&raw, true).await.unwrap(), older);
    let older = value(&older);
    let entries = array(&older, "entries");
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|e| string(e,"entry_id").parse::<u64>().unwrap()<cursor.parse::<u64>().unwrap()));
    assert!(
        entries
            .iter()
            .all(|e| string(e, "available_delta") == "250")
    );
    for e in entries {
        assert_eq!(e.get("order_id"), Some(&Value::Null));
        assert_eq!(e.get("offer_key"), Some(&Value::Null));
        assert_eq!(e.get("quantity"), Some(&Value::Null));
    }
    let oldest = service
        .read(
            &read_request(true, ACCOUNT, string(&older, "next_before_entry_id"), 32),
            true,
        )
        .await
        .unwrap();
    let oldest = value(&oldest);
    assert_eq!(array(&oldest, "entries").len(), 1);
    assert_eq!(string(&oldest, "next_before_entry_id"), "0");
    let all = value(
        &service
            .read(
                &read_request(true, ACCOUNT, "18446744073709551615", 32),
                true,
            )
            .await
            .unwrap(),
    );
    assert_eq!(array(&all, "entries").len(), 5);
    assert!(
        !String::from_utf8(canonical::encode(&all).unwrap())
            .unwrap()
            .contains("operation_id")
    );
    assert_eq!(
        service
            .read(
                &read_request(false, &Uuid::now_v7().to_string(), "0", 32),
                false
            )
            .await,
        Err(Error::UnknownAccount)
    );
    db.account(ACCOUNT, "restricted").await;
    assert!(
        service
            .read(&read_request(false, ACCOUNT, "0", 32), false)
            .await
            .is_ok()
    );
    db.account(ACCOUNT, "unknown").await;
    assert_eq!(
        service
            .read(&read_request(false, ACCOUNT, "0", 32), false)
            .await,
        Err(Error::Unavailable)
    );
    db.finish().await;
}
#[tokio::test]
async fn db_storage_and_audit_failures_roll_back_debit_answer_order_and_outbox() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    db.fund(ACCOUNT, 1000).await;
    sqlx::raw_sql("CREATE FUNCTION reject_purchase_intent() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'test insertion failure'; END $$;CREATE TRIGGER reject_intent BEFORE INSERT ON store_operations FOR EACH STATEMENT EXECUTE FUNCTION reject_purchase_intent()").execute(&db.pool).await.unwrap();
    let raw = request(&db.revision);
    let service = db.service(settings());
    assert_eq!(service.purchase(&raw).await, Err(Error::Unavailable));
    for table in [
        "store_orders",
        "store_purchase_requests",
        "store_operations",
        "store_order_lines",
        "store_fulfilment_units",
    ] {
        assert_eq!(db.count(table).await, 0, "{table}");
    }
    assert_eq!(db.count("wallet_entries").await, 1);
    assert_eq!(db.count("wallet_operations").await, 1);
    assert_eq!(db.count("purchase_test_audit").await, 1);
    assert_eq!(
        db.wallet()
            .balance(uuid(ACCOUNT).unwrap())
            .await
            .unwrap()
            .available,
        1000
    );
    sqlx::query("DROP TRIGGER reject_intent ON store_operations")
        .execute(&db.pool)
        .await
        .unwrap();
    let wallet = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        TestAccounts,
        Blocks,
        Audit {
            deny: true,
            pause: None,
        },
    );
    assert_eq!(
        Purchases::new(
            db.pool.clone(),
            settings(),
            wallet,
            TestAccounts,
            db.premium(false)
        )
        .purchase(&raw)
        .await,
        Err(Error::Unavailable)
    );
    assert_eq!(db.count("store_purchase_requests").await, 0);
    // The exact same request can succeed after the transient failure is repaired.
    assert_eq!(
        string(&value(&service.purchase(&raw).await.unwrap()), "result"),
        "ACCEPTED"
    );
    assert_eq!(db.count("wallet_entries").await, 2);
    assert_eq!(db.count("store_operations").await, 1);
    db.finish().await;
}
#[tokio::test]
async fn db_pending_capacity_is_atomic_across_accounts_and_retryable() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    let other = Uuid::now_v7().to_string();
    db.account(&other, "active").await;
    db.fund(ACCOUNT, 250).await;
    db.fund(&other, 250).await;
    let mut s = settings();
    s.max_pending_operations = 1;
    let service = Arc::new(db.service(s));
    let raw = request(&db.revision);
    let second = change(&unique(&raw), "account_id", text(&other));
    let a = service.clone();
    let b = service.clone();
    let aa = raw.clone();
    let bb = second.clone();
    let (a, b) = tokio::join!(a.purchase(&aa), b.purchase(&bb));
    assert!(a.is_ok() != b.is_ok());
    assert!(a == Err(Error::Unavailable) || b == Err(Error::Unavailable));
    assert_eq!(db.count("store_orders").await, 1);
    assert_eq!(db.count("store_purchase_requests").await, 1);
    assert_eq!(db.count("wallet_entries").await, 3);
    sqlx::query("UPDATE store_operations SET state='COMMITTED'")
        .execute(&db.pool)
        .await
        .unwrap();
    let retry = if a.is_err() { raw } else { second };
    assert_eq!(
        string(&value(&service.purchase(&retry).await.unwrap()), "result"),
        "ACCEPTED"
    );
    assert_eq!(db.count("store_orders").await, 2);
    db.finish().await;
}
#[tokio::test]
async fn db_catalog_activation_waits_for_purchase_decision() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    db.fund(ACCOUNT, 1000).await;
    let changed = PRICE_LIST.replace("\"250\"", "\"300\"");
    let catalog = CatalogStore::new(db.pool.clone(), CatalogFlags { enabled: true });
    let actor = uuid(ACCOUNT).unwrap();
    let next = catalog
        .import(changed.as_bytes(), actor, &TestAccounts)
        .await
        .unwrap();
    let pause = Arc::new(tokio::sync::Semaphore::new(0));
    let wallet = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        TestAccounts,
        Blocks,
        Audit {
            deny: false,
            pause: Some(pause.clone()),
        },
    );
    let service = Arc::new(Purchases::new(
        db.pool.clone(),
        settings(),
        wallet,
        TestAccounts,
        db.premium(false),
    ));
    let input = request(&db.revision);
    let s = service.clone();
    let task = tokio::spawn(async move { s.purchase(&input).await.unwrap() });
    // Wait for the observable uncommitted account/catalog locks, without sleeps.
    // A lock timeout proves the pointer cannot be activated during the debit.
    let mut connection = db.pool.acquire().await.unwrap();
    let mut seen = false;
    for _ in 0..1000 {
        let waiting:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE relation='store_active_catalog'::regclass AND mode='RowShareLock' AND granted AND pid<>pg_backend_pid())").fetch_one(&mut *connection).await.unwrap();
        if waiting {
            seen = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(seen);
    let mut activation = Box::pin(catalog.activate(&next, actor, &TestAccounts));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut activation)
            .await
            .is_err()
    );
    pause.add_permits(1);
    let answer = task.await.unwrap();
    assert_eq!(string(&value(&answer), "total_price"), "250");
    activation.await.unwrap();
    let bytes = db
        .service(settings())
        .purchase(&unique(&request(&db.revision)))
        .await
        .unwrap();
    assert_eq!(string(&value(&bytes), "result"), "STALE_QUOTE");
    drop(connection);
    db.finish().await;
}
#[tokio::test]
async fn db_wallet_conflicts_and_unknown_state_deny_without_stored_answer() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    db.fund(ACCOUNT, 1000).await;
    let raw = request(&db.revision);
    let key = uuid(string(&value(&raw), "purchase_request_id")).unwrap();
    db.wallet()
        .adjust(
            key,
            uuid(ACCOUNT).unwrap(),
            1,
            Uuid::now_v7(),
            "unrelated adjustment",
        )
        .await
        .unwrap();
    assert_eq!(
        db.service(settings()).purchase(&raw).await,
        Err(Error::Unavailable)
    );
    assert_eq!(db.count("store_purchase_requests").await, 0);
    assert_eq!(db.count("store_orders").await, 0);
    assert_eq!(
        db.wallet()
            .balance(uuid(ACCOUNT).unwrap())
            .await
            .unwrap()
            .available,
        1001
    );
    let mut tx = db.pool.begin().await.unwrap();
    let wallet = db
        .wallet()
        .with_adjustment_kind(oteryn_wallet::AdjustmentKind::StorePurchase);
    for (amount, actor, reason) in [
        (1, uuid(ACCOUNT).unwrap(), format!("store-purchase:{key}")),
        (-1, Uuid::now_v7(), format!("store-purchase:{key}")),
        (-1, uuid(ACCOUNT).unwrap(), "bad reason".into()),
    ] {
        assert!(
            wallet
                .adjust_in(
                    &mut tx,
                    Uuid::now_v7(),
                    uuid(ACCOUNT).unwrap(),
                    amount,
                    actor,
                    &reason
                )
                .await
                .is_err()
        );
    }
    assert!(
        wallet
            .numeric_history_in(
                &mut tx,
                uuid(ACCOUNT).unwrap(),
                oteryn_wallet::NumericHistoryPage {
                    before: 0,
                    limit: 0
                }
            )
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
    db.finish().await;
}
fn http_request(path: &str, raw: Vec<u8>, peer: bool) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(raw))
        .unwrap();
    if peer {
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(
                Identity::san(PEER).unwrap(),
            ));
    }
    request
}
async fn call(router: Router, request: Request<Body>, status: StatusCode) -> Vec<u8> {
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), status);
    assert_eq!(response.headers()["cache-control"], "no-store");
    if status == StatusCode::TOO_MANY_REQUESTS {
        assert!(
            response.headers()["retry-after"]
                .to_str()
                .unwrap()
                .parse::<u32>()
                .unwrap()
                >= 1
        );
    }
    let bytes = to_bytes(response.into_body(), 12289)
        .await
        .unwrap()
        .to_vec();
    if status != StatusCode::OK {
        assert!(bytes.is_empty());
    }
    bytes
}
#[tokio::test]
async fn db_http_guard_transport_and_source_failures_are_empty() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    let raw = read_request(false, ACCOUNT, "0", 32);
    let router = http::router(db.service(settings()), vec![]);
    call(
        router.clone(),
        http_request(http::BALANCE_PATH, raw.clone(), true),
        StatusCode::OK,
    )
    .await;
    let mut forged = http_request(http::BALANCE_PATH, raw.clone(), false);
    forged.headers_mut().insert(
        "ssl-client-verify",
        ::http::HeaderValue::from_static("SUCCESS"),
    );
    call(router.clone(), forged, StatusCode::UNAUTHORIZED).await;
    let mut wrong = http_request(http::BALANCE_PATH, raw.clone(), false);
    wrong
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(
            Identity::san("other").unwrap(),
        ));
    call(router.clone(), wrong, StatusCode::UNAUTHORIZED).await;
    call(
        http::router(db.service(Settings::default()), vec![]),
        http_request(http::BALANCE_PATH, vec![], false),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    let overlap = vec![Binding {
        identity: Identity::san(PEER).unwrap(),
        group: "premium".into(),
    }];
    call(
        http::router(db.service(settings()), overlap),
        http_request(http::BALANCE_PATH, raw.clone(), true),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    let alias = vec![Binding {
        identity: Identity::san("other").unwrap(),
        group: http::GROUP.into(),
    }];
    call(
        http::router(db.service(settings()), alias),
        http_request(http::BALANCE_PATH, raw.clone(), true),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    call(
        router.clone(),
        http_request(
            http::BALANCE_PATH,
            change(&raw, "source_authority", text("other-source")),
            true,
        ),
        StatusCode::UNAUTHORIZED,
    )
    .await;
    call(
        router.clone(),
        http_request(
            http::BALANCE_PATH,
            [raw.clone(), b"\n".to_vec()].concat(),
            true,
        ),
        StatusCode::BAD_REQUEST,
    )
    .await;
    for (name, value, status) in [
        ("content-length", "513", StatusCode::PAYLOAD_TOO_LARGE),
        ("content-length", "00", StatusCode::PAYLOAD_TOO_LARGE),
        ("transfer-encoding", "chunked", StatusCode::BAD_REQUEST),
        ("content-encoding", "gzip", StatusCode::BAD_REQUEST),
        ("content-type", "text/plain", StatusCode::BAD_REQUEST),
    ] {
        let mut r = http_request(http::BALANCE_PATH, raw.clone(), true);
        r.headers_mut().insert(
            ::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            ::http::HeaderValue::from_str(value).unwrap(),
        );
        call(router.clone(), r, status).await;
    }
    call(
        router.clone(),
        http_request(
            http::BALANCE_PATH,
            read_request(false, &Uuid::now_v7().to_string(), "0", 32),
            true,
        ),
        StatusCode::NOT_FOUND,
    )
    .await;
    call(
        router.clone(),
        http_request(
            http::HISTORY_PATH,
            read_request(true, ACCOUNT, "0", 32),
            true,
        ),
        StatusCode::OK,
    )
    .await;
    let mut parameters = http_request(http::BALANCE_PATH, raw.clone(), true);
    parameters.headers_mut().insert(
        "content-type",
        ::http::HeaderValue::from_static("Application/JSON; charset=utf-8"),
    );
    parameters.headers_mut().insert(
        "content-encoding",
        ::http::HeaderValue::from_static("IDENTITY"),
    );
    call(router.clone(), parameters, StatusCode::OK).await;
    call(
        router.clone(),
        http_request(http::BALANCE_PATH, vec![b' '; 513], true),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let mut both = http_request(http::BALANCE_PATH, raw.clone(), true);
    both.headers_mut()
        .insert("content-length", ::http::HeaderValue::from_static("513"));
    both.headers_mut()
        .insert("content-type", ::http::HeaderValue::from_static("bad"));
    call(router.clone(), both, StatusCode::PAYLOAD_TOO_LARGE).await;
    let wrong_source = change(
        &read_request(true, ACCOUNT, "bad", 32),
        "source_authority",
        text("other-source"),
    );
    call(
        router.clone(),
        http_request(http::HISTORY_PATH, wrong_source, true),
        StatusCode::UNAUTHORIZED,
    )
    .await;
    let purchase = request(&db.revision);
    let bytes = call(
        router.clone(),
        http_request(http::PURCHASE_PATH, purchase.clone(), true),
        StatusCode::OK,
    )
    .await;
    assert_eq!(string(&value(&bytes), "result"), "INSUFFICIENT_BALANCE");
    call(
        router,
        http_request(
            http::PURCHASE_PATH,
            change(&purchase, "quantity", number(2)),
            true,
        ),
        StatusCode::CONFLICT,
    )
    .await;
    db.finish().await;
}
#[tokio::test]
async fn db_peer_and_account_limits_have_contract_precedence_and_shared_scope() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    let mut s = settings();
    s.requests_per_minute = 2;
    let router = http::router(db.service(s), vec![]);
    for _ in 0..2 {
        call(
            router.clone(),
            http_request(http::BALANCE_PATH, vec![], true),
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    call(
        router.clone(),
        http_request(http::BALANCE_PATH, vec![], true),
        StatusCode::TOO_MANY_REQUESTS,
    )
    .await;
    call(
        router,
        http_request(http::BALANCE_PATH, vec![], false),
        StatusCode::UNAUTHORIZED,
    )
    .await;
    sqlx::query("DELETE FROM store_wire_limits")
        .execute(&db.pool)
        .await
        .unwrap();
    let mut s = settings();
    s.purchases_per_account_per_minute = 1;
    s.reads_per_account_per_minute = 1;
    let a = http::router(db.service(s.clone()), vec![]);
    let b = http::router(db.service(s), vec![]);
    let raw = request(&db.revision);
    call(
        a.clone(),
        http_request(http::PURCHASE_PATH, raw.clone(), true),
        StatusCode::OK,
    )
    .await;
    call(
        b.clone(),
        http_request(http::PURCHASE_PATH, raw, true),
        StatusCode::TOO_MANY_REQUESTS,
    )
    .await;
    call(
        a,
        http_request(
            http::BALANCE_PATH,
            read_request(false, ACCOUNT, "0", 32),
            true,
        ),
        StatusCode::OK,
    )
    .await;
    call(
        b,
        http_request(
            http::HISTORY_PATH,
            read_request(true, ACCOUNT, "0", 32),
            true,
        ),
        StatusCode::TOO_MANY_REQUESTS,
    )
    .await;
    assert_eq!(db.count("store_purchase_requests").await, 1);
    db.finish().await;
}

#[tokio::test]
async fn db_offer_bounds_and_unit_flags_follow_first_refusal_order() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    db.fund(ACCOUNT, 10000).await;
    let catalog = CatalogStore::new(db.pool.clone(), CatalogFlags { enabled: true });
    let actor = uuid(ACCOUNT).unwrap();
    // Owner D1: an offer quoted in another currency never reaches the active catalog.
    assert!(matches!(
        catalog
            .import(
                PRICE_LIST.replace("COINS", "TRANSFERABLE_COINS").as_bytes(),
                actor,
                &TestAccounts
            )
            .await,
        Err(CatalogError::InvalidDocument)
    ));
    for (document, price, quantity, expected, kinds) in [
        (
            PRICE_LIST.replace("\"purchasable\":true", "\"purchasable\":false"),
            "251",
            1,
            "OFFER_UNAVAILABLE",
            vec![],
        ),
        (
            PRICE_LIST.to_owned(),
            "251",
            1,
            "PURCHASE_DISABLED",
            vec!["PREMIUM_TIME"],
        ),
        (
            std::str::from_utf8(PREMIUM_CATALOG)
                .unwrap()
                .replace("premium-30d", "potion-pack-10"),
            "250",
            1,
            "PURCHASE_DISABLED",
            vec!["ITEM"],
        ),
        (
            PRICE_LIST.replace("ITEM", "COSMETIC"),
            "250",
            1,
            "PURCHASE_DISABLED",
            vec![],
        ),
        (
            PRICE_LIST.replace("\"250\"", "\"9223372036854775807\""),
            "9223372036854775807",
            2,
            "OFFER_UNAVAILABLE",
            vec!["ITEM"],
        ),
        (
            PRICE_LIST.replace("\"quantity\":10", "\"quantity\":65535"),
            "250",
            2,
            "OFFER_UNAVAILABLE",
            vec!["ITEM"],
        ),
        (PRICE_LIST.to_owned(), "250", 2, "ACCEPTED", vec!["ITEM"]),
        (
            PRICE_LIST.replace("ITEM", "COSMETIC"),
            "250",
            1,
            "PURCHASE_DISABLED",
            vec!["COSMETIC"],
        ),
        (PRICE_LIST.to_owned(), "250", 1, "ACCEPTED", vec!["ITEM"]),
    ] {
        let revision = catalog
            .import(document.as_bytes(), actor, &TestAccounts)
            .await
            .unwrap();
        catalog
            .activate(&revision, actor, &TestAccounts)
            .await
            .unwrap();
        let mut raw = unique(&request(&revision));
        raw = change(&raw, "unit_price", text(price));
        raw = change(&raw, "quantity", number(quantity));
        let mut s = settings();
        s.enabled_unit_kinds = kinds.into_iter().map(str::to_owned).collect();
        let bytes = db.service(s).purchase(&raw).await.unwrap();
        assert_eq!(string(&value(&bytes), "result"), expected, "{document}");
    }
    assert_eq!(db.count("store_orders").await, 2);
    assert_eq!(db.count("wallet_entries").await, 3);
    let quantities: Vec<i32> =
        sqlx::query_scalar("SELECT quantity FROM store_fulfilment_units ORDER BY quantity")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(quantities, vec![10, 20]);
    db.finish().await;
}
/// Regression (owner D1): an imported Game offer key with `:` is purchasable;
/// the import used to refuse it, leaving only `OFFER_UNAVAILABLE`.
#[tokio::test]
async fn db_game_colon_offer_key_is_purchasable() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    db.fund(ACCOUNT, 1000).await;
    let catalog = CatalogStore::new(db.pool.clone(), CatalogFlags { enabled: true });
    let actor = uuid(ACCOUNT).unwrap();
    let revision = catalog
        .import(
            PRICE_LIST
                .replace("potion-pack-10", "store:exercise-sword")
                .as_bytes(),
            actor,
            &TestAccounts,
        )
        .await
        .unwrap();
    catalog
        .activate(&revision, actor, &TestAccounts)
        .await
        .unwrap();
    let raw = change(
        &unique(&request(&revision)),
        "offer_key",
        text("store:exercise-sword"),
    );
    let bytes = db.service(settings()).purchase(&raw).await.unwrap();
    assert_eq!(string(&value(&bytes), "result"), "ACCEPTED");
    let key: String = sqlx::query_scalar("SELECT offer_key FROM store_order_lines")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(key, "store:exercise-sword");
    db.finish().await;
}
#[tokio::test]
async fn db_wallet_upgrade_preserves_existing_rows_and_uuid_history() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED T29 PostgreSQL upgrade test: PORTAL_TEST_DATABASE_URL is unset");
        return;
    };
    let admin = PgPool::connect(&url).await.unwrap();
    let schema = format!("purchase_upgrade_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .unwrap();
    let search = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(2)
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
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261105151420_t26_wallet.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(
        include_str!("../../../migrations/20261115225000_fix_a3-l6_incoming_capacity.sql")
            .split("-- Preserve")
            .next()
            .unwrap(),
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql("CREATE TABLE purchase_test_accounts(id uuid PRIMARY KEY,state text NOT NULL);CREATE TABLE purchase_test_audit(id uuid PRIMARY KEY)").execute(&pool).await.unwrap();
    sqlx::raw_sql(crate::codes::tests::NO_COIN_DEBT_STUB)
        .execute(&pool)
        .await
        .unwrap();
    crate::codes::tests::migrate_checkout_capacity(&pool).await;
    sqlx::query("INSERT INTO purchase_test_accounts VALUES($1,'active')")
        .bind(uuid(ACCOUNT).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let wallet = Ledger::new(
        pool.clone(),
        WalletFlags { enabled: true },
        TestAccounts,
        Blocks,
        Audit {
            deny: false,
            pause: None,
        },
    );
    let account = uuid(ACCOUNT).unwrap();
    wallet
        .adjust(
            Uuid::now_v7(),
            account,
            1000,
            Uuid::now_v7(),
            "before upgrade",
        )
        .await
        .unwrap();
    // Persist the original T26 reservation rows before applying the wire upgrade.
    let reservation = Uuid::now_v7();
    let mut seed = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'reserve',$2,50)",
    )
    .bind(reservation)
    .bind(account)
    .execute(&mut *seed)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
         VALUES($1,$2,$3,-50,50)",
    )
    .bind(Uuid::now_v7())
    .bind(reservation)
    .bind(account)
    .execute(&mut *seed)
    .await
    .unwrap();
    sqlx::query("INSERT INTO wallet_reservations(id,account_id,amount) VALUES($1,$2,50)")
        .bind(reservation)
        .bind(account)
        .execute(&mut *seed)
        .await
        .unwrap();
    seed.commit().await.unwrap();
    let before = wallet
        .history(account, oteryn_wallet::HistoryPage::default())
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261105220208_t29_wallet_wire.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        wallet
            .history(account, oteryn_wallet::HistoryPage::default())
            .await
            .unwrap(),
        before
    );
    let balance = wallet.balance(account).await.unwrap();
    assert_eq!((balance.available, balance.reserved), (950, 50));
    let retained = sqlx::query_as::<_, (Uuid, i64, String)>(
        "SELECT account_id,amount,status FROM wallet_reservations WHERE id=$1",
    )
    .bind(reservation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(retained, (account, 50, "active".into()));
    let mut tx = pool.begin().await.unwrap();
    let numeric = wallet
        .numeric_history_in(
            &mut tx,
            account,
            oteryn_wallet::NumericHistoryPage {
                before: 0,
                limit: 32,
            },
        )
        .await
        .unwrap();
    assert_eq!(numeric.len(), 2);
    assert!(numeric[0].sequence > numeric[1].sequence);
    tx.commit().await.unwrap();
    // The default T55 API retains the operator classification after migration.
    let key = Uuid::now_v7();
    let mut tx = pool.begin().await.unwrap();
    wallet
        .adjust_in(&mut tx, key, account, -10, Uuid::now_v7(), "after upgrade")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let kind: String = sqlx::query_scalar("SELECT kind FROM wallet_operations WHERE id=$1")
        .bind(key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kind, "adjustment");
    assert!(
        sqlx::query("UPDATE wallet_entries SET available_delta=0")
            .execute(&pool)
            .await
            .is_err()
    );
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}

#[derive(Debug, Clone)]
struct PurchaseIdentityBarrier {
    entered: Arc<tokio::sync::Barrier>,
    release: Arc<tokio::sync::Barrier>,
    pid: Arc<std::sync::atomic::AtomicI32>,
}
impl Accounts for PurchaseIdentityBarrier {
    async fn state(
        &self,
        connection: &mut PgConnection,
        account: Uuid,
    ) -> Result<AccountState, Error> {
        let state = Accounts::state(&DatabaseAccounts, connection, account).await?;
        // Keep deadlock detection later than the refusal deadline. A broken
        // order must fail deterministically, independent of victim selection.
        sqlx::query("SET LOCAL deadlock_timeout='10s'")
            .execute(&mut *connection)
            .await?;
        sqlx::query("SET LOCAL lock_timeout='500ms'")
            .execute(&mut *connection)
            .await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(connection)
            .await?;
        self.pid.store(pid, std::sync::atomic::Ordering::SeqCst);
        self.entered.wait().await;
        self.release.wait().await;
        Ok(state)
    }
}

#[tokio::test]
async fn postgres_shop_balance_and_production_purchase_identity_lock_order() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await else {
        return;
    };
    let account = uuid(ACCOUNT).unwrap();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'lock-order@example.invalid',now(),'test','active','en')").bind(account).execute(&db.pool).await.unwrap();
    db.fund(ACCOUNT, 1000).await;
    let barrier = PurchaseIdentityBarrier {
        entered: Arc::new(tokio::sync::Barrier::new(2)),
        release: Arc::new(tokio::sync::Barrier::new(2)),
        pid: Arc::new(std::sync::atomic::AtomicI32::new(0)),
    };
    let wallet = Ledger::new(
        db.pool.clone(),
        WalletFlags { enabled: true },
        DatabaseAccounts,
        DatabaseAccounts,
        DatabaseAccounts,
    );
    let purchases = Purchases::new(
        db.pool.clone(),
        settings(),
        wallet,
        barrier.clone(),
        db.premium(false),
    );
    let raw = request(&db.revision);
    let purchase = tokio::spawn(async move { purchases.purchase(&raw).await });
    barrier.entered.wait().await;
    let backend = crate::web::configured_backend(db.pool.clone(), None);
    let shop = tokio::spawn(async move { backend.balance(account).await });
    // Observe the shop's first blocking lock with production adapters. The
    // purchase holds identity; the shop must not hold wallet while waiting.
    let pid = barrier.pid.load(std::sync::atomic::Ordering::SeqCst);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    barrier.release.wait().await;
    let (purchase, shop) = tokio::join!(purchase, shop);
    assert!(
        purchase.unwrap().is_ok(),
        "purchase refused after identity/wallet inversion"
    );
    assert!(
        shop.unwrap().is_ok(),
        "shop refused after identity/wallet inversion"
    );
    db.finish().await;
    eprintln!(
        "PG postgres_shop_balance_and_production_purchase_identity_lock_order {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn postgres_transfer_prepares_complete_identity_set_before_wallets() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await else {
        return;
    };
    let first = uuid(ACCOUNT).unwrap();
    let second = Uuid::now_v7();
    for (account, email) in [
        (first, "first@example.invalid"),
        (second, "second@example.invalid"),
    ] {
        sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,$2,now(),'test','active','en')").bind(account).bind(email).execute(&db.pool).await.unwrap();
    }
    db.fund(ACCOUNT, 1000).await;
    let mut identity = db.pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *identity)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(second)
        .execute(&mut *identity)
        .await
        .unwrap();
    let backend = crate::web::configured_backend(db.pool.clone(), None);
    let transfer =
        tokio::spawn(async move { backend.transfer(first, Uuid::now_v7(), second, 1).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut observer = db.pool.begin().await.unwrap();
    let wallet =
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE NOWAIT")
            .bind(first)
            .execute(&mut *observer)
            .await;
    observer.rollback().await.unwrap();
    identity.commit().await.unwrap();
    assert!(transfer.await.unwrap().is_ok());
    assert!(wallet.is_ok(), "first wallet locked before second identity");
    db.finish().await;
    eprintln!(
        "PG postgres_transfer_prepares_complete_identity_set_before_wallets {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[test]
fn preprod_lookup_uses_core_environment_spelling() {
    let configured = Settings::from_lookup(|key| match key {
        "OTERYN_ENV" => Some("preprod".into()),
        "PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED"
        | "PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED" => Some("true".into()),
        "PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY" => Some(SOURCE.into()),
        "PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY" => Some(PEER.into()),
        _ => None,
    });
    assert!(configured.valid());
    let production = Settings {
        environment: "production".into(),
        ..configured
    };
    assert!(!production.valid());
}

#[tokio::test]
async fn l6_01_pending_termination_refuses_store_purchase() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await else {
        return;
    };
    let account = uuid(ACCOUNT).unwrap();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,'pending@example.invalid','test','active',now(),'en')").bind(account).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO account_terminations(account_id,scheduled_for) VALUES($1,now()+interval '14 days')").bind(account).execute(&db.pool).await.unwrap();
    db.fund(ACCOUNT, 1000).await;
    let before = db.count("wallet_entries").await;
    let service = super::accounts::database(db.pool.clone(), settings(), false);
    let response = service.purchase(&request(&db.revision)).await.unwrap();
    assert_eq!(string(&value(&response), "result"), "ACCOUNT_RESTRICTED");
    assert_eq!(before, db.count("wallet_entries").await);
    assert_eq!(db.count("store_orders").await, 0);
    db.finish().await;
    eprintln!(
        "PG l6_01_pending_termination_refuses_store_purchase {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn l6_05_minigame_wallet_bridges_have_readable_store_history() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    use oteryn_minigames::{collection_pvp::SetPayment, pass::Payment};
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await else {
        return;
    };
    let account = uuid(ACCOUNT).unwrap();
    db.fund(ACCOUNT, 1000).await;
    let pass = oteryn_minigames::pass::Wallet::new(db.wallet());
    let cards = oteryn_minigames::collection_pvp::WalletPayment::new(db.wallet());
    let mut tx = db.pool.begin().await.unwrap();
    pass.debit(&mut tx, account, Uuid::now_v7(), 100)
        .await
        .unwrap();
    cards
        .debit(&mut tx, account, 150, Uuid::now_v7())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let response = db
        .service(settings())
        .read(
            &read_request(true, ACCOUNT, "18446744073709551615", 32),
            true,
        )
        .await
        .unwrap();
    let v = value(&response);
    let entries = array(&v, "entries");
    let others: Vec<_> = entries
        .iter()
        .filter(|e| string(e, "kind") == "OTHER")
        .collect();
    assert_eq!(others.len(), 2);
    assert!(
        others
            .iter()
            .all(|e| matches!(e.get("order_id"), Some(Value::Null)))
    );
    assert_eq!(db.count("store_orders").await, 0);
    db.finish().await;
    eprintln!(
        "PG l6_05_minigame_wallet_bridges_have_readable_store_history {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn purchase_observes_review_committed_while_waiting_for_delivery_lock() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::new().await.expect("PostgreSQL required");
    db.fund(ACCOUNT, 1000).await;
    let service = db.service(settings());
    let raw = request(&db.revision);
    service.purchase(&raw).await.unwrap();
    let entries = db.count("wallet_entries").await;
    let mut receipt = db.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(29,1)")
        .execute(&mut *receipt)
        .await
        .unwrap();
    sqlx::query("UPDATE store_fulfilment_units SET state='MANUAL_REVIEW'")
        .execute(&mut *receipt)
        .await
        .unwrap();
    let task = tokio::spawn(async move { service.purchase(&unique(&raw)).await.unwrap() });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND classid=29 AND objid=1 AND pg_backend_pid()=ANY(pg_blocking_pids(pid)) AND NOT granted)")
                .fetch_one(&mut *receipt).await.unwrap();
            if waiting { break; }
            tokio::task::yield_now().await;
        }
    }).await.expect("purchase waiting on receipt");
    receipt.commit().await.unwrap();
    assert_eq!(
        string(&value(&task.await.unwrap()), "result"),
        "ACCOUNT_RESTRICTED"
    );
    assert_eq!(db.count("wallet_entries").await, entries);
    db.finish().await;
}

#[tokio::test]
async fn r9_purchase_respects_reserved_intent_id() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await else {
        return;
    };
    db.fund(ACCOUNT, 1250).await;
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES($1,$2,'test','checkout',100,'PLN','pending')")
        .bind(id).bind(uuid(ACCOUNT).unwrap()).execute(&db.pool).await.unwrap();
    let raw = change(&request(&db.revision), "purchase_request_id", text(id));
    let result = db.service(settings()).purchase(&raw).await;
    assert!(matches!(result, Err(Error::Conflict)));
    assert!(db.wallet().operation(id).await.unwrap().is_none());
    db.finish().await;
}

#[tokio::test]
async fn store_wire_history_distinguishes_bazaar_coin_operations() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::new().await.expect("real PostgreSQL required");
    let account = uuid(ACCOUNT).unwrap();
    db.fund(ACCOUNT, 100).await;
    let mut tx = db.pool.begin().await.unwrap();
    for (kind, reason, available, reserved) in [
        ("reserve", "Bazaar authority v1", -50, 50),
        ("release", "Bazaar authority v1", 10, -10),
        ("capture", "Bazaar authority v1", 0, -40),
        ("reserve", "Bazaar authority v1", -20, 20),
        ("release", "bazaar-funding-reversal", 20, -20),
        ("reserve", "gold-price:5", -5, 5),
        ("release", "gold-price:5", 5, -5),
    ] {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason) VALUES($1,$2,$3,$4,$5,$6)")
            .bind(id).bind(kind).bind(account).bind(i64::abs(reserved)).bind(Uuid::now_v7()).bind(reason).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta) VALUES($1,$2,$3,$4,$5)")
            .bind(Uuid::now_v7()).bind(id).bind(account).bind(available).bind(reserved).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    let service = db.service(settings());
    let response = value(
        &service
            .read(&read_request(true, ACCOUNT, "0", 32), true)
            .await
            .unwrap(),
    );
    let kinds: Vec<_> = array(&response, "entries")
        .iter()
        .map(|entry| string(entry, "kind"))
        .collect();
    assert_eq!(
        kinds,
        [
            "OTHER",
            "OTHER",
            "AUCTION_RELEASE",
            "AUCTION_RESERVE",
            "AUCTION_SETTLE",
            "AUCTION_RELEASE",
            "AUCTION_RESERVE",
            "OPERATOR_ADJUSTMENT"
        ]
    );
    db.finish().await;
}

#[tokio::test]
async fn package_credit_and_provider_reversal_history() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::new().await.expect("real PostgreSQL required");
    let account = uuid(ACCOUNT).unwrap();
    let credit = Uuid::now_v7();
    let reversal = Uuid::now_v7();
    let browser_reversal = Uuid::now_v7();
    let browser_credit = Uuid::now_v7();
    let browser_invoice = Uuid::now_v7();
    let partial = Uuid::now_v7();
    let later_refund = Uuid::now_v7();
    db.fund(ACCOUNT, 2).await;
    let mut tx = db.pool.begin().await.unwrap();
    db.wallet()
        .with_adjustment_kind(oteryn_wallet::AdjustmentKind::TopUp)
        .adjust_in(
            &mut tx,
            credit,
            account,
            100,
            account,
            &format!("wallet-top-up:{credit}"),
        )
        .await
        .unwrap();
    db.wallet()
        .adjust_in(
            &mut tx,
            reversal,
            account,
            -100,
            account,
            &format!("coin-purchase-reversal:{reversal}"),
        )
        .await
        .unwrap();
    let quote = Uuid::now_v7();
    let order = Uuid::now_v7();
    let package = Uuid::now_v7();
    sqlx::query("INSERT INTO coin_purchase_quotes (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at,consumed_at) VALUES ($1,$2,$3,100,100,'EUR',2,'testing',now(),now())")
        .bind(quote).bind(account).bind(package).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO coin_purchase_orders (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,environment,payment_intent_id,state,code,review_required) VALUES ($1,$2,$3,$4,$5,100,100,'EUR',2,'testing',$6,'processing','processing',false)")
        .bind(order).bind(account).bind(Uuid::now_v7()).bind(quote).bind(package).bind(Uuid::now_v7()).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO coin_purchase_reversals (id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome) VALUES ($1,$2,$3,'refund','test',$4,100,100,'debited')")
        .bind(reversal).bind(order).bind(account).bind(reversal.to_string()).execute(&mut *tx).await.unwrap();
    db.wallet()
        .with_adjustment_kind(oteryn_wallet::AdjustmentKind::TopUp)
        .adjust_in(
            &mut tx,
            browser_credit,
            account,
            30,
            account,
            &format!("wallet-top-up:{browser_credit}"),
        )
        .await
        .unwrap();
    for (operation, debit) in [(partial, -10), (browser_reversal, -15), (later_refund, -5)] {
        db.wallet()
            .adjust_in(
                &mut tx,
                operation,
                account,
                debit,
                account,
                "provider reversal",
            )
            .await
            .unwrap();
    }
    let partial_quote = Uuid::now_v7();
    let partial_order = Uuid::now_v7();
    sqlx::query("INSERT INTO coin_purchase_quotes (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at,consumed_at) VALUES ($1,$2,$3,20,20,'EUR',2,'testing',now(),now())")
        .bind(partial_quote).bind(account).bind(package).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO coin_purchase_orders (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,environment,payment_intent_id,state,code,review_required) VALUES ($1,$2,$3,$4,$5,20,20,'EUR',2,'testing',$6,'processing','processing',false)")
        .bind(partial_order).bind(account).bind(Uuid::now_v7()).bind(partial_quote).bind(package).bind(Uuid::now_v7()).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO coin_purchase_reversals (id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome,partial) VALUES ($1,$2,$3,'refund','stripe',$4,12,10,'held',true)")
        .bind(partial).bind(partial_order).bind(account).bind(partial.to_string()).execute(&mut *tx).await.unwrap();
    // The capture journal records both increments. Only the first has an order-level row.
    for (operation, coins, allocated, debited) in
        [(partial, 12_i64, 0_i64, 10_i64), (later_refund, 8, 3, 5)]
    {
        sqlx::query("INSERT INTO stripe_events(event_id,body_sha256,outcome) VALUES($1,decode(repeat('00',32),'hex'),'applied')")
            .bind(operation.to_string()).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO coin_capture_reversals(id,order_id,event_id,payer,phase,minor_units,coins,allocated,debited,dispute_debit_proven)
                     VALUES($1,$2,$1::uuid::text,$3,'refund',$4,$4,$5,$6,false)")
            .bind(operation).bind(partial_order).bind(account).bind(coins).bind(allocated)
            .bind(debited).execute(&mut *tx).await.unwrap();
    }
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES($1,$2,'test',$1::uuid::text,30,'EUR','refunded')")
        .bind(browser_credit).bind(account).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state) VALUES($1,'test',$1::uuid::text,$2,'refunded')")
        .bind(browser_reversal).bind(browser_credit).execute(&mut *tx).await.unwrap();
    sqlx::query(
        "INSERT INTO invoices(id,intent_id,account_id,amount,currency) VALUES($1,$2,$3,30,'EUR')",
    )
    .bind(browser_invoice)
    .bind(browser_credit)
    .bind(account)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO browser_topup_reversals(id,intent_id,receipt_id,payer,coins,debited) VALUES($1,$2,$3,$4,30,15)")
        .bind(browser_reversal).bind(browser_credit).bind(browser_invoice).bind(account).execute(&mut *tx).await.unwrap();
    let capture = Uuid::now_v7();
    let legacy_seller_debit = Uuid::now_v7();
    let capture_seller_debit = Uuid::now_v7();
    let refund = Uuid::now_v7();
    let refused_refund = Uuid::now_v7();
    let unrelated_debit = Uuid::now_v7();
    let seller = Uuid::now_v7();
    db.account(&seller.to_string(), "active").await;
    for (operation, owner, delta) in [
        (Uuid::now_v7(), seller, 20),
        (capture, account, -2),
        (legacy_seller_debit, seller, -2),
        (capture_seller_debit, seller, -3),
        (unrelated_debit, seller, -1),
    ] {
        db.wallet()
            .adjust_in(&mut tx, operation, owner, delta, owner, "fixture")
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO stripe_events(event_id,body_sha256,outcome)
                 VALUES($1,decode(repeat('00',32),'hex'),'applied')",
    )
    .bind(capture.to_string())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO coin_capture_reversals(id,order_id,event_id,payer,phase,minor_units,coins,allocated,debited,dispute_debit_proven)
                 VALUES($1,$2,$3,$4,'refund',5,5,3,2,false)")
        .bind(capture).bind(partial_order).bind(capture.to_string()).bind(account)
        .execute(&mut *tx).await.unwrap();

    let listing = Uuid::now_v7();
    let sale = Uuid::now_v7();
    let allocation = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,ends_at)
                 VALUES($1,$2,'character','auction','coins',10,false,now())",
    )
    .bind(listing)
    .bind(seller)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO bazaar_settlements(id,listing_id,buyer,seller,currency,amount,commission,seller_net,reservation,idempotency_key,completed_at)
                 VALUES($1,$2,$3,$4,'coins',10,1,9,$1,'test',now())")
        .bind(sale).bind(listing).bind(account).bind(seller).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO wallet_lot_allocations(operation_id,position,coins,was_pending) VALUES($1,1,10,false)")
        .bind(credit).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO wallet_bazaar_sale_allocations(id,sale_id,capture_operation_id,position,gross_before,gross,net)
                 VALUES($1,$2,$3,1,0,10,9)")
        .bind(allocation).bind(sale).bind(credit).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO bazaar_chargeback_allocations(id,reversal_id,sale_allocation_id,seller,gross,net,commission,debited,debit_operation_id)
                 VALUES(uuidv7(),$1,$2,$3,2,2,0,2,$4)")
        .bind(reversal).bind(allocation).bind(seller).bind(legacy_seller_debit)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO bazaar_capture_reversal_allocations(id,reversal_id,sale_allocation_id,seller,gross,net,debited,debit_operation_id)
                 VALUES(uuidv7(),$1,$2,$3,3,3,3,$4)")
        .bind(capture).bind(allocation).bind(seller).bind(capture_seller_debit)
        .execute(&mut *tx).await.unwrap();

    sqlx::query("INSERT INTO wallet_purchase_lots(purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
                 VALUES($1,$2,$3,'stripe','capture','card',true,now(),now(),0,'test',30,13)")
        .bind(partial_order).bind(account).bind(browser_credit).execute(&mut *tx).await.unwrap();
    for (operation, action) in [
        (refund, "coin_purchase.refund_dispatched"),
        (refused_refund, "coin_purchase.refund_refused"),
    ] {
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
                     VALUES($1,'adjustment',$2,-1,$3,'coin-purchase-refund')",
        )
        .bind(operation)
        .bind(account)
        .bind(partial_order)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
                     VALUES(uuidv7(),$1,$2,-1,0)",
        )
        .bind(operation)
        .bind(account)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("INSERT INTO wallet_lot_allocations(operation_id,position,purchase_id,coins,was_pending)
                     VALUES($1,1,$2,1,false)")
            .bind(operation).bind(partial_order).execute(&mut *tx).await.unwrap();
        sqlx::query(
            "INSERT INTO audit_log(action,target,before,after,request_id)
                     VALUES($1,$2,'null','{\"coins\":1}',$3)",
        )
        .bind(action)
        .bind(partial_order.to_string())
        .bind(operation)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    // Refund evidence bound to a different purchase cannot classify an operator debit.
    sqlx::query(
        "INSERT INTO audit_log(action,target,before,after,request_id)
                 VALUES('coin_purchase.refund_dispatched',$1,'null','{\"coins\":1}',$2)",
    )
    .bind(partial_order.to_string())
    .bind(unrelated_debit)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let response = db
        .service(settings())
        .read(&read_request(true, ACCOUNT, "0", 32), true)
        .await
        .unwrap();
    let response = value(&response);
    let kinds: Vec<_> = array(&response, "entries")
        .iter()
        .map(|entry| string(entry, "kind"))
        .collect();
    assert_eq!(
        kinds,
        [
            "OPERATOR_ADJUSTMENT",
            "COIN_PACKAGE_REVERSAL",
            "COIN_PACKAGE_REVERSAL", // The separate `capture` reversal's 2-coin payer debit.
            "COIN_PACKAGE_REVERSAL",
            "COIN_PACKAGE_REVERSAL",
            "COIN_PACKAGE_REVERSAL",
            "COIN_PACKAGE_CREDIT",
            "COIN_PACKAGE_REVERSAL",
            "COIN_PACKAGE_CREDIT",
            "OPERATOR_ADJUSTMENT"
        ]
    );
    let seller_response = db
        .service(settings())
        .read(&read_request(true, &seller.to_string(), "0", 32), true)
        .await
        .unwrap();
    let seller_response = value(&seller_response);
    let seller_kinds: Vec<_> = array(&seller_response, "entries")
        .iter()
        .map(|entry| string(entry, "kind"))
        .collect();
    assert_eq!(
        seller_kinds,
        [
            "OPERATOR_ADJUSTMENT",
            "COIN_PACKAGE_REVERSAL",
            "COIN_PACKAGE_REVERSAL",
            "OPERATOR_ADJUSTMENT",
        ]
    );

    // A paid Bazaar featuring debit is the player's own spend, not a staff one.
    let promotion = Uuid::now_v7();
    sqlx::query(
        "WITH listing AS (
             INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
             VALUES(uuidv7(),$2,'character','auction','coins',10,false,'active',now()+interval '1 day')
             RETURNING id,owner
         ), fee AS (
             INSERT INTO bazaar_fee_revisions(id,actor,coin_bps,gold_bps,listing_fee,promotion_price,reason)
             VALUES(uuidv7(),$3,1000,250,0,1,'Featuring price for history') RETURNING id,promotion_price
         )
         INSERT INTO bazaar_promotions(id,listing_id,owner,fee_revision,amount)
         SELECT $1,listing.id,listing.owner,fee.id,fee.promotion_price FROM listing CROSS JOIN fee",
    )
    .bind(promotion)
    .bind(seller)
    .bind(account)
    .execute(&db.pool)
    .await
    .unwrap();
    let debit = "WITH operation AS (
             INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
             VALUES($1,'adjustment',$2,-1,$1,'bazaar-promotion') RETURNING id
         )
         INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
         SELECT uuidv7(),id,$2,-1,0 FROM operation";
    sqlx::query(debit)
        .bind(promotion)
        .bind(seller)
        .execute(&db.pool)
        .await
        .unwrap();
    let after = db
        .service(settings())
        .read(&read_request(true, &seller.to_string(), "0", 32), true)
        .await
        .unwrap();
    let after = value(&after);
    let after_kinds: Vec<_> = array(&after, "entries")
        .iter()
        .map(|entry| string(entry, "kind"))
        .collect();
    assert_eq!(
        after_kinds.iter().filter(|kind| **kind == "OTHER").count(),
        1
    );
    assert_eq!(
        after_kinds
            .iter()
            .filter(|kind| **kind == "OPERATOR_ADJUSTMENT")
            .count(),
        seller_kinds
            .iter()
            .filter(|kind| **kind == "OPERATOR_ADJUSTMENT")
            .count()
    );

    // The same debit without a corresponding purchase is an operator adjustment.
    sqlx::query(debit)
        .bind(Uuid::now_v7())
        .bind(seller)
        .execute(&db.pool)
        .await
        .unwrap();
    let history = db
        .service(settings())
        .read(&read_request(true, &seller.to_string(), "0", 32), true)
        .await
        .unwrap();
    let history = value(&history);
    let entries = array(&history, "entries");
    assert_eq!(string(&entries[0], "kind"), "OPERATOR_ADJUSTMENT");
    assert_eq!(string(&entries[1], "kind"), "OTHER");

    let seller = Uuid::now_v7();
    db.account(&seller.to_string(), "active").await;
    db.fund(&seller.to_string(), 10).await;
    let listing = Uuid::now_v7();
    let capture = Uuid::now_v7();
    let sale = Uuid::now_v7();
    let seller_debit = Uuid::now_v7();
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
                 VALUES($1,$2,'character','auction','coins',10,false,'completed',now())",
    )
    .bind(listing)
    .bind(seller)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO bazaar_settlements(id,listing_id,buyer,seller,currency,amount,commission,seller_net,reservation,idempotency_key,completed_at)
                 VALUES($1,$2,$3,$4,'coins',10,1,9,$2,'fixture',now())")
        .bind(sale).bind(listing).bind(account).bind(seller).execute(&mut *tx).await.unwrap();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,counterparty_id,amount,reference_id)
                 VALUES($1,'capture',$2,$3,10,$4)",
    )
    .bind(capture)
    .bind(account)
    .bind(seller)
    .bind(sale)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO wallet_lot_allocations(operation_id,position,coins,was_pending) VALUES($1,1,10,false)")
        .bind(capture).execute(&mut *tx).await.unwrap();
    let allocation: Uuid = sqlx::query_scalar(
        "INSERT INTO wallet_bazaar_sale_allocations(id,sale_id,capture_operation_id,position,gross_before,gross,net)
         VALUES(uuidv7(),$1,$2,1,0,10,9) RETURNING id",
    )
    .bind(sale)
    .bind(capture)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    // Both debits use the same reason. Only one has corresponding provider evidence.
    for operation in [seller_debit, Uuid::now_v7()] {
        db.wallet()
            .adjust_in(
                &mut tx,
                operation,
                seller,
                -2,
                seller,
                "bazaar-seller-chargeback",
            )
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO bazaar_capture_reversal_allocations
                     (id,reversal_id,sale_allocation_id,seller,gross,net,debited,debit_operation_id)
                 VALUES(uuidv7(),$1,$2,$3,3,2,2,$4)",
    )
    .bind(later_refund)
    .bind(allocation)
    .bind(seller)
    .bind(seller_debit)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let response = db
        .service(settings())
        .read(&read_request(true, &seller.to_string(), "0", 32), true)
        .await
        .unwrap();
    let response = value(&response);
    let kinds: Vec<_> = array(&response, "entries")
        .iter()
        .map(|entry| string(entry, "kind"))
        .collect();
    assert_eq!(
        kinds,
        [
            "OPERATOR_ADJUSTMENT",
            "COIN_PACKAGE_REVERSAL",
            "OPERATOR_ADJUSTMENT"
        ]
    );
    db.finish().await;
}

#[tokio::test]
async fn r3_store_refuses_invalid_premium_tuples_at_import_and_checkout() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::new().await.expect("PostgreSQL required");
    let account = uuid(ACCOUNT).unwrap();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,'premium@example.invalid','test','active','en')")
        .bind(account).execute(&db.pool).await.unwrap();
    db.fund(ACCOUNT, 1000).await;
    let catalog = CatalogStore::new(db.pool.clone(), CatalogFlags { enabled: true });
    let valid = catalog
        .import(PREMIUM_CATALOG, account, &TestAccounts)
        .await
        .unwrap();
    let mut settings = settings();
    settings.enabled_unit_kinds = vec!["PREMIUM_TIME".into()];
    // Premium checkout also requires the snapshot source (purchase_repository.rs).
    settings.premium_snapshot_available = true;
    let service = db.service(settings);
    let mut bad_offer = Catalog::parse(PREMIUM_CATALOG).unwrap().offers()[0].clone();
    bad_offer.units[0].product_version = "2".into();
    let bad_bytes = format!(
        r#"{{"contract_version":1,"offers":[{}]}}"#,
        serde_json::to_string(&bad_offer).unwrap()
    );
    let bad_revision = hex::encode(Sha256::digest(bad_bytes.as_bytes()));
    let good_bytes = std::str::from_utf8(PREMIUM_CATALOG).unwrap();
    for (from, to) in [
        (
            r#""product_id":"oteryn.premium_time""#,
            r#""product_id":"oteryn.premium_other""#,
        ),
        (r#""product_version":"1""#, r#""product_version":"2""#),
        (
            r#""grant_key":"premium_time""#,
            r#""grant_key":"premium_other""#,
        ),
        (r#""grant_revision":"1""#, r#""grant_revision":"2""#),
    ] {
        let bytes = good_bytes.replace(from, to);
        assert!(
            matches!(
                catalog
                    .import(bytes.as_bytes(), account, &TestAccounts)
                    .await,
                Err(CatalogError::InvalidDocument)
            ),
            "{to}"
        );
    }

    // Simulate an immutable revision imported before tuple validation existed.
    sqlx::query("INSERT INTO store_price_list_imports (catalog_revision,canonical_bytes,imported_by) VALUES ($1,$2,$3)")
        .bind(&bad_revision).bind(bad_bytes.as_bytes()).bind(account).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO store_offers (catalog_revision,offer_key,currency,unit_price,max_quantity,purchasable,canonical_bytes)
        VALUES ($1,'premium-30d','COINS',250,13,true,$2)")
        .bind(&bad_revision).bind(serde_json::to_vec(&bad_offer).unwrap()).execute(&db.pool).await.unwrap();
    catalog
        .activate(&bad_revision, account, &TestAccounts)
        .await
        .unwrap();
    // An authorized, byte-identical retry of the historical revision writes nothing.
    let before = (
        db.count("store_price_list_imports").await,
        db.count("store_offers").await,
        db.count("store_catalog_activations").await,
    );
    let disabled = CatalogStore::new(db.pool.clone(), CatalogFlags::default());
    assert!(matches!(
        disabled
            .import(bad_bytes.as_bytes(), account, &TestAccounts)
            .await,
        Err(CatalogError::Disabled)
    ));
    assert_eq!(
        catalog
            .import(bad_bytes.as_bytes(), account, &TestAccounts)
            .await
            .unwrap(),
        bad_revision
    );
    assert_eq!(
        (
            db.count("store_price_list_imports").await,
            db.count("store_offers").await,
            db.count("store_catalog_activations").await,
        ),
        before
    );

    let raw = unique(&change(
        &request(&bad_revision),
        "offer_key",
        text("premium-30d"),
    ));
    let answer = service.purchase(&raw).await.unwrap();
    assert_eq!(string(&value(&answer), "result"), "OFFER_UNAVAILABLE");
    assert_eq!(service.purchase(&raw).await.unwrap(), answer);
    assert_eq!(db.wallet().balance(account).await.unwrap().available, 1000);
    assert_eq!(db.count("store_orders").await, 0);
    assert_eq!(db.count("store_operations").await, 0);
    assert_eq!(db.count("premium_ledger").await, 0);
    let active = catalog.active().await.unwrap().unwrap();
    assert_eq!(active.revision(), bad_revision);
    assert!(!active.offers()[0].available());

    catalog
        .activate(&valid, account, &TestAccounts)
        .await
        .unwrap();
    let raw = unique(&change(&request(&valid), "offer_key", text("premium-30d")));
    let answer = service.purchase(&raw).await.unwrap();
    assert_eq!(string(&value(&answer), "result"), "ACCEPTED");
    assert_eq!(service.purchase(&raw).await.unwrap(), answer);
    assert_eq!(db.wallet().balance(account).await.unwrap().available, 750);
    assert_eq!(db.count("store_orders").await, 1);
    assert_eq!(db.count("premium_ledger").await, 1);
    db.finish().await;
}

#[tokio::test]
async fn premium_time_checkout_grants_extends_replays_and_enforces_limits() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::new().await.expect("test database required");
    db.fund(ACCOUNT, 50000).await;
    let catalog = CatalogStore::new(db.pool.clone(), CatalogFlags { enabled: true });
    let actor = uuid(ACCOUNT).unwrap();
    let revision = catalog
        .import(PREMIUM_CATALOG, actor, &TestAccounts)
        .await
        .unwrap();
    catalog
        .activate(&revision, actor, &TestAccounts)
        .await
        .unwrap();
    let mut enabled = settings();
    enabled.enabled_unit_kinds = vec!["PREMIUM_TIME".into()];
    let raw = change(&request(&revision), "offer_key", text("premium-30d"));
    let mut off = enabled.clone();
    off.enabled_unit_kinds.clear();
    assert_eq!(
        string(
            &value(&db.service(off).purchase(&unique(&raw)).await.unwrap()),
            "result"
        ),
        "PURCHASE_DISABLED"
    );
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,'premium@example.invalid','test','active','en')").bind(actor).execute(&db.pool).await.unwrap();
    let paused = db.service(enabled.clone());
    enabled.premium_snapshot_available = true;
    let disabled = Purchases::new(
        db.pool.clone(),
        enabled.clone(),
        db.wallet(),
        TestAccounts,
        db.premium(false),
    );
    assert_eq!(
        string(
            &value(&disabled.purchase(&unique(&raw)).await.unwrap()),
            "result"
        ),
        "PURCHASE_DISABLED"
    );
    assert_eq!(db.wallet().balance(actor).await.unwrap().available, 50000);
    let service = db.service(enabled);
    sqlx::query("INSERT INTO premium_authority(account_id,last_issued_at) VALUES($1,clock_timestamp()+interval '1 hour')")
        .bind(actor).execute(&db.pool).await.unwrap();
    assert!(matches!(
        service.purchase(&raw).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(db.wallet().balance(actor).await.unwrap().available, 50000);
    assert_eq!(db.count("premium_ledger").await, 0);
    assert_eq!(db.count("store_orders").await, 0);
    let recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM store_purchase_requests WHERE purchase_request_id=$1)",
    )
    .bind(uuid(string(&value(&raw), "purchase_request_id")).unwrap())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(!recorded);

    sqlx::query("UPDATE premium_authority SET last_issued_at=NULL WHERE account_id=$1")
        .bind(actor)
        .execute(&db.pool)
        .await
        .unwrap();
    let first = service.purchase(&raw).await.unwrap();
    assert_eq!(string(&value(&first), "result"), "ACCEPTED");
    assert_eq!(service.purchase(&raw).await.unwrap(), first);
    assert_eq!(paused.purchase(&raw).await.unwrap(), first);
    let refused = paused.purchase(&unique(&raw)).await.unwrap();
    assert_eq!(string(&value(&refused), "result"), "PURCHASE_DISABLED");
    assert_eq!(db.wallet().balance(actor).await.unwrap().available, 49750);
    assert_eq!(db.count("store_operations").await, 1);
    assert_eq!(db.count("premium_ledger").await, 1);
    let reason = format!(
        "store-purchase:{}",
        string(&value(&raw), "purchase_request_id")
    );
    let recorded: bool = sqlx::query_scalar(
        "SELECT p.duration_days=30 AND p.lifecycle_revision=1 AND p.actor_id=$1
                AND p.account_id=$1 AND p.reason_sha256=$2 AND op.operation_kind='DELIVER'
           FROM premium_ledger p
           JOIN store_fulfilment_units u ON u.entitlement_id=p.request_id
           JOIN store_operations op ON op.entitlement_id=u.entitlement_id",
    )
    .bind(actor)
    .bind(Sha256::digest(reason.as_bytes()).to_vec())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(recorded);
    let second = service.purchase(&unique(&raw)).await.unwrap();
    assert_eq!(string(&value(&second), "result"), "ACCEPTED");
    let extended: bool = sqlx::query_scalar(
        "SELECT a.effective_from=b.effective_from
                AND b.effective_until=a.effective_until+interval '30 days'
           FROM premium_ledger a JOIN premium_ledger b USING(account_id)
          WHERE a.lifecycle_revision=1 AND b.lifecycle_revision=2",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(extended);
    let refused = change(&unique(&raw), "quantity", number(13));
    assert_eq!(
        string(&value(&service.purchase(&refused).await.unwrap()), "result"),
        "OFFER_UNAVAILABLE"
    );
    assert_eq!(db.wallet().balance(actor).await.unwrap().available, 49500);
    assert_eq!(db.count("store_operations").await, 2);
    assert_eq!(db.count("premium_ledger").await, 2);
    for _ in 0..10 {
        let bulk = change(&unique(&raw), "quantity", number(12));
        assert_eq!(
            string(&value(&service.purchase(&bulk).await.unwrap()), "result"),
            "ACCEPTED"
        );
    }
    let refused = change(&unique(&raw), "quantity", number(1));
    assert_eq!(
        string(&value(&service.purchase(&refused).await.unwrap()), "result"),
        "OFFER_UNAVAILABLE"
    );
    assert_eq!(db.wallet().balance(actor).await.unwrap().available, 19500);
    assert_eq!(db.count("store_operations").await, 12);
    assert_eq!(db.count("premium_ledger").await, 12);
    db.finish().await;
}

#[tokio::test]
async fn held_or_indebted_payer_cannot_purchase() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::new().await.unwrap();
    let account = uuid(ACCOUNT).unwrap();
    db.fund(ACCOUNT, 1000).await;
    let mut tx = db.pool.begin().await.unwrap();
    let quote = Uuid::now_v7();
    let order = Uuid::now_v7();
    let package = Uuid::now_v7();
    sqlx::query("INSERT INTO coin_purchase_quotes (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at,consumed_at) VALUES ($1,$2,$3,100,100,'EUR',2,'testing',now(),now())")
        .bind(quote).bind(account).bind(package).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO coin_purchase_orders (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,environment,payment_intent_id,state,code,review_required) VALUES ($1,$2,$3,$4,$5,100,100,'EUR',2,'testing',$6,'processing','processing',false)")
        .bind(order).bind(account).bind(Uuid::now_v7()).bind(quote).bind(package).bind(Uuid::now_v7()).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO coin_purchase_holds(account_id,order_id,reason) VALUES($1,$2,'reversal_insufficient_balance')").bind(account).bind(order).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let service = db.service(settings());
    let raw = request(&db.revision);
    let answer = service.purchase(&raw).await.unwrap();
    assert_eq!(string(&value(&answer), "result"), "ACCOUNT_RESTRICTED");
    sqlx::query("DELETE FROM coin_purchase_holds WHERE account_id=$1")
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO coin_purchase_reversals(id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome) VALUES($1,$2,$3,'chargeback','test','held',100,0,'held')").bind(Uuid::now_v7()).bind(order).bind(account).execute(&db.pool).await.unwrap();
    let answer = service.purchase(&unique(&raw)).await.unwrap();
    assert_eq!(string(&value(&answer), "result"), "ACCOUNT_RESTRICTED");
    assert_eq!(db.count("store_orders").await, 0);
    db.finish().await;
}

#[tokio::test]
async fn r3_store_rejected_claim_allows_next_purchase_but_partial_reversal_blocks() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::new().await.expect("PostgreSQL required");
    db.fund(ACCOUNT, 1000).await;
    let service = db.service(settings());
    let raw = request(&db.revision);
    let answer = service.purchase(&raw).await.unwrap();
    assert_eq!(string(&value(&answer), "result"), "ACCEPTED");
    let delivery = crate::delivery::Delivery::new(db.pool.clone(), settings());
    for (kind, fixture_name) in [
        ("DELIVER", "receipt.deliver-item.committed.json"),
        ("CLAIM", "receipt.claim.committed.json"),
    ] {
        let row = sqlx::query(
            "SELECT intent_bytes,binding_digest FROM store_operations WHERE operation_kind=$1",
        )
        .bind(kind)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        let intent = value(&row.get::<Vec<u8>, _>("intent_bytes"));
        let mut receipt = value(&fixture(fixture_name));
        for field in ["operation_id", "account_id", "entitlement_id"] {
            set(&mut receipt, field, intent.get(field).unwrap().clone());
        }
        set(
            &mut receipt,
            "binding_digest",
            text(row.get::<String, _>("binding_digest")),
        );
        if kind == "CLAIM" {
            set(&mut receipt, "outcome", text("REJECTED"));
            set(&mut receipt, "result_code", text("STORE_GRANT_UNKNOWN"));
            if let Value::Object(fields) = &mut receipt {
                fields.retain(|(key, _)| {
                    !matches!(
                        key.as_str(),
                        "character_id" | "world_id" | "minted_quantity" | "minted_units_digest"
                    )
                });
            }
        }
        delivery
            .receipt(&canonical::encode(&receipt).unwrap())
            .await
            .unwrap();
    }
    let state: String = sqlx::query_scalar("SELECT state FROM store_fulfilment_units")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(state, "MANUAL_REVIEW");
    let answer = service.purchase(&unique(&raw)).await.unwrap();
    assert_eq!(string(&value(&answer), "result"), "ACCEPTED");
    assert_eq!(db.count("store_orders").await, 2);
    let still_under_review: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM store_fulfilment_units WHERE state='MANUAL_REVIEW'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(still_under_review, 1);

    // A persisted reversal shortfall still fences the account, even with the
    // otherwise non-blocking claim receipt on the same unit.
    sqlx::query(
        "UPDATE store_fulfilment_units SET state='REVERSAL_PARTIAL' WHERE state='MANUAL_REVIEW'",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let answer = service.purchase(&unique(&raw)).await.unwrap();
    assert_eq!(string(&value(&answer), "result"), "ACCOUNT_RESTRICTED");
    assert_eq!(
        db.wallet()
            .balance(uuid(ACCOUNT).unwrap())
            .await
            .unwrap()
            .available,
        500
    );
    assert_eq!(db.count("store_orders").await, 2);
    db.finish().await;
}

#[tokio::test]
async fn rejected_delivery_allows_next_purchase() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::new().await.unwrap();
    db.fund(ACCOUNT, 1000).await;
    let service = db.service(settings());
    let raw = request(&db.revision);
    service.purchase(&raw).await.unwrap();
    let row=sqlx::query("SELECT intent_bytes,binding_digest FROM store_operations WHERE operation_kind='DELIVER' LIMIT 1").fetch_one(&db.pool).await.unwrap();
    let intent = value(&row.get::<Vec<u8>, _>("intent_bytes"));
    let mut receipt = value(&fixture("receipt.deliver-item.committed.json"));
    for field in ["operation_id", "account_id", "entitlement_id"] {
        set(&mut receipt, field, intent.get(field).unwrap().clone());
    }
    set(
        &mut receipt,
        "binding_digest",
        text(row.get::<String, _>("binding_digest")),
    );
    set(&mut receipt, "outcome", text("REJECTED"));
    set(&mut receipt, "result_code", text("STORE_GRANT_UNKNOWN"));
    if let Value::Object(fields) = &mut receipt {
        fields.retain(|(key, _)| key != "delivered_quantity");
    }
    crate::delivery::Delivery::new(db.pool.clone(), settings())
        .receipt(&canonical::encode(&receipt).unwrap())
        .await
        .unwrap();
    let answer = service.purchase(&unique(&raw)).await.unwrap();
    assert_eq!(string(&value(&answer), "result"), "ACCEPTED");
    db.finish().await;
}

#[tokio::test]
async fn outgoing_guard_allows_store_self_purchases() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await.ok_or("PostgreSQL required")?;
    let account = uuid(ACCOUNT)?;
    let staff = Uuid::now_v7();
    for id in [account, staff] {
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,locale,status,email_verified_at) VALUES ($1,$2,'fixture','en','active',now())",
        )
        .bind(id)
        .bind(format!("{id}@example.test"))
        .execute(&db.pool)
        .await?;
    }
    db.fund(ACCOUNT, 1000).await;
    let service = super::accounts::database(db.pool.clone(), settings(), false);
    let raw = request(&db.revision);

    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
        VALUES ($1,'identity.password_reset_completed','password-reset','{}','{}',uuidv7())",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    let mut tx = db.pool.begin().await?;
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(account)
        .fetch_one(&mut *tx)
        .await?;
    assert!(matches!(
        oteryn_wallet::check_payer_in(&mut tx, account).await,
        Err(oteryn_wallet::Error::Refused(
            oteryn_wallet::Refusal::SensitiveHold { .. }
        ))
    ));
    tx.rollback().await?;
    let answer = service.purchase(&raw).await?;
    assert_eq!(string(&value(&answer), "result"), "ACCEPTED");

    let mut tx = db.pool.begin().await?;
    oteryn_wallet::freeze_outgoing_in(
        &mut tx,
        Uuid::now_v7(),
        account,
        staff,
        "review",
        "Account review requested",
    )
    .await?;
    tx.commit().await?;
    let answer = service.purchase(&unique(&raw)).await?;
    assert_eq!(string(&value(&answer), "result"), "ACCEPTED");
    assert_eq!(db.count("store_orders").await, 2);
    db.finish().await;
    Ok(())
}

#[tokio::test]
async fn r3_store_legacy_checkout_with_maturity_preserves_replay_but_refuses_new_item_debits() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::new().await.expect("PostgreSQL required");
    db.fund(ACCOUNT, 1000).await;
    let make_router = |maturity| {
        http::router(
            Purchases::new_with_maturity(
                db.pool.clone(),
                settings(),
                db.wallet(),
                TestAccounts,
                db.premium(true),
                maturity,
            ),
            vec![],
        )
    };
    let raw = request(&db.revision);
    let committed = call(
        make_router(false),
        http_request(http::PURCHASE_PATH, raw.clone(), true),
        StatusCode::OK,
    )
    .await;
    assert_eq!(string(&value(&committed), "result"), "ACCEPTED");

    let router = make_router(true);
    let fresh = unique(&raw);
    call(
        router.clone(),
        http_request(http::PURCHASE_PATH, fresh, true),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    let replay = call(
        router.clone(),
        http_request(http::PURCHASE_PATH, raw.clone(), true),
        StatusCode::OK,
    )
    .await;
    assert_eq!(replay, committed);
    call(
        router,
        http_request(
            http::PURCHASE_PATH,
            change(&raw, "quantity", number(2)),
            true,
        ),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(
        db.wallet()
            .balance(uuid(ACCOUNT).unwrap())
            .await
            .unwrap()
            .available,
        750
    );
    assert_eq!(db.count("store_purchase_requests").await, 1);
    assert_eq!(db.count("store_orders").await, 1);
    assert_eq!(db.count("store_operations").await, 1);
    db.finish().await;
}

#[tokio::test]
async fn postgres_maturity_store_purchase_classifies_grant_revisions_and_bundles() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::new().await.expect("test database required");
    let account = uuid(ACCOUNT).unwrap();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,'maturity@example.invalid','test','active','en')")
        .bind(account).execute(&db.pool).await.unwrap();
    let credit = Uuid::now_v7();
    db.wallet()
        .adjust(credit, account, 1_000, account, "test funding")
        .await
        .unwrap();
    sqlx::query("INSERT INTO wallet_purchase_lots(purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
                 SELECT $1,$2,$1,'test','capture','test:sandbox',true,t,t+interval '30 days',30,'test',1000,1000 FROM (SELECT clock_timestamp() t) clock")
        .bind(credit).bind(account).execute(&db.pool).await.unwrap();
    let catalog = CatalogStore::new(db.pool.clone(), CatalogFlags { enabled: true });
    let item = serde_json::json!({"product_id":"oteryn.store.item_grant","product_version":"2","unit_kind":"ITEM","grant_key":"item:great_health_potion","grant_revision":"12","quantity":10});
    let premium = serde_json::json!({"product_id":"oteryn.premium_time","product_version":"1","unit_kind":"PREMIUM_TIME","grant_key":"premium_time","grant_revision":"1","quantity":30});
    let mut unknown = premium.clone();
    unknown["grant_revision"] = "2".into();
    let cosmetic = serde_json::json!({"product_id":"oteryn.store.outfit_unlock","product_version":"1","unit_kind":"COSMETIC","grant_key":"oteryn:outfit.test","grant_revision":"1","quantity":1});
    let mut settings = settings();
    settings.enabled_unit_kinds = vec!["ITEM".into(), "COSMETIC".into(), "PREMIUM_TIME".into()];
    settings.premium_snapshot_available = true;
    enum Expected {
        Accepted,
        PendingMaturity,
        Disabled,
        InvalidDocument,
    }
    let cases = [
        (vec![premium.clone()], Expected::Accepted),
        (vec![item.clone()], Expected::PendingMaturity),
        (vec![cosmetic.clone()], Expected::Disabled),
        (vec![item.clone(), cosmetic], Expected::Disabled),
        (vec![unknown], Expected::InvalidDocument),
        (vec![premium, item], Expected::PendingMaturity),
    ];
    let service = Purchases::new_with_maturity(
        db.pool.clone(),
        settings.clone(),
        db.wallet(),
        TestAccounts,
        db.premium(true),
        true,
    )
    .with_browser_item_offers();
    let mut own_use_revision = None;
    for (units, expected) in cases {
        let mut offer = Catalog::parse(PRICE_LIST.as_bytes()).unwrap().offers()[0].clone();
        offer.units = units
            .into_iter()
            .map(|unit| serde_json::from_value(unit).unwrap())
            .collect();
        let bytes = format!(
            r#"{{"contract_version":1,"offers":[{}]}}"#,
            serde_json::to_string(&offer).unwrap()
        );
        let imported = catalog
            .import(bytes.as_bytes(), account, &TestAccounts)
            .await;
        if matches!(expected, Expected::InvalidDocument) {
            assert!(matches!(imported, Err(CatalogError::InvalidDocument)));
            continue;
        }
        let revision = imported.unwrap();
        catalog
            .activate(&revision, account, &TestAccounts)
            .await
            .unwrap();
        let raw = unique(&request(&revision));
        if matches!(expected, Expected::Accepted) {
            own_use_revision = Some(revision);
            let answer = service.purchase(&raw).await.unwrap();
            assert_eq!(string(&value(&answer), "result"), "ACCEPTED");
            assert_eq!(service.purchase(&raw).await.unwrap(), answer);
        } else if matches!(expected, Expected::Disabled) {
            let answer = service.purchase(&raw).await.unwrap();
            assert_eq!(string(&value(&answer), "result"), "PURCHASE_DISABLED");
            assert_eq!(service.purchase(&raw).await.unwrap(), answer);
        } else {
            assert_eq!(service.purchase(&raw).await, Err(Error::Unavailable));
            let target = crate::web::TestTarget {
                character: uuid(string(&value(&raw), "character_id")).unwrap(),
                world: uuid(string(&value(&raw), "world_id")).unwrap(),
            };
            assert!(matches!(
                service.purchase_browser(&raw, &target, None).await,
                Err(Error::Funding(
                    oteryn_wallet::Refusal::CoinsPendingMaturity {
                        transferable: 0,
                        ..
                    }
                ))
            ));
        }
    }
    assert_eq!(
        db.wallet()
            .with_coin_maturity(true)
            .maturity_balance(account)
            .await
            .unwrap()
            .pending,
        750
    );
    assert_eq!(db.count("store_orders").await, 1);
    catalog
        .activate(&db.revision, account, &TestAccounts)
        .await
        .unwrap();
    let eligible_at: time::OffsetDateTime =
        sqlx::query_scalar("SELECT matures_at FROM wallet_purchase_lots WHERE purchase_id=$1")
            .bind(credit)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let raw = unique(&request(&db.revision));
    let target = crate::web::TestTarget {
        character: uuid(string(&value(&raw), "character_id")).unwrap(),
        world: uuid(string(&value(&raw), "world_id")).unwrap(),
    };
    assert_eq!(
        service.purchase_browser(&raw, &target, None).await,
        Err(Error::Funding(
            oteryn_wallet::Refusal::CoinsPendingMaturity {
                transferable: 0,
                eligible_at,
            }
        )),
    );
    let larger = change(&raw, "quantity", number(4));
    assert_eq!(
        service.purchase_browser(&larger, &target, None).await,
        Err(Error::Funding(oteryn_wallet::Refusal::InsufficientFunds)),
    );
    // With earned coins available, retrying the item purchase leaves the pending lot intact.
    db.fund(ACCOUNT, 250).await;
    let answer = service.purchase_browser(&raw, &target, None).await.unwrap();
    assert_eq!(string(&value(&answer), "result"), "ACCEPTED");
    let balance = db
        .wallet()
        .with_coin_maturity(true)
        .maturity_balance(account)
        .await
        .unwrap();
    assert_eq!((balance.transferable, balance.pending), (0, 750));

    let flag_off = Purchases::new_with_maturity(
        db.pool.clone(),
        settings,
        db.wallet(),
        TestAccounts,
        db.premium(true),
        false,
    )
    .with_browser_item_offers();
    let raw = unique(&request(&db.revision));
    let entries = db.count("wallet_entries").await;
    let operations = db.count("wallet_operations").await;
    assert_eq!(
        flag_off.purchase_browser(&raw, &target, None).await,
        Err(Error::Funding(
            oteryn_wallet::Refusal::CoinsPendingMaturity {
                transferable: 0,
                eligible_at,
            }
        )),
    );
    let answer = flag_off.purchase(&raw).await.unwrap();
    assert_eq!(string(&value(&answer), "result"), "INSUFFICIENT_BALANCE");
    assert_eq!(flag_off.purchase(&raw).await.unwrap(), answer);
    assert_eq!(db.count("wallet_entries").await, entries);
    assert_eq!(db.count("wallet_operations").await, operations);
    assert_eq!(db.count("store_orders").await, 2);
    let remaining: i64 =
        sqlx::query_scalar("SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1")
            .bind(credit)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(remaining, 750);

    let revision = own_use_revision.unwrap();
    catalog
        .activate(&revision, account, &TestAccounts)
        .await
        .unwrap();
    let raw = unique(&request(&revision));
    assert_eq!(
        flag_off
            .purchase(&change(&raw, "quantity", number(0)))
            .await,
        Err(Error::Invalid),
    );
    let answer = flag_off.purchase(&raw).await.unwrap();
    assert_eq!(string(&value(&answer), "result"), "ACCEPTED");
    assert_eq!(flag_off.purchase(&raw).await.unwrap(), answer);
    assert_eq!(db.count("wallet_entries").await, entries + 1);
    assert_eq!(db.count("store_orders").await, 3);
    let balance = db
        .wallet()
        .with_coin_maturity(false)
        .maturity_balance(account)
        .await
        .unwrap();
    assert_eq!(
        (balance.available, balance.transferable, balance.pending),
        (500, 0, 500)
    );
    db.finish().await;
}

#[path = "service_tests.rs"]
mod service_tests;
