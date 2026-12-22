//! Store service refunds from the staff panel: service amendment 2026-12-22, §5.
use super::*;
use oteryn_store::{
    catalog::{self, CatalogAccess},
    delivery::{Delivery, ServiceRefundRefusal},
    purchase::{self, Settings},
};
use oteryn_wallet::MAX_BALANCE;

const OFFER: &str = "store:hireling:1001";
const PRICE: i64 = 250;
const FUNDS: i64 = 1_000;
const REJECTED: &str = "receipt.hireling.rejected-already-owned.json";
// What staff read about a refused step, in English and Polish.
const NOTHING_OWED: [&str; 2] = [
    "Nothing is owed for this unit",
    "Za tę pozycję nic się nie należy",
];
const CLOSED: [&str; 2] = [
    "account cannot take the coins because it is closed",
    "Konto gracza jest zamknięte",
];
const FULL: [&str; 2] = [
    "balance has no room for the coins",
    "nie ma miejsca na te coiny",
];

/// The Game exchange is on, but services are no longer for sale.
pub(super) fn settings() -> Settings {
    Settings {
        purchase_enabled: true,
        delivery_enabled: true,
        environment: "testing".into(),
        source_authority: "oteryn-game/store-consumer".into(),
        peer_identity: "store-test-peer".into(),
        enabled_unit_kinds: vec!["ITEM".into()],
        ..Settings::default()
    }
}

