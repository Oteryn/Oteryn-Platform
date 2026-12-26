//! `SERVICE` units: `OTERYN_V2_STORE_SERVICE_KIND_AMENDMENT_2026-12-22.md`.
use super::*;
use crate::catalog::Offer;
use crate::delivery::{
    Delivery, ServiceRefundError, ServiceRefundPaid, ServiceRefundRefusal, ServiceReversal,
};
use oteryn_characters::commands::services as commands;
use oteryn_wallet::MAX_BALANCE;
use std::collections::BTreeMap;

const CHARACTER: &str = "0192b6a0-4c00-7000-8000-000000000201";
const WORLD: &str = "0192b6a0-4c00-7000-8000-000000000301";
const BLESSING: &str = "store:blessing:twist_of_fate";
const NAME: &str = "store:character-name-change";
const SEX: &str = "store:character-sex-change";
const HIRELING: &str = "store:hireling:1001";
const WILDCARDS: &str = "store:prey-wildcards-20";
const PRICE: i64 = 250;
const NEW_PRICE: i64 = 400;
const FUNDS: i64 = 10_000;
/// Game's published price list, byte for byte. `SOURCE.md` beside it names the commit.
const PINNED: &[u8] =
    include_bytes!("../tests/fixtures/game-platform-catalogue/platform-catalogue.json");
/// The offers of section 1 of the amendment: key prefix and number of offers.
const GROUPS: [(&str, usize); 7] = [
    ("store:blessing:", 8),
    ("store:hireling:", 15),
    ("store:xp-boost-", 5),
    ("store:prey-wildcards-", 2),
    ("store:permanent-prey-slot", 1),
    ("store:charm-expansion", 1),
    ("store:character-", 2),
];