struct Importer;
impl CatalogAccess for Importer {
    async fn account_state(
        &self,
        _: Uuid,
        _: &mut PgConnection,
    ) -> Result<catalog::AccountState, catalog::Error> {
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

/// The canonical bytes of a contract fixture with some of its values replaced.
fn fixture(name: &str, fields: &[(&str, String)]) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../docs/contracts/fixtures/store-service-v1")
        .join(name);
    let raw = std::fs::read(path).unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    let message = serde_json::from_slice(&raw).unwrap();
    let bytes = oteryn_internal_api::canonical::encode(&message).unwrap();
    let mut text = String::from_utf8(bytes).unwrap();
    for (field, value) in fields {
        text = text.replace(parsed[*field].as_str().unwrap(), value);
    }
    text.into_bytes()
}

struct Shop {
    h: Harness,
    revision: String,
    purchases: purchase::DatabasePurchases,
    delivery: Delivery,
}
#[derive(Clone, Copy)]
struct Sold {
    unit: Uuid,
    operation: Uuid,
}
impl Shop {
    async fn open() -> Option<Self> {
        let h = Harness::new().await?;
        let store =
            catalog::CatalogStore::new(h.pool.clone(), catalog::CatalogFlags { enabled: true });
        let list = format!(
            r#"{{"contract_version":1,"offers":[{{"offer_key":"{OFFER}","currency":"COINS","unit_price":"{PRICE}","max_quantity":1,"purchasable":true,"units":[{{"product_id":"oteryn.store.character_service","product_version":"1","unit_kind":"SERVICE","grant_key":"{OFFER}","grant_revision":"1","quantity":1}}]}}]}}"#
        );
        let revision = store
            .import(list.as_bytes(), h.actor, &Importer)
            .await
            .unwrap();
        store.activate(&revision, h.actor, &Importer).await.unwrap();
        let sale = Settings {
            enabled_unit_kinds: vec!["SERVICE".into()],
            ..settings()
        };
        let shop = Self {
            purchases: purchase::database(h.pool.clone(), sale, false),
            delivery: Delivery::new(h.pool.clone(), settings()),
            revision,
            h,
        };
        shop.adjust(FUNDS).await;
        Some(shop)
    }
    async fn adjust(&self, coins: i64) {
        self.h
            .effects()
            .wallet
            .adjust(
                Uuid::now_v7(),
                self.h.target,
                coins,
                self.h.actor,
                "Fixture funds",
            )
            .await
            .unwrap();
    }
    async fn sell(&self) -> Sold {
        let request = fixture(
            "purchase-request.name-change.json",
            &[
                ("purchase_request_id", Uuid::now_v7().to_string()),
                ("account_id", self.h.target.to_string()),
                ("catalog_revision", self.revision.clone()),
                ("offer_key", OFFER.into()),
            ],
        );
        let answer = self.purchases.purchase(&request).await.unwrap();
        let answer: serde_json::Value = serde_json::from_slice(&answer).unwrap();
        assert_eq!(answer["result"], "ACCEPTED");
        let sold = &answer["units"][0];
        let id = |field: &str| -> Uuid { sold[field].as_str().unwrap().parse().unwrap() };
        Sold {
            unit: id("entitlement_id"),
            operation: id("delivery_operation_id"),
        }
    }
    /// Game refuses this delivery.
    async fn receipt(&self, sold: Sold) -> Vec<u8> {
        let intent: Vec<u8> =
            sqlx::query_scalar("SELECT intent_bytes FROM store_operations WHERE operation_id=$1")
                .bind(sold.operation)
                .fetch_one(&self.h.pool)
                .await
                .unwrap();
        fixture(
            REJECTED,
            &[
                ("operation_id", sold.operation.to_string()),
                ("entitlement_id", sold.unit.to_string()),
                ("account_id", self.h.target.to_string()),
                ("binding_digest", hex::encode(Sha256::digest(&intent))),
            ],
        )
    }
    async fn status(&self, status: &str) {
        sqlx::query("UPDATE accounts SET status=$2 WHERE id=$1")
            .bind(self.h.target)
            .bind(status)
            .execute(&self.h.pool)
            .await
            .unwrap();
    }
    async fn balance(&self) -> i64 {
        let wallet = self.h.effects().wallet;
        wallet.balance(self.h.target).await.unwrap().available
    }
    /// The refund requests to Game and the coins paid back for one unit.
    async fn asked_and_paid(&self, sold: Sold) -> (i64, i64) {
        sqlx::query_as(
            "SELECT (SELECT count(*) FROM store_operations
                     WHERE entitlement_id=$1 AND operation_kind='REVOKE_UNCLAIMED'),
                    (SELECT COALESCE(sum(amount),0)::bigint FROM wallet_operations
                     WHERE id=$1 AND kind='store_reversal')",
        )
        .bind(sold.unit)
        .fetch_one(&self.h.pool)
        .await
        .unwrap()
    }
    async fn audits(&self, request: Uuid, action: &str, command: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM audit_log
             WHERE request_id=$1 AND action=$2 AND after->>'command'=$3",
        )
        .bind(request)
        .bind(action)
        .bind(command)
        .fetch_one(&self.h.pool)
        .await
        .unwrap()
    }
    async fn staff(&self, account: Uuid) -> Staff {
        let app = commerce_app(&self.h, account, self.h.effects(), flags());
        let (cookie, csrf) = login(app.clone()).await;
        Staff { app, cookie, csrf }
    }
}

struct Staff {
    app: axum::Router,
    cookie: String,
    csrf: String,
}
impl Staff {
    async fn post(&self, path: &str, lang: &str, fields: String) -> (StatusCode, String) {
        let form = format!("_csrf={}&{fields}", self.csrf);
        let response = self
            .app
            .clone()
            .oneshot(localized_post(
                &format!("/admin/commerce/{path}"),
                &self.cookie,
                lang,
                form,
            ))
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 200_000).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }
    async fn propose(
        &self,
        path: &str,
        lang: &str,
        unit: Uuid,
        request: Uuid,
    ) -> (StatusCode, String) {
        let fields = format!("target={unit}&request_id={request}&reason=refund_requested");
        self.post(path, lang, fields).await
    }
    async fn approve(&self, lang: &str, request: Uuid) -> (StatusCode, String) {
        let path = format!("approvals/{request}");
        self.post(&path, lang, "reason=refund_verified".into())
            .await
    }
    async fn page(&self, id: Uuid, lang: &str) -> String {
        let path = format!("/admin/commerce/operation-status?source=store&id={id}");
        localized_page(&self.app, &path, &self.cookie, lang).await
    }
}