fn contract(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../docs/contracts/fixtures/store-service-v1")
        .join(name);
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}
fn manifest(section: &str) -> Value {
    contract("manifest.json").get(section).unwrap().clone()
}
/// The canonical bytes of a contract fixture, checked against its manifest.
fn golden(name: &str) -> Vec<u8> {
    let bytes = canonical::encode(&contract(name)).unwrap();
    let valid = manifest("valid");
    let entry = valid.get(name).unwrap();
    let length = number(u64::try_from(bytes.len()).unwrap());
    assert_eq!(entry.get("canonical_bytes"), Some(&length), "{name}");
    assert_eq!(
        string(entry, "sha256"),
        hex::encode(Sha256::digest(&bytes)),
        "{name}"
    );
    bytes
}
/// The bodies that the contract refuses for one message.
fn invalid(message: &str) -> Vec<(String, Vec<u8>)> {
    let cases: Vec<_> = array(&contract("manifest.json"), "invalid_cases")
        .iter()
        .filter(|case| string(case, "message") == message)
        .map(|case| {
            let body = canonical::encode(case.get("body").unwrap()).unwrap();
            (string(case, "case").to_owned(), body)
        })
        .collect();
    assert!(!cases.is_empty());
    cases
}
fn offer(key: &str, grant: &str, kind: &str, product: &str) -> String {
    format!(
        r#"{{"offer_key":"{key}","currency":"COINS","unit_price":"{PRICE}","max_quantity":1,"purchasable":true,"units":[{{"product_id":"{product}","product_version":"1","unit_kind":"{kind}","grant_key":"{grant}","grant_revision":"1","quantity":1}}]}}"#
    )
}
fn service_offer(key: &str, grant: &str) -> String {
    offer(key, grant, "SERVICE", "oteryn.store.character_service")
}
fn price_list(offers: &[String]) -> Vec<u8> {
    let offers = offers.join(",");
    format!(r#"{{"contract_version":1,"offers":[{offers}]}}"#).into_bytes()
}
fn catalogue() -> Vec<u8> {
    price_list(&[
        service_offer(BLESSING, "store-blessing:oteryn:blessing.twist_of_fate"),
        service_offer(NAME, NAME),
        service_offer(SEX, SEX),
        service_offer(HIRELING, HIRELING),
        service_offer(WILDCARDS, WILDCARDS),
        service_offer("store:prey-list", "prey-list-expansion"),
        offer("item", "item:potion", "ITEM", "oteryn.store.item_grant"),
        offer(
            "outfit",
            "oteryn:outfit.citizen",
            "COSMETIC",
            "oteryn.store.outfit_unlock",
        ),
        offer(
            "mount",
            "oteryn:mount.war_bear",
            "COSMETIC",
            "oteryn.store.mount_unlock",
        ),
    ])
}
/// The same offers at another price, so a newer revision.
fn repriced() -> Vec<u8> {
    let list = String::from_utf8(catalogue()).unwrap();
    let [old, new] = [PRICE, NEW_PRICE].map(|price| format!(r#""unit_price":"{price}""#));
    assert!(list.contains(&old));
    list.replace(&old, &new).into_bytes()
}
fn kinds(names: &[&str]) -> Settings {
    Settings {
        enabled_unit_kinds: names.iter().map(|&name| name.into()).collect(),
        ..settings()
    }
}
fn services() -> Settings {
    kinds(&["ITEM", "SERVICE"])
}

struct Shop {
    db: Database,
    revision: String,
    service: TestPurchases,
    delivery: Delivery,
}
#[derive(Debug, PartialEq, Eq)]
struct Unit {
    state: String,
    owed: Option<i64>,
    available: i64,
    room: i64,
    credits: i64,
}
fn unit(state: &str, owed: Option<i64>, available: i64, room: i64, credits: i64) -> Unit {
    Unit {
        state: state.into(),
        owed,
        available,
        room,
        credits,
    }
}
impl Shop {
    async fn open(settings: Settings) -> Option<Self> {
        let db = Database::new().await?;
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale,created_at)
             VALUES($1,'service@example.test','x','active','en',now())",
        )
        .bind(uuid(ACCOUNT).unwrap())
        .execute(&db.pool)
        .await
        .unwrap();
        db.fund(ACCOUNT, FUNDS).await;
        let service = db.service(settings.clone());
        let delivery = Delivery::new(db.pool.clone(), settings);
        let mut shop = Self {
            db,
            revision: String::new(),
            service,
            delivery,
        };
        shop.sell(&catalogue()).await;
        Some(shop)
    }
    async fn sell(&mut self, list: &[u8]) {
        let store = CatalogStore::new(self.db.pool.clone(), CatalogFlags { enabled: true });
        let actor = uuid(ACCOUNT).unwrap();
        self.revision = store.import(list, actor, &TestAccounts).await.unwrap();
        store
            .activate(&self.revision, actor, &TestAccounts)
            .await
            .unwrap();
    }
    fn request(&self, offer: &str) -> Vec<u8> {
        let request = golden("purchase-request.name-change.json");
        let request = change(&request, "catalog_revision", text(&self.revision));
        unique(&change(&request, "offer_key", text(offer)))
    }
    async fn result(&self, raw: &[u8]) -> String {
        string(&value(&self.service.purchase(raw).await.unwrap()), "result").into()
    }
    /// Buy one unit and return its DELIVER operation.
    async fn buy(&self, offer: &str) -> Uuid {
        self.buy_at(offer, PRICE).await
    }
    async fn buy_at(&self, offer: &str, price: i64) -> Uuid {
        let request = change(&self.request(offer), "unit_price", text(price));
        let answer = value(&self.service.purchase(&request).await.unwrap());
        assert_eq!(string(&answer, "result"), "ACCEPTED");
        uuid(string(&array(&answer, "units")[0], "delivery_operation_id")).unwrap()
    }
    async fn intent(&self, operation: Uuid) -> Vec<u8> {
        sqlx::query_scalar("SELECT intent_bytes FROM store_operations WHERE operation_id=$1")
            .bind(operation)
            .fetch_one(&self.db.pool)
            .await
            .unwrap()
    }
    async fn entitlement(&self, operation: Uuid) -> Uuid {
        uuid(string(
            &value(&self.intent(operation).await),
            "entitlement_id",
        ))
        .unwrap()
    }
    /// A contract receipt for the operation of this shop.
    async fn receipt(&self, name: &str, operation: Uuid) -> Vec<u8> {
        let intent = self.intent(operation).await;
        let mut receipt = value(&golden(name));
        for field in ["operation_id", "account_id", "entitlement_id"] {
            set(
                &mut receipt,
                field,
                value(&intent).get(field).unwrap().clone(),
            );
        }
        set(
            &mut receipt,
            "binding_digest",
            text(hex::encode(Sha256::digest(&intent))),
        );
        canonical::encode(&receipt).unwrap()
    }
    async fn unit(&self, operation: Uuid) -> Unit {
        let account = uuid(ACCOUNT).unwrap();
        let (state, owed, room, credits) = sqlx::query_as(
            "SELECT u.state,u.refund_owed,
                    (SELECT COALESCE(sum(amount),0)::bigint FROM wallet_incoming_capacity
                     WHERE id=u.entitlement_id),
                    (SELECT COALESCE(sum(amount),0)::bigint FROM wallet_operations
                     WHERE kind='store_reversal' AND id=u.entitlement_id)
             FROM store_fulfilment_units u JOIN store_operations o USING(entitlement_id)
             WHERE o.operation_id=$1",
        )
        .bind(operation)
        .fetch_one(&self.db.pool)
        .await
        .unwrap();
        let available = self.db.wallet().balance(account).await.unwrap().available;
        Unit {
            state,
            owed,
            available,
            room,
            credits,
        }
    }
    async fn read(&self, kind: &str, operation: Uuid) -> Result<Vec<u8>, Error> {
        self.delivery
            .read(
                &encode(
                    &object([
                        ("contract_version", number(1)),
                        ("operation", text("ReadStoreOperationIntentV1")),
                        ("source_authority", text(SOURCE)),
                        ("issuer_authority", text("OTERYN_PLATFORM_STORE_AUTHORITY")),
                        ("operation_kind", text(kind)),
                        ("operation_id", text(operation)),
                    ]),
                    512,
                )
                .unwrap(),
            )
            .await
    }
    async fn pending(&self) -> Vec<Uuid> {
        let request = object([
            ("contract_version", number(1)),
            ("operation", text("ListPendingStoreOperationsV1")),
            ("source_authority", text(SOURCE)),
            ("after_source_revision", text(0)),
            ("after_operation_id", text(Uuid::nil())),
            ("max_entries", number(32)),
        ]);
        let page = self.delivery.pending(&encode(&request, 512).unwrap()).await;
        array(&value(&page.unwrap()), "pending")
            .iter()
            .map(|entry| uuid(string(entry, "operation_id")).unwrap())
            .collect()
    }
    async fn restore(&self, restored: u64, generation: u64) -> u64 {
        let mut tx = self.db.pool.begin().await.unwrap();
        let reopened = self
            .delivery
            .reopen_in(&mut tx, Uuid::now_v7(), restored, generation)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        reopened
    }
    async fn status(&self, status: &str) {
        sqlx::query("UPDATE accounts SET status=$2 WHERE id=$1")
            .bind(uuid(ACCOUNT).unwrap())
            .bind(status)
            .execute(&self.db.pool)
            .await
            .unwrap();
    }
    /// Buy a service that Game refuses while the account is closed.
    async fn owe(&self) -> (Uuid, Uuid, Vec<u8>) {
        let operation = self.buy(HIRELING).await;
        let refused = self
            .receipt("receipt.hireling.rejected-already-owned.json", operation)
            .await;
        self.status("closed").await;
        self.delivery.receipt(&refused).await.unwrap();
        assert_eq!(self.unit(operation).await.owed, Some(PRICE));
        (operation, self.entitlement(operation).await, refused)
    }
    async fn unresolved(&self) -> i64 {
        self.db
            .count("store_reconcile_state WHERE resolved_receipt_id IS NULL")
            .await
    }
    /// Every intent kind that exists for services.
    async fn issued(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT DISTINCT o.operation_kind FROM store_operations o
             JOIN store_fulfilment_units u USING(entitlement_id)
             WHERE u.unit_kind='SERVICE' ORDER BY 1",
        )
        .fetch_all(&self.db.pool)
        .await
        .unwrap()
    }
}
fn generation(raw: &[u8], number: u64) -> Vec<u8> {
    change(raw, "recovery_generation", text(number))
}
/// Wait until `count` sessions queue behind the given backend.
async fn blocked_by(pool: &PgPool, holder: i32, count: i64) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid))",
            )
            .bind(holder)
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting >= count {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
async fn backend(connection: &mut PgConnection) -> i32 {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(connection)
        .await
        .unwrap()
}

#[test]
fn price_list_follows_the_service_fixtures() {
    let list = golden("price-list.valid.json");
    let catalog = Catalog::parse(&list).unwrap();
    assert_eq!(catalog.canonical_bytes(), list);
    assert_eq!(catalog.revision(), hex::encode(Sha256::digest(&list)));
    for (case, body) in invalid("price-list") {
        assert!(Catalog::parse(&body).is_err(), "{case}");
    }
    // Every fixed member of a service, and a second unit next to it. Items keep
    // their own values.
    let second = r#""quantity":1},{"product_id":"oteryn.store.mount_unlock","product_version":"1","unit_kind":"COSMETIC","grant_key":"oteryn:mount.war_bear","grant_revision":"1","quantity":1}"#;
    for (valid, accepted) in [
        (service_offer(NAME, NAME), false),
        (
            offer("item", "item:potion", "ITEM", "oteryn.store.item_grant"),
            true,
        ),
    ] {
        assert!(Catalog::parse(&price_list(std::slice::from_ref(&valid))).is_ok());
        for (member, other) in [
            (r#""max_quantity":1"#, r#""max_quantity":2"#),
            (r#""product_version":"1""#, r#""product_version":"2""#),
            (r#""grant_revision":"1""#, r#""grant_revision":"2""#),
            (r#""quantity":1}"#, r#""quantity":20}"#),
            (r#""quantity":1}"#, second),
        ] {
            let changed = valid.replace(member, other);
            assert_ne!(changed, valid);
            let parsed = Catalog::parse(&price_list(&[changed]));
            assert_eq!(parsed.is_ok(), accepted, "{other}");
        }
    }
    let product = service_offer(NAME, NAME).replace("character_service", "item_grant");
    assert!(Catalog::parse(&price_list(&[product])).is_err());
}

#[test]
fn receipts_and_settings_know_the_kind() {
    assert!(services().valid());
    assert!(Settings::default().prey_v2_worlds.is_empty());
    let lookup = |value: &'static str| {
        Settings::from_lookup(move |name| {
            (name == "PRODUCTS_ENTITLEMENTS_STORE_PREY_V2_WORLDS").then(|| value.into())
        })
    };
    let limit = |value: Option<&'static str>| {
        Settings::from_lookup(move |name| {
            value
                .filter(|_| name == "PRODUCTS_ENTITLEMENTS_STORE_MAX_PENDING_SERVICES")
                .map(Into::into)
        })
        .max_pending_services
    };
    assert_eq!(
        [limit(None), limit(Some("7")), limit(Some("many"))],
        [10_000, 7, 0]
    );
    assert!(!Settings::from_lookup(|_| None).sells_prey_v2(WORLD));
    assert!(!lookup("[]").sells_prey_v2(WORLD));
    let listed = lookup(r#"["0192b6a0-4c00-7000-8000-000000000301"]"#);
    assert!(listed.sells_prey_v2(WORLD) && !listed.sells_prey_v2(CHARACTER));
    // An unreadable list counts for every world.
    for broken in ["", "true", WORLD, r#"["world"]"#] {
        assert!(lookup(broken).sells_prey_v2(WORLD), "{broken}");
    }
}

#[tokio::test]
async fn purchase_and_intents_match_the_contract_bytes() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    // The answer binds the exact bytes of its request.
    let contract_request = golden("purchase-request.name-change.json");
    PurchaseRequest::decode(&contract_request).unwrap();
    assert_eq!(
        string(&contract("purchase-answer.accepted.json"), "request_digest"),
        hex::encode(Sha256::digest(&contract_request))
    );
    // The purchase answer of the contract, with the generated identities.
    let raw = shop.request(NAME);
    let bytes = shop.service.purchase(&raw).await.unwrap();
    let answer = value(&bytes);
    let mut expected = value(&golden("purchase-answer.accepted.json"));
    set(
        &mut expected,
        "purchase_request_id",
        text(string(&value(&raw), "purchase_request_id")),
    );
    set(
        &mut expected,
        "request_digest",
        text(hex::encode(Sha256::digest(&raw))),
    );
    set(&mut expected, "available_after", text(FUNDS - PRICE));
    for key in ["order_id", "decided_at"] {
        set(&mut expected, key, answer.get(key).unwrap().clone());
    }
    let sold = &array(&answer, "units")[0];
    let mut units = array(&expected, "units").to_vec();
    for key in ["entitlement_id", "delivery_operation_id"] {
        set(&mut units[0], key, sold.get(key).unwrap().clone());
    }
    set(&mut expected, "units", Value::Array(units));
    assert_eq!(bytes, canonical::encode(&expected).unwrap());
    assert_eq!(shop.service.purchase(&raw).await.unwrap(), bytes);

    for (name, offer) in [
        ("intent.deliver-blessing.json", BLESSING),
        ("intent.deliver-name-change.json", NAME),
        ("intent.deliver-prey-wildcards.json", WILDCARDS),
        ("intent.deliver-hireling.json", HIRELING),
    ] {
        let raw = shop.request(offer);
        let answer = value(&shop.service.purchase(&raw).await.unwrap());
        let operation = uuid(string(&array(&answer, "units")[0], "delivery_operation_id")).unwrap();
        let stored = shop.intent(operation).await;
        let mut expected = value(&golden(name));
        set(
            &mut expected,
            "purchase_request_id",
            value(&raw).get("purchase_request_id").unwrap().clone(),
        );
        set(&mut expected, "catalog_revision", text(&shop.revision));
        for key in [
            "source_revision",
            "operation_id",
            "order_id",
            "entitlement_id",
            "issued_at_source",
        ] {
            set(&mut expected, key, value(&stored).get(key).unwrap().clone());
        }
        assert_eq!(stored, canonical::encode(&expected).unwrap(), "{name}");
        assert_eq!(shop.read("DELIVER", operation).await.unwrap(), stored);
    }
    // The other kinds keep the members of the base contract.
    let item = shop.buy("item").await;
    let Value::Object(members) = value(&shop.intent(item).await) else {
        panic!("object")
    };
    let Value::Object(base) = value(&fixture("intent.deliver-item.json")) else {
        panic!("object")
    };
    let names = |members: &[(String, Value)]| -> Vec<String> {
        members.iter().map(|(name, _)| name.clone()).collect()
    };
    assert_eq!(names(&members), names(&base));
    shop.db.finish().await;
}

#[tokio::test]
async fn disabled_services_and_cosmetics_are_refused_without_a_debit() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(kinds(&["ITEM", "COSMETIC"])).await else {
        return;
    };
    for offer in [BLESSING, NAME, HIRELING, WILDCARDS, "outfit", "mount"] {
        assert_eq!(
            shop.result(&shop.request(offer)).await,
            "PURCHASE_DISABLED",
            "{offer}"
        );
    }
    let enabled = shop.db.service(kinds(&["ITEM", "COSMETIC", "SERVICE"]));
    let quantity = change(&shop.request(BLESSING), "quantity", number(2));
    let answer = value(&enabled.purchase(&quantity).await.unwrap());
    assert_eq!(string(&answer, "result"), "OFFER_UNAVAILABLE");
    for offer in ["outfit", "mount"] {
        let answer = value(&enabled.purchase(&shop.request(offer)).await.unwrap());
        assert_eq!(string(&answer, "result"), "PURCHASE_DISABLED", "{offer}");
    }
    assert_eq!(shop.db.count("store_orders").await, 0);
    assert_eq!(shop.db.count("wallet_operations").await, 1);
    // The portal checkout sells the item, never the service.
    let browser = shop.db.service(services()).with_browser_item_offers();
    let target = crate::web::TestTarget {
        character: uuid(CHARACTER).unwrap(),
        world: uuid(WORLD).unwrap(),
    };
    for (offer, expected) in [("item", "ACCEPTED"), (BLESSING, "PURCHASE_DISABLED")] {
        let answer = browser
            .purchase_browser(&shop.request(offer), &target, None)
            .await
            .unwrap();
        assert_eq!(string(&value(&answer), "result"), expected, "{offer}");
    }
    shop.db.finish().await;
}

#[tokio::test]
async fn refused_service_is_refunded_once_and_a_conflict_moves_nothing() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let mut entries = 0;
    for (offer, name) in [
        (HIRELING, "receipt.hireling.rejected-already-owned.json"),
        (NAME, "receipt.name-change.rejected-name-unavailable.json"),
        (NAME, "receipt.name-change.rejected-target-ineligible.json"),
        (
            WILDCARDS,
            "receipt.prey-wildcards.rejected-limit-reached.json",
        ),
        (HIRELING, "receipt.hireling.rejected-revoked.json"),
    ] {
        let operation = shop.buy(offer).await;
        assert_eq!(
            shop.unit(operation).await,
            unit("DELIVERY_PENDING", None, FUNDS - PRICE, PRICE, 0)
        );
        let raw = shop.receipt(name, operation).await;
        let (first, second) =
            tokio::join!(shop.delivery.receipt(&raw), shop.delivery.receipt(&raw));
        assert_eq!(first, second, "{name}");
        first.unwrap();
        shop.delivery.receipt(&raw).await.unwrap();
        assert_eq!(
            shop.unit(operation).await,
            unit("REFUNDED", None, FUNDS, 0, PRICE),
            "{name}"
        );
        entries += 1;
        let reason: String = sqlx::query_scalar("SELECT reason FROM wallet_operations WHERE id=$1")
            .bind(shop.entitlement(operation).await)
            .fetch_one(&shop.db.pool)
            .await
            .unwrap();
        assert_eq!(
            reason,
            format!("store-service-refund:{}", shop.entitlement(operation).await)
        );
    }
    // The base codes refund too: the manifest lists every one of them.
    for code in array(&manifest("deliver_settlement"), "REFUNDED") {
        let Value::String(code) = code else {
            panic!("code")
        };
        let operation = shop.buy(BLESSING).await;
        let raw = shop
            .receipt("receipt.hireling.rejected-revoked.json", operation)
            .await;
        let raw = change(&raw, "result_code", text(code));
        shop.delivery.receipt(&raw).await.unwrap();
        assert_eq!(
            shop.unit(operation).await,
            unit("REFUNDED", None, FUNDS, 0, PRICE),
            "{code}"
        );
        entries += 1;
    }
    let credits = shop
        .db
        .count("wallet_operations WHERE kind='store_reversal'")
        .await;
    assert_eq!(credits, entries);

    // Nothing proves that a conflicting operation was not applied.
    let operation = shop.buy(HIRELING).await;
    let raw = shop
        .receipt("receipt.hireling.rejected-revoked.json", operation)
        .await;
    let conflict = change(&raw, "result_code", text("STORE_OPERATION_CONFLICT"));
    shop.delivery.receipt(&conflict).await.unwrap();
    assert_eq!(
        shop.unit(operation).await,
        unit("MANUAL_REVIEW", None, FUNDS - PRICE, PRICE, 0)
    );
    assert_eq!(shop.issued().await, ["DELIVER"]);
    shop.db.finish().await;
}

#[tokio::test]
async fn service_codes_are_refused_for_other_units_and_wrong_outcomes() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let item = shop.buy("item").await;
    for (name, product) in [
        (
            "receipt.hireling.rejected-already-owned.json",
            "oteryn.store.item_grant",
        ),
        (
            "receipt.hireling.rejected-revoked.json",
            "oteryn.store.item_grant",
        ),
    ] {
        let raw = change(&shop.receipt(name, item).await, "product_id", text(product));
        assert_eq!(
            shop.delivery.receipt(&raw).await,
            Err(Error::Invalid),
            "{name}"
        );
    }
    // They answer a DELIVER, never the refund request of a service.
    let request = shop
        .receipt(
            "receipt.revoke-hireling.rejected-already-applied.json",
            item,
        )
        .await;
    assert_ne!(shop.delivery.receipt(&request).await, Err(Error::Invalid));
    for name in [
        "receipt.name-change.rejected-name-unavailable.json",
        "receipt.hireling.rejected-already-owned.json",
        "receipt.prey-wildcards.rejected-limit-reached.json",
        "receipt.name-change.rejected-target-ineligible.json",
    ] {
        let code = string(&value(&golden(name)), "result_code").to_owned();
        let raw = change(&request, "result_code", text(&code));
        assert_eq!(
            shop.delivery.receipt(&raw).await,
            Err(Error::Invalid),
            "{code}"
        );
    }
    for (case, raw) in invalid("receipt") {
        assert_eq!(
            shop.delivery.receipt(&raw).await,
            Err(Error::Invalid),
            "{case}"
        );
    }
    assert_eq!(shop.unit(item).await.state, "DELIVERY_PENDING");
    assert_eq!(shop.db.count("store_receipts").await, 0);
    shop.db.finish().await;
}

#[tokio::test]
async fn failed_credit_keeps_the_receipt_out_until_a_retry() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let operation = shop.buy(HIRELING).await;
    let raw = shop
        .receipt("receipt.hireling.rejected-already-owned.json", operation)
        .await;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_credit() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'storage'; END $$;
         CREATE TRIGGER refuse_credit BEFORE INSERT ON wallet_entries
         FOR EACH ROW EXECUTE FUNCTION refuse_credit();",
    )
    .execute(&shop.db.pool)
    .await
    .unwrap();
    assert_eq!(shop.delivery.receipt(&raw).await, Err(Error::Unavailable));
    assert_eq!(shop.db.count("store_receipts").await, 0);
    assert_eq!(
        shop.unit(operation).await,
        unit("DELIVERY_PENDING", None, FUNDS - PRICE, PRICE, 0)
    );
    sqlx::raw_sql("DROP TRIGGER refuse_credit ON wallet_entries")
        .execute(&shop.db.pool)
        .await
        .unwrap();
    shop.delivery.receipt(&raw).await.unwrap();
    assert_eq!(
        shop.unit(operation).await,
        unit("REFUNDED", None, FUNDS, 0, PRICE)
    );
    shop.db.finish().await;
}

#[tokio::test]
async fn refund_request_issues_the_contract_intent_and_never_credits() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    // Both receipt orders end in one credit.
    for revoke_first in [true, false] {
        let operation = shop.buy(HIRELING).await;
        let entitlement = shop.entitlement(operation).await;
        let revoke = shop
            .delivery
            .request_service_refund(entitlement, ServiceReversal::Refund)
            .await
            .unwrap();
        assert_eq!(
            shop.delivery
                .request_service_refund(entitlement, ServiceReversal::Refund)
                .await
                .unwrap(),
            revoke
        );
        let stored = shop.intent(revoke).await;
        let mut expected = value(&golden("intent.revoke-hireling.json"));
        for key in ["source_revision", "operation_id", "issued_at_source"] {
            set(&mut expected, key, value(&stored).get(key).unwrap().clone());
        }
        set(&mut expected, "delivery_operation_id", text(operation));
        set(&mut expected, "entitlement_id", text(entitlement));
        assert_eq!(stored, canonical::encode(&expected).unwrap());
        assert_eq!(shop.read("REVOKE_UNCLAIMED", revoke).await.unwrap(), stored);

        let revoked = shop
            .receipt("receipt.revoke-hireling.committed.json", revoke)
            .await;
        let refused = shop
            .receipt("receipt.hireling.rejected-revoked.json", operation)
            .await;
        if revoke_first {
            shop.delivery.receipt(&revoked).await.unwrap();
            assert_eq!(
                shop.unit(operation).await,
                unit("DELIVERY_PENDING", None, FUNDS - PRICE, PRICE, 0)
            );
            shop.delivery.receipt(&refused).await.unwrap();
        } else {
            shop.delivery.receipt(&refused).await.unwrap();
            shop.delivery.receipt(&revoked).await.unwrap();
        }
        assert_eq!(
            shop.unit(operation).await,
            unit("REFUNDED", None, FUNDS, 0, PRICE)
        );
        assert_eq!(
            shop.delivery
                .request_service_refund(entitlement, ServiceReversal::Refund)
                .await,
            Err(Error::Conflict)
        );
    }

    // The service was applied first: it stays delivered and nothing is held against
    // the account.
    let operation = shop.buy(HIRELING).await;
    let entitlement = shop.entitlement(operation).await;
    let revoke = shop
        .delivery
        .request_service_refund(entitlement, ServiceReversal::Refund)
        .await
        .unwrap();
    let lost = shop
        .receipt(
            "receipt.revoke-hireling.rejected-already-applied.json",
            revoke,
        )
        .await;
    shop.delivery.receipt(&lost).await.unwrap();
    assert_eq!(shop.unit(operation).await.state, "DELIVERY_PENDING");
    let applied = shop
        .receipt("receipt.blessing.committed.json", operation)
        .await;
    shop.delivery.receipt(&applied).await.unwrap();
    assert_eq!(
        shop.unit(operation).await,
        unit("DELIVERED", None, FUNDS - PRICE, 0, 0)
    );
    assert_eq!(
        shop.delivery
            .request_service_refund(entitlement, ServiceReversal::Refund)
            .await,
        Err(Error::Conflict)
    );
    let next = shop.buy(BLESSING).await;

    // A conflict stays in review whatever the request says, and blocks no purchase.
    let revoke = shop
        .delivery
        .request_service_refund(shop.entitlement(next).await, ServiceReversal::Refund)
        .await
        .unwrap();
    for (name, operation) in [
        ("receipt.hireling.rejected-revoked.json", next),
        (
            "receipt.revoke-hireling.rejected-already-applied.json",
            revoke,
        ),
    ] {
        let raw = shop.receipt(name, operation).await;
        let raw = change(&raw, "result_code", text("STORE_OPERATION_CONFLICT"));
        shop.delivery.receipt(&raw).await.unwrap();
    }
    assert_eq!(shop.unit(next).await.state, "MANUAL_REVIEW");
    assert_eq!(shop.unit(next).await.credits, 0);
    let item = shop.buy("item").await;

    // Only an open service has this request.
    for unknown in [shop.entitlement(item).await, Uuid::now_v7()] {
        assert!(
            shop.delivery
                .request_service_refund(unknown, ServiceReversal::Refund)
                .await
                .is_err()
        );
    }
    assert_eq!(shop.issued().await, ["DELIVER", "REVOKE_UNCLAIMED"]);
    shop.db.finish().await;
}

#[tokio::test]
async fn refund_request_races_the_receipt_in_both_orders() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    for request_first in [true, false] {
        for name in [
            "receipt.blessing.committed.json",
            "receipt.hireling.rejected-already-owned.json",
        ] {
            let before = shop.unit(shop.buy(BLESSING).await).await.available;
            let operation = shop.buy(HIRELING).await;
            let entitlement = shop.entitlement(operation).await;
            let raw = shop.receipt(name, operation).await;
            let mut gate = shop.db.pool.begin().await.unwrap();
            let holder = backend(&mut gate).await;
            sqlx::query("SELECT pg_advisory_xact_lock(29,1)")
                .execute(&mut *gate)
                .await
                .unwrap();
            let request = || {
                let delivery = shop.delivery.clone();
                tokio::spawn(async move {
                    delivery
                        .request_service_refund(entitlement, ServiceReversal::Refund)
                        .await
                })
            };
            let receipt = || {
                let (delivery, raw) = (shop.delivery.clone(), raw.clone());
                tokio::spawn(async move { delivery.receipt(&raw).await })
            };
            let (requested, received);
            if request_first {
                requested = request();
                blocked_by(&shop.db.pool, holder, 1).await;
                received = receipt();
            } else {
                received = receipt();
                blocked_by(&shop.db.pool, holder, 1).await;
                requested = request();
            }
            blocked_by(&shop.db.pool, holder, 2).await;
            gate.commit().await.unwrap();
            received.await.unwrap().unwrap();
            let requested = requested.await.unwrap();
            assert_eq!(requested.is_ok(), request_first);
            if !request_first {
                assert_eq!(requested, Err(Error::Conflict));
            }
            let expected = if name.contains("committed") {
                unit("DELIVERED", None, before - PRICE, 0, 0)
            } else {
                unit("REFUNDED", None, before, 0, PRICE)
            };
            assert_eq!(shop.unit(operation).await, expected);
        }
    }
    shop.db.finish().await;
}