#[test]
fn service_refunds_need_the_panel_payments_and_wallet() {
    for command in [Command::RequestServiceRefund, Command::PayServiceRefund] {
        assert_eq!(command.permission(), rbac::Permission::ReconcilePayments);
        assert!(command.approval());
        // The refunds flag is about payment providers.
        let refunds_off = Flags {
            refunds: false,
            premium: false,
            ..flags()
        };
        assert!(command.validate(refunds_off).is_ok());
        for off in [
            Flags {
                enabled: false,
                ..flags()
            },
            Flags {
                payments: false,
                ..flags()
            },
            Flags {
                wallet: false,
                ..flags()
            },
        ] {
            assert!(matches!(command.validate(off), Err(Error::Disabled)));
        }
    }
}

#[tokio::test]
async fn postgres_staff_ask_game_for_a_service_refund() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open().await else {
        return;
    };
    let sold = shop.sell().await;
    let staff = shop.staff(shop.h.actor).await;
    let approver = shop.staff(shop.h.second).await;
    let form = "action=\"/admin/commerce/service-refund\"";
    for (lang, title, note) in [
        (
            "en",
            "Ask Game to refund this service",
            "This moves no coins. Game decides the result",
        ),
        (
            "pl",
            "Poproś grę o zwrot za tę usługę",
            "Ta operacja nie przenosi coinów. O wyniku decyduje gra",
        ),
    ] {
        // The unit and its delivery operation open the same record.
        for id in [sold.unit, sold.operation] {
            let html = staff.page(id, lang).await;
            for text in [
                form,
                title,
                note,
                &format!(": {PRICE}</p>"),
                &format!("name=\"target\" value=\"{}\"", sold.unit),
            ] {
                assert!(html.contains(text), "{lang}: {text}");
            }
            assert!(!html.contains("service-refund-payout"));
        }
    }

    let request = Uuid::now_v7();
    for _ in 0..2 {
        let (status, _) = staff
            .propose("service-refund", "en", sold.unit, request)
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }
    assert_eq!(shop.h.count("commerce_operations").await, 1);
    let audits = shop.audits(request, "commerce.requested", "request_service_refund");
    assert_eq!(audits.await, 1);
    for (lang, title, waiting) in [
        (
            "en",
            "Ask Game to refund this service: 250",
            "already waiting for approval",
        ),
        (
            "pl",
            "Poproś grę o zwrot za tę usługę: 250",
            "czeka już na zatwierdzenie",
        ),
    ] {
        let html = staff.page(sold.unit, lang).await;
        assert!(html.contains(waiting) && !html.contains(form), "{lang}");
        let queue = localized_page(&approver.app, "/admin/commerce", &approver.cookie, lang).await;
        assert!(queue.contains(title), "{lang}");
        assert!(queue.contains(&format!("/admin/commerce/approvals/{request}")));
        assert!(queue.contains(&sold.unit.to_string()));
    }

    // The requester cannot approve.
    let (status, _) = staff.approve("en", request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(shop.asked_and_paid(sold).await, (0, 0));
    for _ in 0..2 {
        let (status, _) = approver.approve("en", request).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(shop.asked_and_paid(sold).await, (1, 0));
    }
    let audits = shop.audits(request, "commerce.approved", "request_service_refund");
    assert_eq!(audits.await, 1);
    assert_eq!(shop.balance().await, FUNDS - PRICE);
    for (lang, asked) in [
        ("en", "The result comes from Game"),
        ("pl", "Wynik przyjdzie z gry"),
    ] {
        let html = staff.page(sold.unit, lang).await;
        assert!(html.contains(asked) && !html.contains(form), "{lang}");
    }

    // A new request for the same unit finds the first intent.
    let again = Uuid::now_v7();
    let (status, _) = staff
        .propose("service-refund", "en", sold.unit, again)
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(approver.approve("en", again).await.0, StatusCode::SEE_OTHER);
    assert_eq!(shop.asked_and_paid(sold).await, (1, 0));

    // The receipt of Game returns the coins, and ends further requests.
    let receipt = shop.receipt(sold).await;
    shop.delivery.receipt(&receipt).await.unwrap();
    assert_eq!(shop.asked_and_paid(sold).await, (1, PRICE));
    let decided = shop.h.count("commerce_operations").await;
    for (lang, text) in [
        ("en", "Game has already decided the unit"),
        ("pl", "Gra już rozstrzygnęła tę pozycję"),
    ] {
        assert!(!staff.page(sold.unit, lang).await.contains(form));
        let (status, html) = staff
            .propose("service-refund", lang, sold.unit, Uuid::now_v7())
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(html.contains(text), "{lang}");
    }
    assert_eq!(shop.h.count("commerce_operations").await, decided);
    assert_eq!(shop.balance().await, FUNDS);
    shop.h.close().await;
}