#[tokio::test]
async fn refunded_service_is_never_reopened_or_delivered() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let operation = shop.buy(HIRELING).await;
    let entitlement = shop.entitlement(operation).await;
    let revoke = shop
        .delivery
        .request_service_refund(entitlement, ServiceReversal::Refund)
        .await
        .unwrap();
    let refused = shop
        .receipt("receipt.hireling.rejected-revoked.json", operation)
        .await;
    let revoked = shop
        .receipt("receipt.revoke-hireling.committed.json", revoke)
        .await;
    shop.delivery.receipt(&refused).await.unwrap();
    shop.delivery.receipt(&revoked).await.unwrap();
    let refunded = unit("REFUNDED", None, FUNDS, 0, PRICE);
    assert_eq!(shop.unit(operation).await, refunded);

    // The restored Game lost both receipts.
    assert_eq!(shop.restore(3, 8).await, 0);
    assert_eq!(shop.unresolved().await, 0);
    assert_eq!(shop.unit(operation).await, refunded);
    for (kind, id) in [("DELIVER", operation), ("REVOKE_UNCLAIMED", revoke)] {
        assert_eq!(shop.read(kind, id).await, Err(Error::Conflict), "{kind}");
        assert_eq!(
            shop.read(kind, Uuid::now_v7()).await,
            Err(Error::UnknownAccount)
        );
    }
    // An effect from an abandoned timeline changes nothing.
    let applied = shop
        .receipt("receipt.blessing.committed.json", operation)
        .await;
    for raw in [&applied, &generation(&applied, 8)] {
        assert_eq!(shop.delivery.receipt(raw).await, Err(Error::Conflict));
    }
    assert_eq!(shop.unit(operation).await, refunded);
    shop.delivery.receipt(&refused).await.unwrap();
    assert_eq!(shop.unit(operation).await, refunded);

    // A pending, a delivered and a reviewed service stay readable.
    let pending = shop.buy(BLESSING).await;
    shop.read("DELIVER", pending).await.unwrap();
    let applied = generation(
        &shop
            .receipt("receipt.blessing.committed.json", pending)
            .await,
        8,
    );
    shop.delivery.receipt(&applied).await.unwrap();
    shop.read("DELIVER", pending).await.unwrap();
    let item = shop.buy("item").await;
    shop.read("DELIVER", item).await.unwrap();
    shop.db.finish().await;
}

#[tokio::test]
async fn lost_delivery_is_reopened_with_room_and_decided_once_more() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let (first, second) = (shop.buy(HIRELING).await, shop.buy(BLESSING).await);
    let paid = FUNDS - 2 * PRICE;
    for operation in [first, second] {
        let raw = shop
            .receipt("receipt.blessing.committed.json", operation)
            .await;
        shop.delivery.receipt(&raw).await.unwrap();
        assert_eq!(
            shop.unit(operation).await,
            unit("DELIVERED", None, paid, 0, 0)
        );
    }
    assert_eq!(shop.restore(7, 8).await, 2);
    assert_eq!(shop.unresolved().await, 2);
    for operation in [first, second] {
        assert_eq!(
            shop.unit(operation).await,
            unit("DELIVERY_PENDING", None, paid, PRICE, 0)
        );
        shop.read("DELIVER", operation).await.unwrap();
    }
    let applied = shop.receipt("receipt.blessing.committed.json", first).await;
    shop.delivery
        .receipt(&generation(&applied, 8))
        .await
        .unwrap();
    assert_eq!(shop.unit(first).await, unit("DELIVERED", None, paid, 0, 0));
    let refused = shop
        .receipt("receipt.hireling.rejected-already-owned.json", second)
        .await;
    shop.delivery
        .receipt(&generation(&refused, 8))
        .await
        .unwrap();
    assert_eq!(
        shop.unit(second).await,
        unit("REFUNDED", None, paid + PRICE, 0, PRICE)
    );
    assert_eq!(shop.unresolved().await, 0);
    // The next restore reopens the applied one alone.
    assert_eq!(shop.restore(7, 9).await, 1);
    assert_eq!(shop.unit(second).await.state, "REFUNDED");
    shop.db.finish().await;
}

#[tokio::test]
async fn credit_that_no_retry_can_fix_is_recorded_as_owed() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    // The restore finds a full balance: the notice succeeds without room.
    let operation = shop.buy(HIRELING).await;
    let applied = shop
        .receipt("receipt.blessing.committed.json", operation)
        .await;
    shop.delivery.receipt(&applied).await.unwrap();
    shop.db.fund(ACCOUNT, MAX_BALANCE - (FUNDS - PRICE)).await;
    assert_eq!(shop.restore(7, 8).await, 1);
    assert_eq!(
        shop.unit(operation).await,
        unit("DELIVERY_PENDING", None, MAX_BALANCE, 0, 0)
    );
    let refused = generation(
        &shop
            .receipt("receipt.hireling.rejected-already-owned.json", operation)
            .await,
        8,
    );
    shop.delivery.receipt(&refused).await.unwrap();
    let owed = unit("REFUNDED", Some(PRICE), MAX_BALANCE, 0, 0);
    assert_eq!(shop.unit(operation).await, owed);
    assert_eq!(shop.unresolved().await, 0);
    shop.delivery.receipt(&refused).await.unwrap();
    assert_eq!(shop.unit(operation).await, owed);

    // A purchase that would leave no room for its refund is refused before a debit.
    let account = uuid(ACCOUNT).unwrap();
    sqlx::query("INSERT INTO wallet_incoming_capacity(id,account_id,amount) VALUES($1,$2,1)")
        .bind(account)
        .bind(account)
        .execute(&shop.db.pool)
        .await
        .unwrap();
    assert_eq!(
        shop.result(&shop.request(BLESSING)).await,
        "OFFER_UNAVAILABLE"
    );
    assert_eq!(shop.unit(operation).await.available, MAX_BALANCE);
    assert_eq!(shop.db.count("store_orders").await, 1);
    sqlx::query("DELETE FROM wallet_incoming_capacity WHERE id=$1")
        .bind(account)
        .execute(&shop.db.pool)
        .await
        .unwrap();

    // A closed account.
    let operation = shop.buy(BLESSING).await;
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(account)
        .execute(&shop.db.pool)
        .await
        .unwrap();
    let refused = generation(
        &shop
            .receipt("receipt.hireling.rejected-already-owned.json", operation)
            .await,
        8,
    );
    shop.delivery.receipt(&refused).await.unwrap();
    let owed = unit("REFUNDED", Some(PRICE), MAX_BALANCE - PRICE, 0, 0);
    assert_eq!(shop.unit(operation).await, owed);
    // Every REFUNDED rule applies to it.
    assert_eq!(shop.restore(8, 9).await, 0);
    assert_eq!(shop.read("DELIVER", operation).await, Err(Error::Conflict));
    assert_eq!(shop.unit(operation).await, owed);
    shop.db.finish().await;
}

async fn pay(
    pool: &PgPool,
    delivery: &Delivery,
    entitlement: Uuid,
) -> Result<ServiceRefundPaid, ServiceRefundError> {
    let mut tx = pool.begin().await.unwrap();
    let paid = delivery
        .pay_owed_service_refund_in(&mut tx, entitlement)
        .await;
    if paid.is_ok() {
        tx.commit().await.unwrap();
    } else {
        tx.rollback().await.unwrap();
    }
    paid
}
/// The whole owed amount reached the balance.
fn paid_in_full() -> Result<ServiceRefundPaid, ServiceRefundError> {
    Ok(ServiceRefundPaid {
        owed: PRICE,
        credited: PRICE,
    })
}
fn refused<T>(refusal: ServiceRefundRefusal) -> Result<T, ServiceRefundError> {
    Err(ServiceRefundError::Refused(refusal))
}

#[tokio::test]
async fn owed_refund_waits_for_the_account_and_is_paid_once() {
    use ServiceRefundRefusal::{AccountClosed, BalanceFull, NothingOwed};
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    // Paid units outlive the sale of services.
    let delivery = Delivery::new(shop.db.pool.clone(), kinds(&["ITEM"]));
    let pool = &shop.db.pool;
    let (operation, entitlement, receipt) = shop.owe().await;
    let owed = |available| unit("REFUNDED", Some(PRICE), available, 0, 0);

    let mut db = pool.acquire().await.unwrap();
    assert_eq!(
        delivery.owed_service_refund_in(&mut db, entitlement).await,
        refused(AccountClosed)
    );
    assert_eq!(
        pay(pool, &delivery, entitlement).await,
        refused(AccountClosed)
    );
    assert_eq!(shop.unit(operation).await, owed(FUNDS - PRICE));

    shop.status("active").await;
    shop.db.fund(ACCOUNT, MAX_BALANCE - (FUNDS - PRICE)).await;
    assert_eq!(
        delivery.owed_service_refund_in(&mut db, entitlement).await,
        Ok(PRICE)
    );
    assert_eq!(
        pay(pool, &delivery, entitlement).await,
        refused(BalanceFull)
    );
    assert_eq!(shop.unit(operation).await, owed(MAX_BALANCE));

    // Without the exchange or outside its environments nothing is paid.
    for settings in [
        Settings {
            delivery_enabled: false,
            ..services()
        },
        Settings {
            environment: "production".into(),
            ..services()
        },
    ] {
        assert_eq!(
            pay(pool, &Delivery::new(pool.clone(), settings), entitlement).await,
            Err(ServiceRefundError::Store(Error::Unavailable))
        );
    }

    shop.db.fund(ACCOUNT, -PRICE).await;
    assert_eq!(pay(pool, &delivery, entitlement).await, paid_in_full());
    let paid = unit("REFUNDED", None, MAX_BALANCE, 0, PRICE);
    assert_eq!(shop.unit(operation).await, paid);
    let reason: String = sqlx::query_scalar("SELECT reason FROM wallet_operations WHERE id=$1")
        .bind(entitlement)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(reason, format!("store-service-refund:{entitlement}"));

    // Neither a second payout, nor the receipt again, nor a restore moves more.
    assert_eq!(
        pay(pool, &delivery, entitlement).await,
        refused(NothingOwed)
    );
    assert_eq!(
        delivery.owed_service_refund_in(&mut db, entitlement).await,
        refused(NothingOwed)
    );
    shop.delivery.receipt(&receipt).await.unwrap();
    assert_eq!(shop.restore(3, 8).await, 0);
    assert_eq!(shop.unit(operation).await, paid);
    assert_eq!(
        pay(pool, &delivery, Uuid::now_v7()).await,
        Err(ServiceRefundError::Store(Error::Invalid))
    );
    drop(db);
    shop.db.finish().await;
}