#[tokio::test]
async fn postgres_owed_service_refund_is_paid_once() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open().await else {
        return;
    };
    let staff = shop.staff(shop.h.actor).await;
    let approver = shop.staff(shop.h.second).await;
    let sold = shop.sell().await;
    let path = "service-refund-payout";
    // Nothing is owed while Game has not answered.
    for (lang, text) in ["en", "pl"].into_iter().zip(NOTHING_OWED) {
        let (status, html) = staff.propose(path, lang, sold.unit, Uuid::now_v7()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(html.contains(text), "{lang}");
    }

    let receipt = shop.receipt(sold).await;
    shop.status("closed").await;
    shop.delivery.receipt(&receipt).await.unwrap();
    for (lang, text) in ["en", "pl"].into_iter().zip(CLOSED) {
        let (status, html) = staff.propose(path, lang, sold.unit, Uuid::now_v7()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(html.contains(text), "{lang}");
    }
    assert_eq!(shop.h.count("commerce_operations").await, 0);

    shop.status("active").await;
    for (lang, title, note, limit) in [
        (
            "en",
            "Pay out the owed refund",
            "The recorded amount goes to the player",
            "except coins from a purchase whose payment was reversed",
        ),
        (
            "pl",
            "Wypłać należny zwrot",
            "Zapisana kwota trafi na saldo coinów gracza jeden raz",
            "bez coinów z zakupu, którego płatność cofnięto",
        ),
    ] {
        let html = staff.page(sold.unit, lang).await;
        for text in [
            "action=\"/admin/commerce/service-refund-payout\"",
            title,
            note,
            limit,
            &format!(": {PRICE}</p>"),
        ] {
            assert!(html.contains(text), "{lang}: {text}");
        }
    }
    let (request, spare) = (Uuid::now_v7(), Uuid::now_v7());
    for id in [request, request, spare] {
        let (status, _) = staff.propose(path, "en", sold.unit, id).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }
    assert_eq!(shop.h.count("commerce_operations").await, 2);
    let (status, _) = staff.approve("en", request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The account is checked again when the payout is approved.
    shop.status("closed").await;
    let (status, html) = approver.approve("en", request).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(html.contains(CLOSED[0]));
    shop.status("active").await;
    shop.adjust(MAX_BALANCE - (FUNDS - PRICE)).await;
    for (lang, text) in ["en", "pl"].into_iter().zip(FULL) {
        let (status, html) = approver.approve(lang, request).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(html.contains(text), "{lang}");
    }
    assert_eq!(shop.asked_and_paid(sold).await, (0, 0));

    shop.adjust(-FUNDS).await;
    for _ in 0..2 {
        let (status, _) = approver.approve("en", request).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(shop.asked_and_paid(sold).await, (0, PRICE));
        assert_eq!(shop.balance().await, MAX_BALANCE - FUNDS + PRICE);
    }
    let audits = shop.audits(request, "commerce.approved", "pay_service_refund");
    assert_eq!(audits.await, 1);
    let owed: Option<i64> = sqlx::query_scalar(
        "SELECT refund_owed FROM store_fulfilment_units WHERE entitlement_id=$1",
    )
    .bind(sold.unit)
    .fetch_one(&shop.h.pool)
    .await
    .unwrap();
    assert_eq!(owed, None);

    // Neither the other proposal, nor a new one, nor the receipt pays again.
    let nothing = NOTHING_OWED[0];
    let (status, html) = approver.approve("en", spare).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(html.contains(nothing));
    let (status, html) = staff.propose(path, "en", sold.unit, Uuid::now_v7()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(html.contains(nothing));
    shop.delivery.receipt(&receipt).await.unwrap();
    assert_eq!(shop.asked_and_paid(sold).await, (0, PRICE));
    let cancel = format!("cancellations/{spare}");
    let (status, _) = approver
        .post(&cancel, "en", "reason=refund_withdrawn".into())
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let audits = shop.audits(spare, "commerce.cancelled", "pay_service_refund");
    assert_eq!(audits.await, 1);
    assert!(!staff.page(sold.unit, "en").await.contains(path));
    shop.h.close().await;
}

#[tokio::test]
async fn postgres_payout_records_the_credit_next_to_the_amount_owed() {
    const BOUGHT: i64 = 100;
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open().await else {
        return;
    };
    let h = &shop.h;
    // A coin purchase pays for a part of the service.
    let bought = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
         VALUES($1,$2,'test',$1::uuid::text,499,'EUR','succeeded')",
    )
    .bind(bought)
    .bind(h.target)
    .execute(&h.pool)
    .await
    .unwrap();
    h.effects()
        .wallet
        .adjust(bought, h.target, BOUGHT, h.actor, "Fixture purchase")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO wallet_purchase_lots(purchase_id,account_id,credit_operation_id,provider,
             capture_id,method_code,sandbox,purchased_at,matures_at,hold_days,policy_revision,
             credited,remaining)
         VALUES($1,$2,$1,'test',$1::uuid::text,'test:sandbox',true,now(),now(),0,'fixture',$3,$3)",
    )
    .bind(bought)
    .bind(h.target)
    .bind(BOUGHT)
    .execute(&h.pool)
    .await
    .unwrap();
    let staff = shop.staff(h.actor).await;
    let approver = shop.staff(h.second).await;
    // One service uses the bought coins; the other is paid from the rest.
    for credited in [PRICE - BOUGHT, PRICE] {
        let sold = shop.sell().await;
        let receipt = shop.receipt(sold).await;
        shop.status("closed").await;
        shop.delivery.receipt(&receipt).await.unwrap();
        shop.status("active").await;
        sqlx::query("UPDATE payment_intents SET state='chargeback' WHERE id=$1")
            .bind(bought)
            .execute(&h.pool)
            .await
            .unwrap();
        let before = shop.balance().await;
        let request = Uuid::now_v7();
        let (status, _) = staff
            .propose("service-refund-payout", "en", sold.unit, request)
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let (status, _) = approver.approve("en", request).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(shop.balance().await, before + credited);
        let (result, audit): (serde_json::Value, serde_json::Value) = sqlx::query_as(
            "SELECT c.result,a.after->'result' FROM commerce_operations c
             JOIN audit_log a ON a.request_id=c.id AND a.action='commerce.approved'
             WHERE c.id=$1",
        )
        .bind(request)
        .fetch_one(&h.pool)
        .await
        .unwrap();
        let expected = serde_json::json!({
            "operation": sold.unit, "coins": PRICE, "credited": credited,
        });
        assert_eq!(result, expected);
        assert_eq!(audit, expected);
    }
    shop.h.close().await;
}

/// Wait until `count` sessions queue behind the given backend, directly or
/// behind one that waits for it.
async fn queued(pool: &PgPool, holder: i32, count: i64) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "WITH blocked AS MATERIALIZED (
                     SELECT pid,pg_blocking_pids(pid) AS blockers FROM pg_stat_activity
                 ), first AS (SELECT pid FROM blocked WHERE $1=ANY(blockers))
                 SELECT count(*) FROM blocked
                 WHERE $1=ANY(blockers) OR blockers && ARRAY(SELECT pid FROM first)",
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