#[tokio::test]
async fn payout_reports_what_a_reversed_purchase_left_out() {
    const BOUGHT: i64 = 100;
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let (pool, account) = (&shop.db.pool, uuid(ACCOUNT).unwrap());
    // A coin purchase pays for a part of the service.
    let bought = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
         VALUES($1,$2,'test',$1::uuid::text,499,'EUR','succeeded')",
    )
    .bind(bought)
    .bind(account)
    .execute(pool)
    .await
    .unwrap();
    shop.db
        .wallet()
        .adjust(bought, account, BOUGHT, Uuid::now_v7(), "test purchase")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO wallet_purchase_lots(purchase_id,account_id,credit_operation_id,provider,
             capture_id,method_code,sandbox,purchased_at,matures_at,hold_days,policy_revision,
             credited,remaining)
         VALUES($1,$2,$1,'test',$1::uuid::text,'test:sandbox',true,now(),now(),0,'test',$3,$3)",
    )
    .bind(bought)
    .bind(account)
    .bind(BOUGHT)
    .execute(pool)
    .await
    .unwrap();
    let (operation, entitlement, _) = shop.owe().await;
    let remaining: i64 =
        sqlx::query_scalar("SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1")
            .bind(bought)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(remaining, 0);

    // Its payment is reversed before the refund is paid.
    sqlx::query("UPDATE payment_intents SET state='chargeback' WHERE id=$1")
        .bind(bought)
        .execute(pool)
        .await
        .unwrap();
    shop.status("active").await;
    assert_eq!(
        pay(pool, &shop.delivery, entitlement).await,
        Ok(ServiceRefundPaid {
            owed: PRICE,
            credited: PRICE - BOUGHT,
        })
    );
    // The Wallet operation keeps the full price, which is why it is not enough.
    assert_eq!(
        shop.unit(operation).await,
        unit("REFUNDED", None, FUNDS, 0, PRICE)
    );
    shop.db.finish().await;
}

#[tokio::test]
async fn concurrent_payouts_and_a_repeated_receipt_credit_once() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let (operation, entitlement, receipt) = shop.owe().await;
    shop.status("active").await;
    let mut gate = shop.db.pool.begin().await.unwrap();
    let holder = backend(&mut gate).await;
    sqlx::query("SELECT pg_advisory_xact_lock(29,1)")
        .execute(&mut *gate)
        .await
        .unwrap();
    let payout = || {
        let (pool, delivery) = (shop.db.pool.clone(), shop.delivery.clone());
        tokio::spawn(async move { pay(&pool, &delivery, entitlement).await })
    };
    let (first, second) = (payout(), payout());
    let repeated = {
        let delivery = shop.delivery.clone();
        tokio::spawn(async move { delivery.receipt(&receipt).await })
    };
    blocked_by(&shop.db.pool, holder, 3).await;
    gate.commit().await.unwrap();
    let mut results = [first.await.unwrap(), second.await.unwrap()];
    results.sort_by_key(Result::is_err);
    assert_eq!(
        results,
        [paid_in_full(), refused(ServiceRefundRefusal::NothingOwed)]
    );
    repeated.await.unwrap().unwrap();
    assert_eq!(
        shop.unit(operation).await,
        unit("REFUNDED", None, FUNDS, 0, PRICE)
    );
    shop.db.finish().await;
}

#[tokio::test]
async fn refund_is_requested_after_the_sale_of_services_ended() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let delivery = Delivery::new(shop.db.pool.clone(), kinds(&["ITEM"]));
    let operation = shop.buy(HIRELING).await;
    let entitlement = shop.entitlement(operation).await;
    let mut db = shop.db.pool.acquire().await.unwrap();
    assert_eq!(
        delivery.open_service_price_in(&mut db, entitlement).await,
        Ok(PRICE)
    );
    // The caller's rollback leaves no intent behind.
    let mut tx = shop.db.pool.begin().await.unwrap();
    delivery
        .request_service_refund_in(&mut tx, entitlement, ServiceReversal::Refund)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(shop.issued().await, ["DELIVER"]);
    delivery
        .request_service_refund(entitlement, ServiceReversal::Refund)
        .await
        .unwrap();
    assert_eq!(shop.issued().await, ["DELIVER", "REVOKE_UNCLAIMED"]);
    let applied = shop
        .receipt("receipt.blessing.committed.json", operation)
        .await;
    shop.delivery.receipt(&applied).await.unwrap();
    let item = shop.buy("item").await;
    for decided in [entitlement, shop.entitlement(item).await] {
        assert_eq!(
            delivery.open_service_price_in(&mut db, decided).await,
            refused(ServiceRefundRefusal::NotOpen)
        );
    }
    drop(db);
    shop.db.finish().await;
}

#[tokio::test]
async fn open_service_keeps_the_account_open() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let clear = async || {
        let mut tx = shop.db.pool.begin().await.unwrap();
        oteryn_identity::termination::game_closure::runtime::financial_obligations_clear(
            &mut tx,
            uuid(ACCOUNT).unwrap(),
        )
        .await
        .unwrap()
    };
    assert!(clear().await);
    for name in [
        "receipt.blessing.committed.json",
        "receipt.hireling.rejected-already-owned.json",
    ] {
        let operation = shop.buy(BLESSING).await;
        assert!(!clear().await);
        let raw = shop.receipt(name, operation).await;
        shop.delivery.receipt(&raw).await.unwrap();
        assert!(clear().await, "{name}");
    }
    shop.db.finish().await;
}

#[tokio::test]
async fn services_have_their_own_limit_per_account() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    // One pending item fills the shared capacity.
    let limits = Settings {
        max_pending_operations: 1,
        ..services()
    };
    let Some(shop) = Shop::open(limits).await else {
        return;
    };
    let mut open = Vec::new();
    for _ in 0..32 {
        open.push(shop.buy(BLESSING).await);
    }
    shop.buy("item").await;
    assert_eq!(
        shop.service.purchase(&shop.request("item")).await,
        Err(Error::Unavailable)
    );
    let paid = shop.unit(open[0]).await.available;
    assert_eq!(
        shop.result(&shop.request(BLESSING)).await,
        "OFFER_UNAVAILABLE"
    );
    assert_eq!(shop.unit(open[0]).await.available, paid);
    // Another account goes on.
    let other = Uuid::now_v7().to_string();
    shop.db.account(&other, "active").await;
    shop.db.fund(&other, PRICE).await;
    let raw = change(&shop.request(BLESSING), "account_id", text(&other));
    assert_eq!(shop.result(&raw).await, "ACCEPTED");
    // One decision makes room for one more.
    let raw = shop
        .receipt("receipt.blessing.committed.json", open[0])
        .await;
    shop.delivery.receipt(&raw).await.unwrap();
    shop.buy(BLESSING).await;
    assert_eq!(
        shop.result(&shop.request(BLESSING)).await,
        "OFFER_UNAVAILABLE"
    );
    shop.db.finish().await;
}

#[tokio::test]
async fn services_share_one_limit_over_all_accounts() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let limits = Settings {
        max_pending_services: 2,
        ..services()
    };
    let Some(shop) = Shop::open(limits).await else {
        return;
    };
    let open = shop.buy(BLESSING).await;
    let other = Uuid::now_v7().to_string();
    shop.db.account(&other, "active").await;
    shop.db.fund(&other, FUNDS).await;
    let raw = |offer| change(&shop.request(offer), "account_id", text(&other));
    assert_eq!(shop.result(&raw(BLESSING)).await, "ACCEPTED");
    let debits = "wallet_operations WHERE kind='store_purchase'";
    let paid = shop.db.count(debits).await;
    for refused in [shop.request(BLESSING), raw(HIRELING)] {
        assert_eq!(shop.result(&refused).await, "OFFER_UNAVAILABLE");
    }
    assert_eq!(shop.db.count(debits).await, paid);
    assert_eq!(shop.result(&raw("item")).await, "ACCEPTED");
    // One decision, whatever it is, makes room for one more of any account.
    let refused = shop
        .receipt("receipt.hireling.rejected-already-owned.json", open)
        .await;
    shop.delivery.receipt(&refused).await.unwrap();
    assert_eq!(shop.result(&raw(HIRELING)).await, "ACCEPTED");
    assert_eq!(
        shop.result(&shop.request(BLESSING)).await,
        "OFFER_UNAVAILABLE"
    );
    shop.db.finish().await;
}

#[tokio::test]
async fn prey_v2_and_service_prey_offers_stop_purchases_of_that_world() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(mut shop) = Shop::open(services()).await else {
        return;
    };
    let selling = |worlds: &[&str], base: Settings| Settings {
        prey_v2_worlds: worlds.iter().map(|&world| world.into()).collect(),
        ..base
    };
    let raw = shop.request(BLESSING);
    let accepted = shop.service.purchase(&raw).await.unwrap();
    let both = shop.db.service(selling(&[WORLD], services()));
    for raw in [
        &raw,
        &shop.request(BLESSING),
        &shop.request("item"),
        &shop.request(WILDCARDS),
    ] {
        assert_eq!(both.purchase(raw).await, Err(Error::Unavailable));
    }
    assert_eq!(shop.db.count("store_orders").await, 1);
    // Another world, no service kind, or no such offer on sale.
    for allowed in [
        selling(&[CHARACTER], services()),
        selling(&[WORLD], kinds(&["ITEM"])),
    ] {
        let service = shop.db.service(allowed);
        let answer = service.purchase(&shop.request("item")).await.unwrap();
        assert_eq!(string(&value(&answer), "result"), "ACCEPTED");
    }
    for grant in ["permanent-prey-slot", "store:prey-wildcards-5"] {
        let offer = service_offer("renamed", grant);
        shop.sell(&price_list(&[
            service_offer(BLESSING, BLESSING),
            offer.clone(),
        ]))
        .await;
        assert_eq!(
            both.purchase(&shop.request(BLESSING)).await,
            Err(Error::Unavailable)
        );
        let offer = offer.replace(r#""purchasable":true"#, r#""purchasable":false"#);
        shop.sell(&price_list(&[service_offer(BLESSING, BLESSING), offer]))
            .await;
        let answer = both.purchase(&shop.request(BLESSING)).await.unwrap();
        assert_eq!(string(&value(&answer), "result"), "ACCEPTED");
    }
    // The list size is another product.
    shop.sell(&price_list(&[service_offer(
        "store:prey-list",
        "prey-list-expansion",
    )]))
    .await;
    let answer = both
        .purchase(&shop.request("store:prey-list"))
        .await
        .unwrap();
    assert_eq!(string(&value(&answer), "result"), "ACCEPTED");
    assert_eq!(both.purchase(&raw).await.unwrap(), accepted);
    shop.db.finish().await;
}

#[tokio::test]
async fn orders_and_intents_keep_the_kind_they_were_sold_under() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(mut shop) = Shop::open(services()).await else {
        return;
    };
    let item = |key: &str, grant: &str| offer(key, grant, "ITEM", "oteryn.store.item_grant");
    let outdated = [
        item("store:charm", "charm-expansion"),
        item("store:slots", "prey-list-expansion"),
        item("store:slot", "permanent-prey-slot"),
        item(HIRELING, HIRELING),
        item("store:hireling:25438", "store:hireling:25438"),
        item(
            "store:blessings:all-regular-1",
            "store:blessings:all-regular-1",
        ),
        item(
            "store:blessings:all-regular-5",
            "store:blessings:all-regular-5",
        ),
        item(
            "store:blessings:twist-of-fate-5",
            "store:blessings:twist-of-fate-5",
        ),
        item("store:death-redemption", "store:death-redemption"),
        item("store:temple-teleport", "store:temple-teleport"),
        item(
            "store:permanent-weekly-task-expansion",
            "store:permanent-weekly-task-expansion",
        ),
        item(
            "store:instant-reward-access-30",
            "store:instant-reward-access-30",
        ),
        item("store:main-character-change", "store:main-character-change"),
        offer(
            BLESSING,
            "blessing",
            "COSMETIC",
            "oteryn.store.outfit_unlock",
        ),
    ];
    let mut list = outdated.to_vec();
    list.push(item("store:hireling:25440", "oteryn:item.tibia.i29432"));
    shop.sell(&price_list(&list)).await;
    let before = shop.db.service(kinds(&["ITEM"]));
    let (sold, cosmetic) = (shop.request("store:charm"), shop.request(BLESSING));
    let accepted = before.purchase(&sold).await.unwrap();
    let refused = before.purchase(&cosmetic).await.unwrap();
    assert_eq!(string(&value(&refused), "result"), "PURCHASE_DISABLED");
    let operation = uuid(string(
        &array(&value(&accepted), "units")[0],
        "delivery_operation_id",
    ))
    .unwrap();
    let intent = shop.intent(operation).await;

    // With services on sale the old kind of the same offers is gone.
    let paid = shop.unit(operation).await.available;
    for offer in &outdated {
        let key = string(&serde_json::from_str::<Value>(offer).unwrap(), "offer_key").to_owned();
        assert_eq!(
            shop.result(&shop.request(&key)).await,
            "OFFER_UNAVAILABLE",
            "{key}"
        );
    }
    assert_eq!(shop.unit(operation).await.available, paid);
    shop.buy("store:hireling:25440").await;
    let paid = paid - PRICE;
    let fresh = shop.request(BLESSING);

    shop.sell(&price_list(&[
        service_offer("store:charm", "charm-expansion"),
        service_offer(BLESSING, "blessing"),
    ]))
    .await;
    assert_eq!(shop.service.purchase(&sold).await.unwrap(), accepted);
    assert_eq!(shop.service.purchase(&cosmetic).await.unwrap(), refused);
    // A quote of the replaced catalogue is stale and costs nothing.
    assert_eq!(shop.result(&fresh).await, "STALE_QUOTE");
    assert_eq!(shop.unit(operation).await.available, paid);
    assert_eq!(shop.read("DELIVER", operation).await.unwrap(), intent);
    assert_eq!(string(&value(&intent), "unit_kind"), "ITEM");
    // The old unit is settled by the rules of its own kind.
    let raw = change(
        &shop
            .receipt("receipt.hireling.rejected-revoked.json", operation)
            .await,
        "product_id",
        text("oteryn.store.item_grant"),
    );
    let raw = change(&raw, "result_code", text("STORE_GRANT_UNKNOWN"));
    shop.delivery.receipt(&raw).await.unwrap();
    assert_eq!(
        shop.unit(operation).await,
        unit("MANUAL_REVIEW", None, paid, 0, 0)
    );
    shop.db.finish().await;
}

#[tokio::test]
async fn refused_service_returns_the_price_of_its_own_catalogue() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(mut shop) = Shop::open(services()).await else {
        return;
    };
    let sold_under = shop.revision.clone();
    let operation = shop.buy(HIRELING).await;
    shop.sell(&repriced()).await;
    assert_ne!(shop.revision, sold_under);
    // The newer price is in force and its order stays open next to the old one.
    let newer = shop.buy_at(HIRELING, NEW_PRICE).await;
    let paid = FUNDS - PRICE - NEW_PRICE;
    assert_eq!(
        shop.unit(operation).await,
        unit("DELIVERY_PENDING", None, paid, PRICE, 0)
    );
    assert_eq!(
        shop.unit(newer).await,
        unit("DELIVERY_PENDING", None, paid, NEW_PRICE, 0)
    );
    for (sold, revision) in [(operation, &sold_under), (newer, &shop.revision)] {
        let intent = value(&shop.intent(sold).await);
        assert_eq!(string(&intent, "catalog_revision"), revision);
    }

    let refused = shop
        .receipt("receipt.hireling.rejected-already-owned.json", operation)
        .await;
    shop.delivery.receipt(&refused).await.unwrap();
    let refunded = unit("REFUNDED", None, FUNDS - NEW_PRICE, 0, PRICE);
    assert_eq!(shop.unit(operation).await, refunded);
    let entries = shop.db.count("wallet_entries").await;
    shop.delivery.receipt(&refused).await.unwrap();
    assert_eq!(shop.unit(operation).await, refunded);
    assert_eq!(shop.db.count("wallet_entries").await, entries);
    assert_eq!(
        shop.db
            .count("wallet_operations WHERE kind='store_reversal'")
            .await,
        1
    );
    // The order of the newer catalogue is untouched.
    assert_eq!(
        shop.unit(newer).await,
        unit("DELIVERY_PENDING", None, FUNDS - NEW_PRICE, NEW_PRICE, 0)
    );
    shop.db.finish().await;
}

#[tokio::test]
async fn refund_request_works_after_a_catalogue_change() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(mut shop) = Shop::open(services()).await else {
        return;
    };
    let sold_under = shop.revision.clone();
    let operation = shop.buy(HIRELING).await;
    let entitlement = shop.entitlement(operation).await;
    let intent = shop.intent(operation).await;
    shop.sell(&repriced()).await;
    assert_ne!(shop.revision, sold_under);

    let mut db = shop.db.pool.acquire().await.unwrap();
    assert_eq!(
        shop.delivery
            .open_service_price_in(&mut db, entitlement)
            .await,
        Ok(PRICE)
    );
    drop(db);
    let revoke = shop
        .delivery
        .request_service_refund(entitlement, ServiceReversal::Refund)
        .await
        .unwrap();
    // The request names the sold delivery, whose intent keeps its own catalogue.
    let stored = shop.intent(revoke).await;
    let mut expected = value(&golden("intent.revoke-hireling.json"));
    for key in ["source_revision", "operation_id", "issued_at_source"] {
        set(&mut expected, key, value(&stored).get(key).unwrap().clone());
    }
    set(&mut expected, "delivery_operation_id", text(operation));
    set(&mut expected, "entitlement_id", text(entitlement));
    assert_eq!(stored, canonical::encode(&expected).unwrap());
    assert_eq!(shop.read("REVOKE_UNCLAIMED", revoke).await.unwrap(), stored);
    assert_eq!(shop.read("DELIVER", operation).await.unwrap(), intent);
    assert_eq!(string(&value(&intent), "catalog_revision"), sold_under);

    let revoked = shop
        .receipt("receipt.revoke-hireling.committed.json", revoke)
        .await;
    shop.delivery.receipt(&revoked).await.unwrap();
    assert_eq!(
        shop.unit(operation).await,
        unit("DELIVERY_PENDING", None, FUNDS - PRICE, PRICE, 0)
    );
    let refused = shop
        .receipt("receipt.hireling.rejected-revoked.json", operation)
        .await;
    shop.delivery.receipt(&refused).await.unwrap();
    assert_eq!(
        shop.unit(operation).await,
        unit("REFUNDED", None, FUNDS, 0, PRICE)
    );
    shop.db.finish().await;
}

#[tokio::test]
async fn inactive_catalogue_decision_replays_after_activation() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let request = shop.request(HIRELING);
    sqlx::query(
        "UPDATE store_active_catalog SET catalog_revision=NULL, activated_by=NULL WHERE id=1",
    )
    .execute(&shop.db.pool)
    .await
    .unwrap();
    let answer = shop.service.purchase(&request).await.unwrap();
    assert_eq!(string(&value(&answer), "result"), "STALE_QUOTE");
    CatalogStore::new(shop.db.pool.clone(), CatalogFlags { enabled: true })
        .activate(&shop.revision, uuid(ACCOUNT).unwrap(), &TestAccounts)
        .await
        .unwrap();
    assert_eq!(shop.service.purchase(&request).await.unwrap(), answer);
    assert_eq!(shop.db.count("store_orders").await, 0);
    assert_eq!(shop.db.count("wallet_operations").await, 1);
    shop.db.finish().await;
}

#[tokio::test]
async fn history_requires_a_matching_promotion() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let owner = uuid(ACCOUNT).unwrap();
    shop.db
        .wallet()
        .adjust(Uuid::now_v7(), owner, -1, owner, "bazaar-promotion")
        .await
        .unwrap();
    let page = shop
        .service
        .read(&read_request(true, ACCOUNT, "0", 32), true)
        .await
        .unwrap();
    assert_eq!(
        string(&array(&value(&page), "entries")[0], "kind"),
        "OPERATOR_ADJUSTMENT"
    );
    shop.db.finish().await;
}