#[tokio::test]
async fn postgres_service_refund_and_receipt_race_returns_the_coins_once() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open().await else {
        return;
    };
    let staff = context(&shop.h.pool, shop.h.actor).await;
    let second = context(&shop.h.pool, shop.h.second).await;
    for receipt_first in [true, false] {
        let sold = shop.sell().await;
        let id = shop
            .h
            .service()
            .submit(staff, request(sold.unit, Command::RequestServiceRefund))
            .await
            .unwrap()
            .id;
        let receipt = shop.receipt(sold).await;
        // Both sides decide under this lock.
        let mut gate = shop.h.pool.begin().await.unwrap();
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *gate)
            .await
            .unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(29,1)")
            .execute(&mut *gate)
            .await
            .unwrap();
        let game = || {
            let (delivery, receipt) = (shop.delivery.clone(), receipt.clone());
            tokio::spawn(async move { delivery.receipt(&receipt).await })
        };
        let approval = || {
            let service = shop.h.service();
            tokio::spawn(async move { service.approve(second, id).await })
        };
        let (game, approval) = if receipt_first {
            let game = game();
            queued(&shop.h.pool, holder, 1).await;
            (game, approval())
        } else {
            let approval = approval();
            queued(&shop.h.pool, holder, 1).await;
            (game(), approval)
        };
        queued(&shop.h.pool, holder, 2).await;
        gate.commit().await.unwrap();
        game.await.unwrap().unwrap();
        let approved = approval.await.unwrap();
        if receipt_first {
            assert!(matches!(
                approved,
                Err(Error::ServiceRefund(ServiceRefundRefusal::NotOpen))
            ));
        } else {
            assert!(!approved.unwrap().pending);
        }
        let asked = i64::from(!receipt_first);
        assert_eq!(shop.asked_and_paid(sold).await, (asked, PRICE));
        assert_eq!(shop.balance().await, FUNDS);
    }
    shop.h.close().await;
}