#[tokio::test]
async fn imported_catalogue_sells_nothing_before_its_activation() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(mut shop) = Shop::open(services()).await else {
        return;
    };
    let store = CatalogStore::new(shop.db.pool.clone(), CatalogFlags { enabled: true });
    let actor = uuid(ACCOUNT).unwrap();
    let imported = store
        .import(&repriced(), actor, &TestAccounts)
        .await
        .unwrap();
    let active = std::mem::replace(&mut shop.revision, imported);
    assert_ne!(shop.revision, active);
    assert_eq!(store.active().await.unwrap().unwrap().revision(), active);

    let early = change(&shop.request(HIRELING), "unit_price", text(NEW_PRICE));
    let stale = shop.service.purchase(&early).await.unwrap();
    assert_eq!(string(&value(&stale), "result"), "STALE_QUOTE");
    store
        .activate(&shop.revision, actor, &TestAccounts)
        .await
        .unwrap();
    // The first answer is final: the activation does not turn it into a sale.
    assert_eq!(shop.service.purchase(&early).await.unwrap(), stale);
    let balance = shop.db.wallet().balance(actor).await.unwrap();
    assert_eq!(balance.available, FUNDS);
    // The only wallet operation is the test funding.
    for (table, rows) in [
        ("store_orders", 0),
        ("store_operations", 0),
        ("wallet_operations", 1),
    ] {
        assert_eq!(shop.db.count(table).await, rows, "{table}");
    }

    let answer = value(&shop.service.purchase(&unique(&early)).await.unwrap());
    assert_eq!(string(&answer, "result"), "ACCEPTED");
    let operation = uuid(string(&array(&answer, "units")[0], "delivery_operation_id")).unwrap();
    assert_eq!(
        shop.unit(operation).await,
        unit("DELIVERY_PENDING", None, FUNDS - NEW_PRICE, NEW_PRICE, 0)
    );
    assert_eq!(shop.db.count("store_orders").await, 1);
    shop.db.finish().await;
}

#[tokio::test]
async fn coin_maturity_refuses_services_for_good() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let service = Purchases::new_with_maturity(
        shop.db.pool.clone(),
        services(),
        shop.db.wallet(),
        TestAccounts,
        shop.db.premium(true),
        true,
    );
    let raw = shop.request(BLESSING);
    let answer = service.purchase(&raw).await.unwrap();
    assert_eq!(string(&value(&answer), "result"), "PURCHASE_DISABLED");
    // The answer is stored, and other kinds keep their own rule for this route.
    assert_eq!(service.purchase(&raw).await.unwrap(), answer);
    assert_eq!(shop.service.purchase(&raw).await.unwrap(), answer);
    assert_eq!(
        service.purchase(&shop.request("item")).await,
        Err(Error::Unavailable)
    );
    assert_eq!(shop.db.count("store_orders").await, 0);
    assert_eq!(shop.db.count("wallet_operations").await, 1);
    shop.db.finish().await;
}

#[tokio::test]
async fn coin_authorization_refuses_services_for_good() {
    if !oteryn_wallet::op_auth::enabled() {
        let name = concat!(
            module_path!(),
            "::coin_authorization_refuses_services_for_good"
        );
        let (_, name) = name.split_once("::").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env("OTERYN_COIN_OP_AUTH_ENABLED", "true")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("running 1 test"),
            "{stdout}"
        );
        return;
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let raw = shop.request(BLESSING);
    let answer = shop.service.purchase(&raw).await.unwrap();
    assert_eq!(string(&value(&answer), "result"), "PURCHASE_DISABLED");
    assert_eq!(shop.service.purchase(&raw).await.unwrap(), answer);
    assert_eq!(shop.db.count("store_orders").await, 0);
    assert_eq!(shop.db.count("wallet_operations").await, 1);
    shop.db.finish().await;
}

#[tokio::test]
async fn service_is_not_a_paid_purchase_for_referrals() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(mut shop) = Shop::open(services()).await else {
        return;
    };
    // The campaign counts purchases only on connections that carry the deployment flag.
    let options = sqlx::postgres::PgConnectOptions::clone(&shop.db.pool.connect_options());
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options.options([
            ("search_path", shop.db.schema.as_str()),
            ("oteryn.referrals_enabled", "true"),
        ]))
        .await
        .unwrap();
    std::mem::replace(&mut shop.db.pool, pool).close().await;
    shop.service = shop.db.service(services());
    let (buyer, inviter) = (uuid(ACCOUNT).unwrap(), Uuid::now_v7());
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
         VALUES($1,'inviter@example.test',now(),'x','active','en')",
    )
    .bind(inviter)
    .execute(&shop.db.pool)
    .await
    .unwrap();
    sqlx::raw_sql(
        "UPDATE accounts SET email_verified_at=now();
         UPDATE referral_campaign_settings SET enabled=true",
    )
    .execute(&shop.db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO referral_campaign_invitations(inviter_id,invitee_id,kind) VALUES($1,$2,'new')",
    )
    .bind(inviter)
    .bind(buyer)
    .execute(&shop.db.pool)
    .await
    .unwrap();
    for (offer, counted) in [(BLESSING, false), ("item", true)] {
        shop.buy(offer).await;
        let paid: bool = sqlx::query_scalar(
            "SELECT first_paid_at IS NOT NULL FROM referral_campaign_invitations WHERE invitee_id=$1",
        )
        .bind(buyer)
        .fetch_one(&shop.db.pool)
        .await
        .unwrap();
        assert_eq!(paid, counted, "{offer}");
    }
    shop.db.finish().await;
}

#[tokio::test]
async fn refunded_service_closes_its_open_refund_request() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let rejected = "receipt.hireling.rejected-revoked.json";
    let committed = "receipt.revoke-hireling.committed.json";
    let refunded = unit("REFUNDED", None, FUNDS, 0, PRICE);
    let mut restores = 7;
    for restored in [false, true] {
        for revoke_first in [false, true] {
            let operation = shop.buy(HIRELING).await;
            let entitlement = shop.entitlement(operation).await;
            let revoke = shop
                .delivery
                .request_service_refund(entitlement, ServiceReversal::Chargeback)
                .await
                .unwrap();
            let stored = value(&shop.intent(revoke).await);
            assert_eq!(string(&stored, "reversal_reason"), "CHARGEBACK");
            assert_eq!(shop.pending().await, [operation, revoke]);
            if restored {
                // The lost race is reopened with its delivery.
                let lost = shop
                    .receipt(
                        "receipt.revoke-hireling.rejected-already-applied.json",
                        revoke,
                    )
                    .await;
                let applied = shop
                    .receipt("receipt.blessing.committed.json", operation)
                    .await;
                for raw in [lost, applied] {
                    shop.delivery
                        .receipt(&generation(&raw, restores))
                        .await
                        .unwrap();
                }
                assert!(shop.pending().await.is_empty());
                assert_eq!(shop.restore(restores, restores + 1).await, 2);
                restores += 1;
                assert_eq!(shop.pending().await, [operation, revoke]);
                assert_eq!(shop.unresolved().await, 2);
            }
            let deliver = generation(&shop.receipt(rejected, operation).await, restores);
            let revoked = generation(&shop.receipt(committed, revoke).await, restores);
            if revoke_first {
                shop.delivery.receipt(&revoked).await.unwrap();
                assert_eq!(shop.pending().await, [operation]);
            }
            shop.delivery.receipt(&deliver).await.unwrap();
            assert_eq!(shop.unit(operation).await, refunded);
            assert!(shop.pending().await.is_empty());
            assert_eq!(shop.unresolved().await, 0);
            // A restore leaves the closed request closed, and a receipt that Game
            // already had for it is still accepted.
            assert_eq!(shop.restore(restores, restores + 1).await, 0);
            restores += 1;
            assert!(shop.pending().await.is_empty());
            assert_eq!(shop.unresolved().await, 0);
            if !revoke_first {
                shop.delivery
                    .receipt(&generation(&revoked, restores))
                    .await
                    .unwrap();
            }
            assert_eq!(shop.unit(operation).await, refunded);
            assert_eq!(
                shop.read("REVOKE_UNCLAIMED", revoke).await,
                Err(Error::Conflict)
            );
        }
    }
    shop.db.finish().await;
}

#[tokio::test]
async fn history_shows_the_refund_with_its_order() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let operation = shop.buy(HIRELING).await;
    let raw = shop
        .receipt("receipt.hireling.rejected-already-owned.json", operation)
        .await;
    shop.delivery.receipt(&raw).await.unwrap();
    let page = shop
        .service
        .read(&read_request(true, ACCOUNT, "0", 32), true)
        .await
        .unwrap();
    let page = value(&page);
    let entries = array(&page, "entries");
    let intent = value(&shop.intent(operation).await);
    assert_eq!(string(&entries[0], "kind"), "STORE_REVERSAL");
    assert_eq!(string(&entries[0], "available_delta"), PRICE.to_string());
    assert_eq!(string(&entries[1], "kind"), "STORE_PURCHASE");
    for entry in &entries[..2] {
        assert_eq!(entry.get("order_id"), intent.get("order_id"));
        assert_eq!(string(entry, "offer_key"), HIRELING);
        assert_eq!(entry.get("quantity"), Some(&number(1)));
    }
    shop.db.finish().await;
}

#[tokio::test]
async fn order_page_explains_a_refused_service() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let account = uuid(ACCOUNT).unwrap();
    let token = Uuid::now_v7().simple().to_string().repeat(2);
    sqlx::query("UPDATE accounts SET email_verified_at=now() WHERE id=$1")
        .bind(account)
        .execute(&shop.db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,
             idle_expires_at,absolute_expires_at,authorization_generation)
         VALUES($1,$2,$3,'test',now()+interval '30 minutes',now()+interval '1 day',
             (SELECT native_security_generation FROM accounts WHERE id=$3))",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(&token)
    .bind(account)
    .execute(&shop.db.pool)
    .await
    .unwrap();
    let page = async |lang: &str, order: &str| {
        let path = format!("/{lang}/account/store-orders/{order}");
        let chrome =
            oteryn_ui::Registry::default().chrome(lang, &path, oteryn_ui::Account::Anonymous);
        let request = Request::get(&path)
            .header(
                "cookie",
                format!("{}={token}", oteryn_web::session::COOKIE_NAME),
            )
            .body(Body::empty())
            .unwrap();
        let response = crate::web_orders::routes(shop.db.pool.clone())
            .layer(axum::Extension(chrome))
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    };
    let mut reasons = std::collections::BTreeSet::new();
    for code in array(&manifest("deliver_settlement"), "REFUNDED") {
        let Value::String(code) = code else {
            panic!("code")
        };
        let operation = shop.buy(NAME).await;
        let entitlement = shop.entitlement(operation).await;
        shop.delivery
            .request_service_refund(entitlement, ServiceReversal::Refund)
            .await
            .unwrap();
        let raw = shop
            .receipt(
                "receipt.name-change.rejected-target-ineligible.json",
                operation,
            )
            .await;
        let raw = change(&raw, "result_code", text(code));
        shop.delivery.receipt(&raw).await.unwrap();
        // The closed refund request does not show, not even one from a restore.
        sqlx::query("UPDATE store_operations SET state='REOPENED' WHERE operation_kind='REVOKE_UNCLAIMED' AND entitlement_id=$1")
            .bind(entitlement)
            .execute(&shop.db.pool)
            .await
            .unwrap();
        let key = match code.as_str() {
            "STORE_SERVICE_NAME_UNAVAILABLE" => "commerce-refused-name",
            "STORE_SERVICE_ALREADY_OWNED" => "commerce-refused-owned",
            "STORE_SERVICE_LIMIT_REACHED" => "commerce-refused-limit",
            "STORE_SERVICE_TARGET_INELIGIBLE" => "commerce-refused-target",
            "STORE_LINE_REVOKED" => "commerce-refused-revoked",
            _ => "commerce-refused-other",
        };
        let intent = value(&shop.intent(operation).await);
        let order = string(&intent, "order_id");
        for lang in ["en", "pl"] {
            let html = page(lang, order).await;
            for key in ["commerce-state-refunded", key, "commerce-refund-returned"] {
                assert!(html.contains(&oteryn_ui::text(lang, key)), "{lang} {key}");
            }
            assert!(!html.contains(&oteryn_ui::text(lang, "commerce-receipt-rejected")));
        }
        reasons.insert(oteryn_ui::text("pl", key));
        sqlx::query("UPDATE store_fulfilment_units SET refund_owed=1 WHERE entitlement_id=$1")
            .bind(entitlement)
            .execute(&shop.db.pool)
            .await
            .unwrap();
        for lang in ["en", "pl"] {
            let html = page(lang, order).await;
            assert!(html.contains(&oteryn_ui::text(lang, "commerce-refund-owed")));
            assert!(!html.contains(&oteryn_ui::text(lang, "commerce-refund-returned")));
        }
    }
    assert_eq!(reasons.len(), 6);
    shop.db.finish().await;
}

fn rename(character: Uuid) -> commands::Intent {
    commands::Intent {
        character_id: character,
        account_id: uuid(ACCOUNT).unwrap(),
        expected_character_revision: 1,
        action: commands::Action::Rename {
            requested_name: "Store Race".into(),
        },
    }
}
async fn issue(pool: &PgPool, character: Uuid) -> Result<(), oteryn_characters::commands::Error> {
    let mut tx = pool.begin().await.unwrap();
    let key = format!("service-test:{}", Uuid::now_v7());
    commands::enqueue_in(&mut tx, Uuid::now_v7(), &key, &rename(character)).await?;
    tx.commit().await.unwrap();
    Ok(())
}

#[tokio::test]
async fn portal_command_and_store_change_exclude_each_other() {
    use oteryn_characters::commands::Error as CommandError;
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    let character = uuid(CHARACTER).unwrap();
    for offer in [NAME, SEX] {
        let operation = shop.buy(offer).await;
        assert!(matches!(
            issue(&shop.db.pool, character).await,
            Err(CommandError::Conflict)
        ));
        // Another character is free, and so is this one after the decision.
        issue(&shop.db.pool, Uuid::now_v7()).await.unwrap();
        let raw = shop
            .receipt("receipt.blessing.committed.json", operation)
            .await;
        shop.delivery.receipt(&raw).await.unwrap();
    }
    shop.buy(BLESSING).await;
    issue(&shop.db.pool, character).await.unwrap();
    let paid = shop.unit(shop.buy(BLESSING).await).await.available;
    let refused = async |shop: &Shop| {
        for offer in [NAME, SEX] {
            assert_eq!(shop.result(&shop.request(offer)).await, "OFFER_UNAVAILABLE");
        }
    };
    refused(&shop).await;
    let other = change(&shop.request(NAME), "character_id", text(Uuid::now_v7()));
    assert_eq!(shop.result(&other).await, "ACCEPTED");
    let settle = "UPDATE character_commands SET state='TERMINAL',receipt_json='{}'
                  WHERE state='PENDING'";
    // The portal sex change counts like the rename.
    sqlx::query("UPDATE character_commands SET command='ChangeCharacterSex' WHERE state='PENDING'")
        .execute(&shop.db.pool)
        .await
        .unwrap();
    refused(&shop).await;
    sqlx::raw_sql("ALTER TABLE character_commands DISABLE TRIGGER USER")
        .execute(&shop.db.pool)
        .await
        .unwrap();
    sqlx::query(settle).execute(&shop.db.pool).await.unwrap();
    assert_eq!(
        shop.unit(shop.buy(SEX).await).await.available,
        paid - 2 * PRICE
    );
    shop.db.finish().await;
}

#[tokio::test]
async fn portal_command_and_store_change_race_to_one_winner() {
    use oteryn_characters::commands::Error as CommandError;
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open(services()).await else {
        return;
    };
    for store_first in [true, false] {
        let character = Uuid::now_v7();
        let raw = change(&shop.request(NAME), "character_id", text(character));
        let orders = shop.db.count("store_orders").await;
        let mut gate = shop.db.pool.begin().await.unwrap();
        let holder = backend(&mut gate).await;
        sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
            .execute(&mut *gate)
            .await
            .unwrap();
        let buy = || {
            let (service, raw) = (shop.db.service(services()), raw.clone());
            tokio::spawn(async move { service.purchase(&raw).await })
        };
        let command = || {
            let pool = shop.db.pool.clone();
            tokio::spawn(async move { issue(&pool, character).await })
        };
        let (bought, issued);
        if store_first {
            bought = buy();
            blocked_by(&shop.db.pool, holder, 1).await;
            issued = command();
        } else {
            issued = command();
            blocked_by(&shop.db.pool, holder, 1).await;
            bought = buy();
        }
        blocked_by(&shop.db.pool, holder, 2).await;
        gate.commit().await.unwrap();
        let answer = value(&bought.await.unwrap().unwrap());
        let issued = issued.await.unwrap();
        if store_first {
            assert_eq!(string(&answer, "result"), "ACCEPTED");
            assert!(matches!(issued, Err(CommandError::Conflict)));
        } else {
            assert_eq!(string(&answer, "result"), "OFFER_UNAVAILABLE");
            issued.unwrap();
        }
        let sold = shop.db.count("store_orders").await - orders;
        assert_eq!(sold, i64::from(store_first));
    }
    shop.db.finish().await;
}

#[test]
fn pinned_game_price_list_holds_the_services_of_the_amendment() {
    assert_eq!(
        hex::encode(Sha256::digest(PINNED)),
        "cbfd0d170762606f233149cc296c2492e89e9a1449366f79267103fe5dd879fb"
    );
    let catalog = Catalog::parse(PINNED).unwrap();
    assert_eq!(catalog.canonical_bytes(), PINNED);
    assert_eq!(catalog.revision(), hex::encode(Sha256::digest(PINNED)));
    let mut found = BTreeMap::new();
    for offer in catalog.offers() {
        let key = offer.offer_key.as_str();
        assert!(offer.has_supported_grants(), "{key}");
        // No offer of section 1 is left under its old kind.
        assert!(!offer.is_outdated_service(), "{key}");
        if !offer.is_service() {
            continue;
        }
        let (group, _) = GROUPS
            .iter()
            .find(|(prefix, _)| key.starts_with(prefix))
            .unwrap_or_else(|| panic!("{key} is not in section 1"));
        *found.entry(*group).or_insert(0) += 1;
        let grant = offer.units[0].grant_key.as_str();
        match *group {
            "store:blessing:" => {
                assert!(
                    grant.starts_with("store-blessing:oteryn:blessing."),
                    "{key}"
                );
            }
            "store:permanent-prey-slot" => assert_eq!(grant, "permanent-prey-slot"),
            "store:charm-expansion" => assert_eq!(grant, "charm-expansion"),
            _ => assert_eq!(grant, key),
        }
    }
    assert_eq!(found, BTreeMap::from(GROUPS));
}

/// Key and price of the first offer of the list that `wanted` picks.
fn first_offer(catalog: &Catalog, wanted: impl Fn(&Offer) -> bool) -> (String, i64) {
    let offer = catalog.offers().iter().find(|offer| wanted(offer)).unwrap();
    (offer.offer_key.clone(), offer.unit_price.parse().unwrap())
}

#[tokio::test]
async fn pinned_game_price_list_sells_each_service_group() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let settings = kinds(&["ITEM", "COSMETIC", "SERVICE"]);
    let Some(mut shop) = Shop::open(settings).await else {
        return;
    };
    let catalog = Catalog::parse(PINNED).unwrap();
    let store = CatalogStore::new(shop.db.pool.clone(), CatalogFlags { enabled: true });
    let actor = uuid(ACCOUNT).unwrap();
    // Neither an imported revision that is not active nor an unknown one sells.
    shop.revision = store.import(PINNED, actor, &TestAccounts).await.unwrap();
    assert_eq!(shop.revision, catalog.revision());
    let (key, price) = first_offer(&catalog, |offer| offer.is_service());
    let early = change(&shop.request(&key), "unit_price", text(price));
    let unknown = change(&unique(&early), "catalog_revision", text("0".repeat(64)));
    for request in [&early, &unknown] {
        assert_eq!(shop.result(request).await, "STALE_QUOTE");
    }
    assert_eq!(shop.db.count("store_orders").await, 0);
    assert_eq!(shop.db.count("wallet_operations").await, 1);

    shop.sell(PINNED).await;
    let mut paid = 0;
    for (group, _) in GROUPS {
        let (key, price) = first_offer(&catalog, |offer| {
            offer.is_service() && offer.offer_key.starts_with(group)
        });
        let request = change(&shop.request(&key), "unit_price", text(price));
        let bytes = shop.service.purchase(&request).await.unwrap();
        let answer = value(&bytes);
        assert_eq!(string(&answer, "result"), "ACCEPTED", "{key}");
        // A retry gets the stored answer and pays nothing more.
        assert_eq!(shop.service.purchase(&request).await.unwrap(), bytes);
        let operation = uuid(string(&array(&answer, "units")[0], "delivery_operation_id")).unwrap();
        let intent = value(&shop.intent(operation).await);
        assert_eq!(string(&intent, "unit_kind"), "SERVICE", "{key}");
        assert_eq!(string(&intent, "offer_key"), key);
        assert_eq!(string(&intent, "catalog_revision"), shop.revision);
        paid += price;
    }
    for product in ["oteryn.store.outfit_unlock", "oteryn.store.mount_unlock"] {
        let (key, price) = first_offer(&catalog, |offer| {
            offer
                .units
                .iter()
                .any(|unit| unit.unit_kind == "COSMETIC" && unit.product_id == product)
        });
        let request = change(&shop.request(&key), "unit_price", text(price));
        assert_eq!(shop.result(&request).await, "PURCHASE_DISABLED", "{key}");
    }
    let balance = shop.db.wallet().balance(actor).await.unwrap();
    assert_eq!(balance.available, FUNDS - paid);
    assert_eq!(
        shop.db.count("store_orders").await,
        i64::try_from(GROUPS.len()).unwrap()
    );
    shop.db.finish().await;
}