#[tokio::test]
async fn postgres_service_refunds_deny_the_wrong_staff_and_a_closed_exchange() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(shop) = Shop::open().await else {
        return;
    };
    let sold = shop.sell().await;
    let h = &shop.h;
    let actor = context(&h.pool, h.actor).await;
    let ask = request(sold.unit, Command::RequestServiceRefund);
    let page = format!(
        "/admin/commerce/operation-status?source=store&id={}",
        sold.unit
    );
    assert!(
        h.service()
            .submit(actor, ask.clone())
            .await
            .unwrap()
            .pending
    );
    assert!(matches!(
        h.service()
            .submit(
                actor,
                request(Uuid::now_v7(), Command::RequestServiceRefund)
            )
            .await,
        Err(Error::Invalid)
    ));

    // Outside its environments the exchange cannot carry a refund.
    let closed = || {
        let mut effects = h.effects();
        effects.store = Delivery::new(
            h.pool.clone(),
            Settings {
                environment: "production".into(),
                ..settings()
            },
        );
        effects
    };
    let service = Commerce::new(h.pool.clone(), Authority(h.pool.clone()), closed(), flags());
    let second = context(&h.pool, h.second).await;
    assert!(matches!(
        service.approve(second, ask.request_id).await,
        Err(Error::Unavailable)
    ));
    for command in [Command::RequestServiceRefund, Command::PayServiceRefund] {
        assert!(matches!(
            service.submit(actor, request(sold.unit, command)).await,
            Err(Error::Disabled)
        ));
    }
    let app = commerce_app(h, h.actor, closed(), flags());
    let html = commerce_get(&app, &page, StatusCode::OK).await;
    assert!(html.contains(&sold.unit.to_string()));
    assert!(!html.contains("service-refund-title"));

    // The queue says why the waiting request cannot be approved. It can be cancelled.
    let spare = request(sold.unit, Command::RequestServiceRefund);
    h.service().submit(actor, spare.clone()).await.unwrap();
    let approve = format!("action=\"/admin/commerce/approvals/{}\"", spare.request_id);
    let cancel = format!("/admin/commerce/cancellations/{}", spare.request_id);
    let button =
        |label: &str| format!("<button class=\"op-button\" type=\"submit\">{label}</button>");
    let app = commerce_app(h, h.second, closed(), flags());
    let (cookie, csrf) = login(app.clone()).await;
    let open = shop.staff(h.second).await;
    for (lang, label, notice) in [
        (
            "en",
            "Approve as a second staff member",
            "The Store exchange with Game is not available",
        ),
        (
            "pl",
            "Zatwierdź jako druga osoba z zespołu",
            "Wymiana sklepu z grą jest niedostępna",
        ),
    ] {
        let html = localized_page(&app, "/admin/commerce", &cookie, lang).await;
        assert!(html.contains(&approve) && html.contains(&cancel), "{lang}");
        assert!(html.contains(notice), "{lang}");
        assert!(!html.contains(&button(label)), "{lang}");
        let html = localized_page(&open.app, "/admin/commerce", &open.cookie, lang).await;
        assert!(
            html.contains(&approve) && html.contains(&button(label)),
            "{lang}"
        );
        assert!(!html.contains(notice), "{lang}");
    }
    let withdraw = format!("_csrf={csrf}&reason=refund_withdrawn");
    assert_eq!(
        commerce_post(&app, &cancel, &cookie, withdraw).await,
        StatusCode::SEE_OTHER
    );
    let audits = shop.audits(
        spare.request_id,
        "commerce.cancelled",
        "request_service_refund",
    );
    assert_eq!(audits.await, 1);

    // A player who is also staff cannot decide about their own purchase.
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(h.target)
        .execute(&h.pool)
        .await
        .unwrap();
    let owner = context(&h.pool, h.target).await;
    for command in [Command::RequestServiceRefund, Command::PayServiceRefund] {
        assert!(matches!(
            h.service().submit(owner, request(sold.unit, command)).await,
            Err(Error::Denied)
        ));
    }
    assert!(matches!(
        h.service().approve(owner, ask.request_id).await,
        Err(Error::Denied)
    ));

    // Staff without the payment permission can neither see, ask nor approve.
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(h.second)
        .execute(&h.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='moderator'")
        .bind(h.second)
        .execute(&h.pool)
        .await
        .unwrap();
    let moderator = context(&h.pool, h.second).await;
    assert!(matches!(
        h.service()
            .submit(moderator, request(sold.unit, Command::PayServiceRefund))
            .await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        h.service().approve(moderator, ask.request_id).await,
        Err(Error::Denied)
    ));
    let app = commerce_app(h, h.second, h.effects(), flags());
    commerce_get(&app, &page, StatusCode::FORBIDDEN).await;
    let (cookie, csrf) = login(app.clone()).await;
    let ask = format!(
        "_csrf={csrf}&target={}&request_id={}&reason=refund_requested",
        sold.unit,
        Uuid::now_v7()
    );
    assert_eq!(
        commerce_post(&app, "/admin/commerce/service-refund", &cookie, ask).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(shop.asked_and_paid(sold).await, (0, 0));
    assert_eq!(shop.balance().await, FUNDS - PRICE);
    shop.h.close().await;
}
