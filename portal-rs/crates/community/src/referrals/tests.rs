#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    routing::get,
};
use oteryn_store::{catalog, purchase};
use oteryn_wallet::{AccountStateReader, AdjustmentAudit, AuditHook, TransferBlockCheck};
use tower::ServiceExt;

#[derive(Debug, Clone, Copy)]
struct Checks;
impl AccountStateReader for Checks {
    async fn state(&self, conn: &mut PgConnection, account: Uuid) -> oteryn_wallet::AccountState {
        if DatabasePolicy
            .allowed(conn, account, account, Kind::New, Stage::Statistics)
            .await
            .unwrap_or(false)
        {
            oteryn_wallet::AccountState::Active
        } else {
            oteryn_wallet::AccountState::Unknown
        }
    }
}
impl oteryn_notify::AccountState for Checks {
    fn active_verified(
        &self,
        _: Uuid,
    ) -> oteryn_notify::NotifyFuture<'_, Option<oteryn_notify::Account>> {
        Box::pin(async {
            Ok(Some(oteryn_notify::Account {
                email: "player@example.test".into(),
                locale: oteryn_notify::Locale::En,
            }))
        })
    }
}
impl TransferBlockCheck for Checks {
    async fn permission(&self, _: &mut PgConnection, _: Uuid) -> oteryn_wallet::TransferPermission {
        oteryn_wallet::TransferPermission::Allowed
    }
}
impl AuditHook for Checks {
    async fn adjustment(&self, _: &mut PgConnection, _: &AdjustmentAudit) -> bool {
        true
    }
}
impl purchase::Accounts for Checks {
    async fn state(
        &self,
        conn: &mut PgConnection,
        account: Uuid,
    ) -> Result<purchase::AccountState, purchase::Error> {
        Ok(
            if DatabasePolicy
                .allowed(conn, account, account, Kind::New, Stage::Statistics)
                .await
                .map_err(|_| purchase::Error::Unavailable)?
            {
                purchase::AccountState::Active
            } else {
                purchase::AccountState::Restricted
            },
        )
    }
}
impl catalog::CatalogAccess for Checks {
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
const CATALOG: &str = include_str!(
    "../../../../../docs/contracts/fixtures/store-price-list-v1/price-list.valid.json"
);
const PREMIUM_CATALOG: &str = r#"{"contract_version":1,"offers":[{"offer_key":"premium-30d","currency":"COINS","unit_price":"250","max_quantity":10,"purchasable":true,"units":[{"product_id":"oteryn.premium_time","product_version":"1","unit_kind":"PREMIUM_TIME","grant_key":"premium_time","grant_revision":"1","quantity":30}]}]}"#;
type Purchases = purchase::Purchases<Checks, Checks, Checks, Checks>;
struct Database {
    pool: PgPool,
    root: PgPool,
    schema: String,
    campaign: Campaign,
    revision: String,
}
impl Database {
    async fn open() -> Option<Self> {
        Self::open_with_catalog(CATALOG).await
    }
    async fn open_with_catalog(catalog: &str) -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED N012 PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let root = PgPool::connect(&url).await.unwrap();
        let schema = format!("referrals_campaign_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await
            .unwrap();
        let path = schema.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(12)
            .after_connect(move |conn, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false), set_config('oteryn.referrals_enabled','true',false)")
                        .bind(path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        oteryn_db::migrate(&pool).await.unwrap();
        sqlx::query("UPDATE referral_campaign_settings SET enabled=true")
            .execute(&pool)
            .await
            .unwrap();
        let store =
            catalog::CatalogStore::new(pool.clone(), catalog::CatalogFlags { enabled: true });
        let actor = Uuid::now_v7();
        let revision = store
            .import(catalog.as_bytes(), actor, &Checks)
            .await
            .unwrap();
        store.activate(&revision, actor, &Checks).await.unwrap();
        let campaign = Campaign::new(
            pool.clone(),
            Flags { enabled: true },
            DatabasePolicy,
            "https://portal.example.test".into(),
        )
        .unwrap();
        Some(Self {
            pool,
            root,
            schema,
            campaign,
            revision,
        })
    }
    async fn account(&self) -> Uuid {
        sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale,status,email_verified_at) VALUES($1,'test-only','en','active',clock_timestamp()) RETURNING id")
            .bind(format!("{}@example.test",Uuid::now_v7())).fetch_one(&self.pool).await.unwrap()
    }
    async fn email(&self, account: Uuid) -> String {
        sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
            .bind(account)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    async fn inactive(&self, account: Uuid, months: i32) {
        sqlx::query("UPDATE portal_referral_coverage SET covered_since=clock_timestamp()-interval '13 months'")
            .execute(&self.pool).await.unwrap();
        sqlx::query("UPDATE accounts SET created_at=clock_timestamp()-make_interval(months=>$2+1) WHERE id=$1").bind(account).bind(months).execute(&self.pool).await.unwrap();
        sqlx::query("UPDATE referral_activity SET last_activity=clock_timestamp()-make_interval(months=>$2)-interval '1 minute',created_at=clock_timestamp()-make_interval(months=>$2)-interval '1 minute' WHERE account_id=$1").bind(account).bind(months).execute(&self.pool).await.unwrap();
    }
    async fn recruit(&self, inviter: Uuid) -> Uuid {
        let code = self.campaign.link(inviter).await.unwrap();
        let invitee = self.account().await;
        self.campaign.accept(invitee, code).await.unwrap();
        invitee
    }
    fn wallet(&self) -> oteryn_wallet::Ledger<Checks, Checks, Checks> {
        oteryn_wallet::Ledger::new(
            self.pool.clone(),
            oteryn_wallet::WalletFlags { enabled: true },
            Checks,
            Checks,
            Checks,
        )
    }
    fn purchases(&self) -> Purchases {
        self.purchases_for_kind("ITEM", false)
    }
    fn purchases_for_kind(&self, kind: &str, premium_snapshot_available: bool) -> Purchases {
        purchase::Purchases::new(
            self.pool.clone(),
            purchase::Settings {
                purchase_enabled: true,
                delivery_enabled: true,
                environment: "testing".into(),
                source_authority: "referral-tests".into(),
                peer_identity: "referral.test".into(),
                enabled_unit_kinds: vec![kind.into()],
                premium_snapshot_available,
                purchases_per_account_per_minute: 60,
                ..purchase::Settings::default()
            },
            self.wallet(),
            Checks,
            oteryn_store::premium::repository::Ledger::new(
                self.pool.clone(),
                Arc::new(DatabasePolicy),
                true,
            ),
        )
    }
    fn request(&self, account: Uuid, quantity: u8, key: Uuid) -> Vec<u8> {
        self.offer_request(account, quantity, key, "test-supply", "25")
    }
    fn offer_request(
        &self,
        account: Uuid,
        quantity: u8,
        key: Uuid,
        offer: &str,
        price: &str,
    ) -> Vec<u8> {
        serde_json::to_vec(&purchase::PurchaseRequest {
            contract_version: 1,
            operation: "PurchaseStoreOfferV1".into(),
            source_authority: "referral-tests".into(),
            purchase_request_id: key.to_string(),
            account_id: account.to_string(),
            character_id: Uuid::now_v7().to_string(),
            world_id: Uuid::now_v7().to_string(),
            catalog_revision: self.revision.clone(),
            offer_key: offer.into(),
            currency: "COINS".into(),
            unit_price: price.into(),
            quantity,
        })
        .unwrap()
    }
    async fn fund(&self, account: Uuid) {
        self.wallet()
            .adjust(
                Uuid::now_v7(),
                account,
                10000,
                account,
                "Referral test funding",
            )
            .await
            .unwrap();
    }
    async fn buy(&self, account: Uuid, quantity: u8) {
        self.fund(account).await;
        let raw = self.request(account, quantity, Uuid::now_v7());
        let answer = self.purchases().purchase(&raw).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&answer).unwrap()["result"],
            "ACCEPTED"
        );
        assert_eq!(self.purchases().purchase(&raw).await.unwrap(), answer);
    }
    async fn count(&self, kind: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM referral_campaign_rewards WHERE kind=$1")
            .bind(kind)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    async fn close(self) {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema)
            .await
            .unwrap();
        self.root.close().await;
    }
}
#[tokio::test]
async fn referrals_email_rate_limit_25_per_day() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    for n in 0..25 {
        db.campaign
            .email(owner, &format!("friend{n}@example.test"), Kind::New)
            .await
            .unwrap();
    }
    assert_eq!(
        db.campaign
            .email(owner, "last@example.test", Kind::New)
            .await,
        Err(Error::Denied)
    );
    assert_eq!(
        db.campaign.email(owner, "bad input", Kind::New).await,
        Err(Error::Invalid)
    );
    sqlx::query("UPDATE referral_email_attempts SET created_at=clock_timestamp()-interval '24 hours 1 second'").execute(&db.pool).await.unwrap();
    db.campaign
        .email(owner, "last@example.test", Kind::New)
        .await
        .unwrap();
    let sender = Arc::new(oteryn_notify::CaptureSender::default());
    Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: Some(sender.clone()),
    }
    .process()
    .await
    .unwrap();
    assert_eq!(sender.emails.lock().unwrap().len(), 25);
    db.close().await;
}
#[tokio::test]
async fn referrals_resend_after_14_days() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    db.campaign
        .email(owner, "friend@example.test", Kind::New)
        .await
        .unwrap();
    assert_eq!(
        db.campaign
            .email(owner, " FRIEND@example.test ", Kind::New)
            .await,
        Err(Error::Denied)
    );
    sqlx::query("UPDATE referral_email_invitations SET created_at=clock_timestamp()-interval '14 days 1 second'").execute(&db.pool).await.unwrap();
    db.campaign
        .email(owner, "friend@example.test", Kind::New)
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM referral_email_attempts")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 2);
    db.close().await;
}
#[tokio::test]
async fn referrals_outfit_on_first_paid_purchase() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let invitee = db.recruit(owner).await;
    assert_eq!(db.count("outfit").await, 0);
    let refusal = db
        .purchases()
        .purchase(&db.request(invitee, 1, Uuid::now_v7()))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&refusal).unwrap()["result"],
        "INSUFFICIENT_BALANCE"
    );
    assert!(db.purchases().purchase(b"{}").await.is_err());
    assert_eq!(db.count("outfit").await, 0);
    db.buy(invitee, 1).await;
    db.buy(invitee, 1).await;
    assert_eq!(db.count("outfit").await, 1);
    db.close().await;
}
#[tokio::test]
async fn referrals_addons_at_3_and_10() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    for n in 1..=10 {
        let invitee = db.recruit(owner).await;
        db.buy(invitee, 1).await;
        assert_eq!(db.count("addon1").await, i64::from(n >= 3));
        assert_eq!(db.count("addon2").await, i64::from(n >= 10));
    }
    assert_eq!(db.count("outfit").await, 1);
    db.close().await;
}
#[tokio::test]
async fn referrals_loyalty_1_per_6() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let grandparent = db.account().await;
    let owner = db.recruit(grandparent).await;
    let invitee = db.recruit(owner).await;
    for points in [5, 6, 6] {
        sqlx::query("SELECT referral_campaign_loyalty($1,$2)")
            .bind(invitee)
            .bind(points)
            .execute(&db.pool)
            .await
            .unwrap();
    }
    let points: i64 =
        sqlx::query_scalar("SELECT sum(points)::bigint FROM referral_loyalty_credits")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(points, 1);
    // A controlled historical premium interval lets the real snapshot consume 13 days.
    sqlx::query("INSERT INTO premium_authority(account_id) VALUES($1)")
        .bind(invitee)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO premium_ledger(request_id,account_id,actor_id,event_type,duration_days,reason_sha256,entitlement_id,lifecycle_revision,delta_seconds,effective_from,effective_until) VALUES($1,$2,$2,'GRANT',30,$3,$4,1,2592000,date_trunc('second',now())-interval '13 days 1 minute',date_trunc('second',now())+interval '17 days'-interval '1 minute')")
        .bind(Uuid::now_v7()).bind(invitee).bind(vec![0_u8;32]).bind(Uuid::now_v7()).execute(&db.pool).await.unwrap();
    let ledger =
        oteryn_store::loyalty::Ledger::new(db.pool.clone(), Arc::new(DatabasePolicy), true);
    for _ in 0..2 {
        let bytes = ledger
            .snapshot(invitee, &"a".repeat(32), &"b".repeat(40))
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["loyalty_points"],
            13
        );
    }
    for _ in 0..2 {
        let bytes = ledger
            .snapshot(owner, &"a".repeat(32), &"b".repeat(40))
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["loyalty_points"],
            2
        );
    }
    let points: i64 =
        sqlx::query_scalar("SELECT sum(points)::bigint FROM referral_loyalty_credits")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(points, 2);
    sqlx::query("INSERT INTO referral_loyalty_credits(operation_key,account_id,points) VALUES('historical-referral-credit',$1,12)").bind(owner).execute(&db.pool).await.unwrap();
    for _ in 0..2 {
        let bytes = ledger
            .snapshot(owner, &"a".repeat(32), &"b".repeat(40))
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["loyalty_points"],
            14
        );
    }
    let upstream: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(points),0)::bigint FROM referral_loyalty_credits WHERE account_id=$1",
    )
    .bind(grandparent)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(upstream, 0);
    db.close().await;
}
#[tokio::test]
async fn referrals_buddy_requires_12_months_inactive() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let buddy = db.account().await;
    let email = db.email(buddy).await;
    // Old retained activity alone does not prove twelve months of coverage.
    sqlx::query("UPDATE referral_activity SET last_activity=clock_timestamp()-interval '13 months' WHERE account_id=$1").bind(buddy).execute(&db.pool).await.unwrap();
    assert_eq!(
        db.campaign.email(owner, &email, Kind::Returning).await,
        Err(Error::Denied)
    );
    db.inactive(buddy, 11).await;
    assert_eq!(
        db.campaign.email(owner, &email, Kind::Returning).await,
        Err(Error::Denied)
    );
    db.inactive(buddy, 12).await;
    db.campaign
        .email(owner, &email, Kind::Returning)
        .await
        .unwrap();
    db.close().await;
}
#[tokio::test]
async fn referrals_buddy_limit_20_per_30_days() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    for _ in 0..20 {
        let buddy = db.account().await;
        db.inactive(buddy, 13).await;
        db.campaign
            .email(owner, &db.email(buddy).await, Kind::Returning)
            .await
            .unwrap();
    }
    let buddy = db.account().await;
    db.inactive(buddy, 13).await;
    assert_eq!(
        db.campaign
            .email(owner, &db.email(buddy).await, Kind::Returning)
            .await,
        Err(Error::Denied)
    );
    sqlx::query("UPDATE referral_email_attempts SET created_at=clock_timestamp()-interval '30 days 1 second'").execute(&db.pool).await.unwrap();
    db.campaign
        .email(owner, &db.email(buddy).await, Kind::Returning)
        .await
        .unwrap();
    db.close().await;
}
async fn record_premium_purchase(pool: &PgPool, buddy: Uuid, days: i32) {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT referral_campaign_purchase($1,$2,clock_timestamp())")
        .bind(buddy)
        .bind(days)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn referrals_buddy_premium_5_and_10_days_within_90() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open_with_catalog(PREMIUM_CATALOG).await else {
        return;
    };
    for (paid_days, expected, expired) in [(30, 5, false), (90, 10, false), (90, 0, true)] {
        let owner = db.account().await;
        let buddy = db.account().await;
        db.inactive(buddy, 13).await;
        db.campaign
            .email(owner, &db.email(buddy).await, Kind::Returning)
            .await
            .unwrap();
        if expired {
            sqlx::query("UPDATE referral_campaign_invitations SET created_at=clock_timestamp()-interval '90 days 1 second' WHERE invitee_id=$1").bind(buddy).execute(&db.pool).await.unwrap();
        }
        db.fund(buddy).await;
        let raw_without_snapshot =
            db.offer_request(buddy, paid_days / 30, Uuid::now_v7(), "premium-30d", "250");
        let refused = db
            .purchases_for_kind("PREMIUM_TIME", false)
            .purchase(&raw_without_snapshot)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&refused).unwrap()["result"],
            "PURCHASE_DISABLED"
        );
        assert_eq!(db.wallet().balance(buddy).await.unwrap().available, 10000);

        let raw = db.offer_request(buddy, paid_days / 30, Uuid::now_v7(), "premium-30d", "250");
        let purchases = db.purchases_for_kind("PREMIUM_TIME", true);
        let answer = purchases.purchase(&raw).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&answer).unwrap()["result"],
            "ACCEPTED"
        );
        assert_eq!(purchases.purchase(&raw).await.unwrap(), answer);
        let worker = Worker {
            premium_enabled: true,
            campaign: db.campaign.clone(),
            sender: None,
        };
        worker.process().await.unwrap();
        worker.process().await.unwrap();
        let days: i64 = sqlx::query_scalar(
            "SELECT COALESCE(sum(duration_days),0)::bigint FROM premium_ledger WHERE account_id=$1",
        )
        .bind(owner)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(days, expected);
        // Further purchases neither extend the deadline nor change an awarded tier.
        record_premium_purchase(&db.pool, buddy, 90).await;
        worker.process().await.unwrap();
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM premium_ledger WHERE account_id=$1")
                .bind(owner)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(rows, i64::from(!expired));
    }
    db.close().await;
}
#[tokio::test]
async fn referrals_rewards_once_only_under_concurrency() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let invitee = db.recruit(owner).await;
    db.fund(invitee).await;
    let raw = db.request(invitee, 1, Uuid::now_v7());
    let service = Arc::new(db.purchases());
    let mut jobs = Vec::new();
    for _ in 0..12 {
        let service = service.clone();
        let raw = raw.clone();
        jobs.push(tokio::spawn(async move {
            service.purchase(&raw).await.unwrap()
        }));
    }
    let mut results = Vec::new();
    for job in jobs {
        results.push(job.await.unwrap());
    }
    assert!(results.iter().all(|r| r == &results[0]));
    assert_eq!(db.count("outfit").await, 1);
    let mut competing = Vec::new();
    for _ in 0..6 {
        let service = service.clone();
        let raw = db.request(invitee, 1, Uuid::now_v7());
        competing.push(tokio::spawn(async move {
            service.purchase(&raw).await.unwrap()
        }));
    }
    for task in competing {
        task.await.unwrap();
    }
    assert_eq!(db.count("outfit").await, 1);
    for _ in 0..12 {
        sqlx::query("SELECT referral_campaign_loyalty($1,12)")
            .bind(invitee)
            .execute(&db.pool)
            .await
            .unwrap();
    }
    let credits: i64 =
        sqlx::query_scalar("SELECT sum(points)::bigint FROM referral_loyalty_credits")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(credits, 2);
    drop(service);
    db.close().await;
}
#[tokio::test]
async fn referrals_self_referral_denied() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let code = db.campaign.link(owner).await.unwrap();
    assert_eq!(db.campaign.accept(owner, code).await, Err(Error::Denied));
    assert_eq!(
        db.campaign
            .email(owner, &db.email(owner).await, Kind::New)
            .await,
        Err(Error::Denied)
    );
    assert_eq!(
        db.campaign.accept(owner, Uuid::nil()).await,
        Err(Error::Invalid)
    );
    let other = db.account().await;
    let mut tx = db.campaign.begin(&[]).await.unwrap();
    db.campaign
        .bind(&mut tx, owner, other, Kind::Returning)
        .await
        .unwrap_err();
    tx.rollback().await.unwrap();
    let mut off = db.campaign.clone();
    off.flags.enabled = false;
    assert_eq!(off.link(owner).await, Err(Error::Disabled));
    db.close().await;
}
#[tokio::test]
async fn disabled_login_preserves_deployment_coverage() {
    let Some(db) = Database::open().await else {
        return;
    };
    let account = db.account().await;
    db.inactive(account, 13).await;
    let mut writer = db.pool.acquire().await.unwrap();
    let coverage = "SELECT covered_since FROM portal_referral_coverage";
    let before: sqlx::types::time::OffsetDateTime = sqlx::query_scalar(coverage)
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    sqlx::query("SELECT set_config('oteryn.referrals_enabled','false',false)")
        .execute(&mut *writer)
        .await
        .unwrap();
    sqlx::query("INSERT INTO security_events(account_id,kind) VALUES($1,'login_succeeded')")
        .bind(account)
        .execute(&mut *writer)
        .await
        .unwrap();
    let after: Option<sqlx::types::time::OffsetDateTime> = sqlx::query_scalar(coverage)
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    assert_eq!(after, Some(before), "disabled activity changed coverage");
    drop(writer);
    db.close().await;
}

#[tokio::test]
async fn returning_referral_requires_coverage_across_off_login() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let buddy = db.account().await;
    let uninterrupted = db.account().await;
    db.inactive(buddy, 13).await;
    db.inactive(uninterrupted, 13).await;
    db.campaign
        .email(owner, &db.email(uninterrupted).await, Kind::Returning)
        .await
        .unwrap();
    sqlx::query("SELECT referral_transition_coverage(false)")
        .execute(&db.pool)
        .await
        .unwrap();
    let mut off = db.pool.acquire().await.unwrap();
    sqlx::query("SELECT set_config('oteryn.referrals_enabled','false',false)")
        .execute(&mut *off)
        .await
        .unwrap();
    sqlx::query("INSERT INTO security_events(account_id,kind) VALUES($1,'login_succeeded')")
        .bind(buddy)
        .execute(&mut *off)
        .await
        .unwrap();
    let old: bool = sqlx::query_scalar("SELECT last_activity < now()-interval '12 months' FROM referral_activity WHERE account_id=$1")
        .bind(buddy).fetch_one(&mut *off).await.unwrap();
    assert!(old, "disabled login must not update referral_activity");
    let generation: Uuid = sqlx::query_scalar("SELECT referral_transition_coverage(true)")
        .fetch_one(&mut *off)
        .await
        .unwrap();
    sqlx::query("SELECT set_config('oteryn.referrals_enabled','true',false)")
        .execute(&mut *off)
        .await
        .unwrap();
    assert!(
        !sqlx::query_scalar::<_, bool>("SELECT referral_deployment_enabled()")
            .fetch_one(&mut *off)
            .await
            .unwrap(),
        "a stale enabled connection must stay fenced"
    );
    sqlx::query("SELECT set_config('oteryn.referrals_generation',$1,false)")
        .bind(generation.to_string())
        .execute(&mut *off)
        .await
        .unwrap();
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT referral_deployment_enabled()")
            .fetch_one(&mut *off)
            .await
            .unwrap()
    );
    drop(off);
    assert_eq!(
        db.campaign
            .email(owner, &db.email(buddy).await, Kind::Returning)
            .await,
        Err(Error::Denied),
        "a stale activity row cannot prove inactivity through a disabled login"
    );
    db.close().await;
}

#[tokio::test]
async fn referrals_starter_and_first_returning_character_pending_entitlements() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let invitee = db.recruit(owner).await;
    let (amount,seconds):(i32,i64)=sqlx::query_as("SELECT r.amount,extract(epoch FROM r.expires_at-a.created_at)::bigint FROM referral_campaign_rewards r JOIN accounts a ON a.id=r.account_id WHERE r.kind='starter' AND r.account_id=$1").bind(invitee).fetch_one(&db.pool).await.unwrap();
    assert_eq!((amount, seconds), (3, 604800));
    let code = db.campaign.link(owner).await.unwrap();
    db.campaign.accept(invitee, code).await.unwrap();
    assert_eq!(db.count("starter").await, 1);
    let buddy = db.account().await;
    db.inactive(buddy, 13).await;
    db.campaign
        .email(owner, &db.email(buddy).await, Kind::Returning)
        .await
        .unwrap();
    let first = Uuid::now_v7();
    let login = Uuid::now_v7();
    sqlx::query("INSERT INTO pd_game_logins(account_id,login_event_id,projection_epoch,recovery_generation,source_revision,entered_at) VALUES($1,$2,1,1,1,(extract(epoch FROM clock_timestamp())*1000)::bigint)")
        .bind(buddy).bind(login).execute(&db.pool).await.unwrap();
    assert_eq!(db.count("welcome").await, 0);
    sqlx::query("UPDATE pd_game_logins SET character_id=$3,world_id=$4,projection_revision=1,character_revision=1,source_revision=2 WHERE account_id=$1 AND login_event_id=$2")
        .bind(buddy).bind(login).bind(first).bind(Uuid::now_v7()).execute(&db.pool).await.unwrap();
    {
        let character = Uuid::now_v7();
        sqlx::query("INSERT INTO pd_game_logins(account_id,login_event_id,character_id,world_id,projection_epoch,recovery_generation,projection_revision,character_revision,source_revision,entered_at) VALUES($1,$2,$3,$4,1,1,1,1,1,(extract(epoch FROM clock_timestamp())*1000)::bigint)").bind(buddy).bind(Uuid::now_v7()).bind(character).bind(Uuid::now_v7()).execute(&db.pool).await.unwrap();
    }
    let character: Uuid = sqlx::query_scalar(
        "SELECT character_id FROM referral_campaign_rewards WHERE kind='welcome'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(character, first);
    assert_eq!(db.count("welcome").await, 1);
    let held:i64=sqlx::query_scalar("SELECT count(*) FROM outbox WHERE kind='referral.entitlement' AND state='pending' AND run_after='infinity'").fetch_one(&db.pool).await.unwrap();
    assert_eq!(held, 2);
    db.close().await;
}
async fn test_login(
    Extension(session): Extension<oteryn_web::session::BrowserSession>,
    Extension(pool): Extension<PgPool>,
    Path(account): Path<Uuid>,
) -> String {
    let generation: i64 =
        sqlx::query_scalar("SELECT native_security_generation FROM accounts WHERE id=$1")
            .bind(account)
            .fetch_one(&pool)
            .await
            .unwrap();
    oteryn_web::session::rotate(
        &session,
        oteryn_web::session::PrivilegeChange::AuthorizedLogin(account, generation),
    )
    .await
    .unwrap();
    session.csrf_token().await.unwrap()
}
use axum::extract::{Extension, Path};
use oteryn_web::register::SignupAvailable;

async fn invitation_html(response: axum::response::Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 32768)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

fn invitation_cookie(response: &axum::response::Response) -> String {
    response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

fn invitation_csrf(html: &str) -> &str {
    html.split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
}

fn invitation_post(path: &str, cookie: &str, csrf: &str) -> Request<Body> {
    Request::post(path)
        .header("cookie", cookie)
        .header("origin", "https://portal.example.test")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!("_csrf={csrf}")))
        .unwrap()
}

#[test]
fn referrals_navigation_follows_deployment_flag() {
    let mut registry = oteryn_ui::Registry::default();
    crate::navigation::register(&mut registry);
    let enabled = std::env::var("PORTAL_REFERRALS_ENABLED").as_deref() == Ok("true");
    for lang in ["pl", "en"] {
        let chrome = registry.chrome(lang, "/", oteryn_ui::Account::Anonymous);
        let expected = enabled.then(|| format!("/{lang}/account/referrals"));
        assert_eq!(
            chrome
                .link("account-referrals")
                .map(|link| link.url.as_str()),
            expected.as_deref(),
        );
    }
}

#[tokio::test]
async fn referrals_paused_signup_landing_offers_localized_retry() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let owner = db.account().await;
    let code = db.campaign.link(owner).await.unwrap();
    let app = web::router(db.campaign.clone()).layer(Extension(SignupAvailable(false)));
    for (lang, notice, retry) in [
        (
            "pl",
            "Rejestracja jest tymczasowo wstrzymana.",
            "Sprawdź ponownie",
        ),
        ("en", "Registration is temporarily paused.", "Check again"),
    ] {
        let path = format!("/{lang}/referrals/{code}");
        let get = |path: &str| Request::get(path).body(Body::empty()).unwrap();
        let response = app.clone().oneshot(get(&path)).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{lang}");
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert!(!response.headers().contains_key("set-cookie"));
        let html = invitation_html(response).await;
        assert!(html.contains(notice));
        assert!(html.contains(&format!("href=\"{path}\">{retry}</a>")));
        assert!(!html.contains("<form"));
        assert!(!html.contains(&format!("/{lang}/register")));

        for (code, status) in [
            ("bad".to_owned(), StatusCode::BAD_REQUEST),
            (Uuid::now_v7().to_string(), StatusCode::FORBIDDEN),
        ] {
            let response = app
                .clone()
                .oneshot(get(&format!("/{lang}/referrals/{code}")))
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            assert!(!invitation_html(response).await.contains(retry));
        }
        let off = Campaign::new(
            db.pool.clone(),
            Flags::default(),
            DatabasePolicy,
            db.campaign.origin.clone(),
        )
        .unwrap();
        let response = web::router(off).oneshot(get(&path)).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!invitation_html(response).await.contains(retry));
    }
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(sessions, 0);
    drop(app);
    db.close().await;
}

#[tokio::test]
async fn referrals_paused_signup_rechecks_stale_post_and_preserves_attribution() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let owner = db.account().await;
    let previous = db.campaign.link(owner).await.unwrap().to_string();
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await
        .unwrap();
    oteryn_db::test_support::seed_final_signup_editions(&db.pool, "2026-11-05")
        .await
        .unwrap();
    let app = |signup| {
        oteryn_web::router(
            oteryn_web::AppState {
                db: db.pool.clone(),
            },
            "../../static",
        )
        .merge(web::router(db.campaign.clone()))
        .layer(Extension(SignupAvailable(signup)))
    };
    for lang in ["pl", "en"] {
        let recipient = format!("new-{lang}@example.test");
        db.campaign
            .email(owner, &recipient, Kind::New)
            .await
            .unwrap();
        let code: Uuid =
            sqlx::query_scalar("SELECT id FROM referral_email_invitations WHERE recipient=$1")
                .bind(&recipient)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        let path = format!("/{lang}/referrals/{code}");
        let get = || Request::get(&path).body(Body::empty()).unwrap();
        let response = app(true).oneshot(get()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = invitation_cookie(&response);
        let html = invitation_html(response).await;
        let csrf = invitation_csrf(&html);
        sqlx::query("UPDATE web_sessions SET data=jsonb_build_object('referral.code',$1::text) WHERE csrf_token=$2")
            .bind(&previous)
            .bind(csrf)
            .execute(&db.pool)
            .await
            .unwrap();
        let saved = || {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT data->>'referral.code' FROM web_sessions WHERE csrf_token=$1",
            )
            .bind(csrf)
            .fetch_one(&db.pool)
        };
        let paused = app(false);
        let register = || {
            Request::get(format!("/{lang}/register"))
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap()
        };
        let registration = paused.clone().oneshot(register()).await.unwrap();
        assert_eq!(registration.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            invitation_html(registration)
                .await
                .contains(&format!("/{lang}/legal/terms"))
        );
        let bad = paused
            .clone()
            .oneshot(invitation_post(&path, &cookie, "bad"))
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::FORBIDDEN);
        let (first, replay) = tokio::join!(
            paused
                .clone()
                .oneshot(invitation_post(&path, &cookie, csrf)),
            paused
                .clone()
                .oneshot(invitation_post(&path, &cookie, csrf)),
        );
        for response in [first.unwrap(), replay.unwrap()] {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(!response.headers().contains_key("location"));
            let html = invitation_html(response).await;
            assert!(html.contains(&format!("href=\"{path}\"")));
            assert!(!html.contains("<form"));
        }
        assert_eq!(saved().await.unwrap().as_deref(), Some(previous.as_str()));

        // Rebuild the router as on a restart with signup restored, using the same browser session.
        let resumed = app(true);
        let retry = resumed
            .clone()
            .oneshot(
                Request::get(&path)
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(retry.status(), StatusCode::OK);
        assert_eq!(invitation_csrf(&invitation_html(retry).await), csrf);
        for _ in 0..2 {
            let response = resumed
                .clone()
                .oneshot(invitation_post(&path, &cookie, csrf))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(response.headers()["location"], format!("/{lang}/register"));
        }
        assert_eq!(saved().await.unwrap(), Some(code.to_string()));
        let registration = resumed.oneshot(register()).await.unwrap();
        assert_eq!(registration.status(), StatusCode::OK);
        assert!(
            invitation_html(registration)
                .await
                .contains("name=\"password\"")
        );

        sqlx::query(
            "UPDATE referral_email_invitations SET created_at=now()-interval '15 days' WHERE id=$1",
        )
        .bind(code)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE referral_email_attempts SET created_at=now()-interval '15 days' WHERE invitation_id=$1")
            .bind(code).execute(&db.pool).await.unwrap();
        let response = paused
            .oneshot(invitation_post(&path, &cookie, csrf))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(
            !invitation_html(response)
                .await
                .contains(&format!("href=\"{path}\""))
        );
        assert_eq!(saved().await.unwrap(), Some(code.to_string()));
    }
    let bindings: i64 = sqlx::query_scalar("SELECT count(*) FROM referral_campaign_invitations")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(bindings, 0);
    db.close().await;
}

async fn returning_invitation(db: &Database, owner: Uuid) -> (Uuid, Uuid) {
    let buddy = db.account().await;
    db.inactive(buddy, 12).await;
    let email = db.email(buddy).await;
    db.campaign
        .email(owner, &email, Kind::Returning)
        .await
        .unwrap();
    let code = sqlx::query_scalar("SELECT id FROM referral_email_invitations WHERE recipient=$1")
        .bind(email)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    (code, buddy)
}

#[tokio::test]
async fn referrals_paused_login_blocks_anonymous_returning_invitation() {
    use oteryn_web::chrome::{Shell, middleware};

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let owner = db.account().await;
    let (code, _) = returning_invitation(&db, owner).await;
    let app = |login| {
        let mut registry = oteryn_ui::Registry::default();
        registry.login = login;
        web::router(db.campaign.clone())
            .layer(axum::middleware::from_fn_with_state(
                Shell {
                    registry,
                    sessions: oteryn_web::session::SessionLayer::new(db.pool.clone()),
                },
                middleware,
            ))
            .layer(Extension(SignupAvailable(false)))
    };
    for (lang, notice) in [
        ("pl", "Logowanie jest tymczasowo niedostępne."),
        ("en", "Sign-in is temporarily unavailable."),
    ] {
        let path = format!("/{lang}/referrals/{code}");
        let get = || Request::get(&path).body(Body::empty()).unwrap();
        let available = app(true);
        let response = available.clone().oneshot(get()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = invitation_cookie(&response);
        let html = invitation_html(response).await;
        let csrf = invitation_csrf(&html);
        let paused = app(false);
        for response in [
            paused.clone().oneshot(get()).await.unwrap(),
            paused
                .oneshot(invitation_post(&path, &cookie, csrf))
                .await
                .unwrap(),
        ] {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(!response.headers().contains_key("location"));
            let html = invitation_html(response).await;
            assert!(html.contains(notice));
            assert!(html.contains(&format!("href=\"{path}\"")));
            assert!(!html.contains(&format!("href=\"/{lang}/login\"")));
        }
        let saved = || {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT data->>'referral.code' FROM web_sessions WHERE csrf_token=$1",
            )
            .bind(csrf)
            .fetch_one(&db.pool)
        };
        assert_eq!(saved().await.unwrap(), None);
        let response = available
            .oneshot(invitation_post(&path, &cookie, csrf))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()["location"], format!("/{lang}/login"));
        assert_eq!(saved().await.unwrap(), Some(code.to_string()));
    }
    db.close().await;
}

#[tokio::test]
async fn referrals_paused_signup_keeps_existing_account_paths_available() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let owner = db.account().await;
    let link = db.campaign.link(owner).await.unwrap();
    let (returning, buddy) = returning_invitation(&db, owner).await;
    let mut layer = oteryn_web::session::SessionLayer::new(db.pool.clone());
    layer.csrf.trusted_origins = vec![db.campaign.origin.clone()];
    let app = web::routes(db.campaign.clone())
        .merge(
            Router::new()
                .route("/test-login/{account}", get(test_login))
                .layer(Extension(db.pool.clone())),
        )
        .layer(axum::middleware::from_fn_with_state(
            layer,
            oteryn_web::session::middleware,
        ))
        .layer(Extension(SignupAvailable(false)))
        .layer(Extension(oteryn_ui::Chrome::default()));

    for lang in ["pl", "en"] {
        let returning_path = format!("/{lang}/referrals/{returning}");
        let login = |account| {
            Request::get(format!("/test-login/{account}"))
                .body(Body::empty())
                .unwrap()
        };
        let logged_in = app.clone().oneshot(login(buddy)).await.unwrap();
        let cookie = invitation_cookie(&logged_in);
        let csrf = invitation_html(logged_in).await;
        let landing = app
            .clone()
            .oneshot(
                Request::get(&returning_path)
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(landing.status(), StatusCode::OK);
        assert_eq!(invitation_csrf(&invitation_html(landing).await), csrf);
        let response = app
            .clone()
            .oneshot(invitation_post(&returning_path, &cookie, &csrf))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()["location"],
            format!("/{lang}/account/referrals")
        );

        let recruit = db.account().await;
        let logged_in = app.clone().oneshot(login(recruit)).await.unwrap();
        let cookie = invitation_cookie(&logged_in);
        let csrf = invitation_html(logged_in).await;
        let path = format!("/{lang}/referrals/{link}");
        let landing = app
            .clone()
            .oneshot(
                Request::get(&path)
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(landing.status(), StatusCode::OK);
        assert_eq!(invitation_csrf(&invitation_html(landing).await), csrf);

        let response = app
            .clone()
            .oneshot(invitation_post(&returning_path, &cookie, &csrf))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = app
            .clone()
            .oneshot(invitation_post(&path, &cookie, &csrf))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()["location"],
            format!("/{lang}/account/referrals")
        );
        let bound: (Uuid, String) = sqlx::query_as(
            "SELECT inviter_id,kind FROM referral_campaign_invitations WHERE invitee_id=$1",
        )
        .bind(recruit)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(bound, (owner, "new".to_owned()));
    }
    assert_eq!(db.count("starter").await, 2);
    drop(app);
    db.close().await;
}

#[tokio::test]
async fn referrals_http_real_router_session_csrf_locales_and_bad_input() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let mut layer = oteryn_web::session::SessionLayer::new(db.pool.clone());
    layer.csrf.trusted_origins = vec![db.campaign.origin.clone()];
    let app = web::routes(db.campaign.clone())
        .merge(
            Router::new()
                .route("/test-login/{account}", get(test_login))
                .layer(Extension(db.pool.clone())),
        )
        .layer(axum::middleware::from_fn_with_state(
            layer,
            oteryn_web::session::middleware,
        ));
    let response = app
        .clone()
        .oneshot(
            Request::get(format!("/test-login/{owner}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let csrf =
        String::from_utf8(to_bytes(response.into_body(), 4096).await.unwrap().to_vec()).unwrap();
    for lang in ["pl", "en"] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/account/referrals"))
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        // Browser POSTs need a same-origin Origin; no-referrer taints it to null.
        assert_eq!(response.headers()["referrer-policy"], "same-origin");
        let body = String::from_utf8(
            to_bytes(response.into_body(), 32768)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("width=device-width"));
        assert!(body.contains("for=\"new-email\""));
        assert!(body.contains("for=\"buddy-email\""));
        assert!(body.contains(&format!("lang=\"{lang}\"")));
        if let Ok(directory) = std::env::var("PORTAL_REFERRALS_RENDER_DIR") {
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                std::path::Path::new(&directory).join(format!("{lang}.html")),
                &body,
            )
            .unwrap();
        }
    }
    let links: i64 = sqlx::query_scalar("SELECT count(*) FROM referral_links WHERE account_id=$1")
        .bind(owner)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(links, 0, "viewing referrals created a link");
    let send = |body: String| {
        Request::post("/en/account/referrals")
            .header("cookie", &cookie)
            .header("origin", "https://portal.example.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap()
    };
    let response = app
        .clone()
        .oneshot(send(format!("kind=link&_csrf={csrf}")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let code: Uuid = sqlx::query_scalar("SELECT code FROM referral_links WHERE account_id=$1")
        .bind(owner)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::get("/en/account/referrals")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 32768)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains(&format!("/en/referrals/{code}")));
    assert_eq!(
        app.clone()
            .oneshot(send("email=a%40example.test&kind=new&_csrf=bad".into()))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(send(format!("email=bad&kind=new&_csrf={csrf}")))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.clone()
            .oneshot(send(format!(
                "email=friend%40example.test&kind=new&_csrf={csrf}"
            )))
            .await
            .unwrap()
            .status(),
        StatusCode::SEE_OTHER
    );
    let sent: i64 = sqlx::query_scalar("SELECT count(*) FROM referral_email_attempts")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(sent, 1);
    assert_eq!(
        app.clone()
            .oneshot(
                Request::get("/en/account/referrals")
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        web::router(
            Campaign::new(
                db.pool.clone(),
                Flags::default(),
                DatabasePolicy,
                db.campaign.origin.clone()
            )
            .unwrap()
        )
        .oneshot(
            Request::get("/en/account/referrals")
                .body(Body::empty())
                .unwrap()
        )
        .await
        .unwrap()
        .status(),
        StatusCode::NOT_FOUND
    );
    drop(app);
    db.close().await;
}

#[tokio::test]
async fn referrals_atomic_rollback_and_disabled_hooks() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let invitee = db.recruit(owner).await;
    db.fund(invitee).await;
    sqlx::raw_sql("CREATE FUNCTION reject_referral_reward() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'reward test failure'; END $$; CREATE TRIGGER reject_reward BEFORE INSERT ON referral_campaign_rewards FOR EACH ROW EXECUTE FUNCTION reject_referral_reward();").execute(&db.pool).await.unwrap();
    assert!(
        db.purchases()
            .purchase(&db.request(invitee, 1, Uuid::now_v7()))
            .await
            .is_err()
    );
    assert_eq!(db.wallet().balance(invitee).await.unwrap().available, 10000);
    let orders: i64 = sqlx::query_scalar("SELECT count(*) FROM store_orders")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(orders, 0);
    sqlx::query("UPDATE referral_campaign_settings SET enabled=false")
        .execute(&db.pool)
        .await
        .unwrap();
    let response = db
        .purchases()
        .purchase(&db.request(invitee, 1, Uuid::now_v7()))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&response).unwrap()["result"],
        "ACCEPTED"
    );
    assert_eq!(db.count("outfit").await, 0);
    assert_eq!(db.campaign.link(owner).await, Err(Error::Disabled));
    db.close().await;
}

#[tokio::test]
async fn referrals_link_survives_real_session_rotation_and_reconciles_signup() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let code = db.campaign.link(owner).await.unwrap();
    let mut layer = oteryn_web::session::SessionLayer::new(db.pool.clone());
    layer.csrf.trusted_origins = vec![db.campaign.origin.clone()];
    let app = web::routes(db.campaign.clone())
        .merge(
            Router::new()
                .route("/test-login/{account}", get(test_login))
                .layer(Extension(db.pool.clone())),
        )
        .layer(axum::middleware::from_fn_with_state(
            layer,
            oteryn_web::session::middleware,
        ));
    let path = format!("/en/referrals/{code}");
    let response = app
        .clone()
        .oneshot(Request::get(&path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 32768)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::post(&path)
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .header("origin", "https://portal.example.test")
                .body(Body::from(format!("_csrf={csrf}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.headers()["location"], "/en/register");
    let invitee = db.account().await;
    let response = app
        .clone()
        .oneshot(
            Request::get(format!("/test-login/{invitee}"))
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // The first purchase must qualify immediately after the real session rotation.
    db.buy(invitee, 1).await;
    let paid: bool = sqlx::query_scalar(
        "SELECT first_paid_at IS NOT NULL FROM referral_campaign_invitations WHERE invitee_id=$1",
    )
    .bind(invitee)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(paid);
    Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: None,
    }
    .process()
    .await
    .unwrap();
    let binding: Uuid = sqlx::query_scalar(
        "SELECT inviter_id FROM referral_campaign_invitations WHERE invitee_id=$1",
    )
    .bind(invitee)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(binding, owner);
    assert_eq!(db.count("starter").await, 1);
    drop(app);
    db.close().await;
}

async fn attribution_session(db: &Database, account: Option<Uuid>, code: &str) -> Vec<u8> {
    let hash = Uuid::now_v7().as_bytes().repeat(2);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,data) VALUES($1,$2,now()+interval '1 hour',now()+interval '1 day','regression',$3,jsonb_build_object('referral.code',$4::text))")
        .bind(&hash).bind(account).bind("a".repeat(64)).bind(code).execute(&db.pool).await.unwrap();
    hash
}

#[tokio::test]
async fn nwave_completed_attribution_does_not_starve_later_batches() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let code = db.campaign.link(owner).await.unwrap();
    let first = db.account().await;
    db.campaign.accept(first, code).await.unwrap();
    // Seed a backlog while synchronous binding is off, as on the prior version.
    sqlx::query("UPDATE referral_campaign_settings SET enabled=false")
        .execute(&db.pool)
        .await
        .unwrap();
    for _ in 0..100 {
        attribution_session(&db, Some(first), &code.to_string()).await;
    }
    sqlx::query("UPDATE referral_campaign_settings SET enabled=true")
        .execute(&db.pool)
        .await
        .unwrap();
    for n in 0..101 {
        let account = db.account().await;
        let code = if n == 0 {
            Uuid::nil().to_string()
        } else {
            format!("invalid-{n}")
        };
        attribution_session(&db, Some(account), &code).await;
    }
    let worker = Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: None,
    };
    for _ in 0..4 {
        worker.process().await.unwrap();
    }
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE data ? 'referral.code'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(remaining, 0);
    db.close().await;
}

#[tokio::test]
async fn nwave_signup_attribution_precedes_first_purchase() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let code = db.campaign.link(owner).await.unwrap();
    // Exercise both orders: verification before login, and login before verification.
    for verify_first in [true, false] {
        let hash = attribution_session(&db, None, &code.to_string()).await;
        let invitee = db.account().await;
        sqlx::query(
            "UPDATE accounts SET status='pending_verification',email_verified_at=NULL WHERE id=$1",
        )
        .bind(invitee)
        .execute(&db.pool)
        .await
        .unwrap();
        if verify_first {
            sqlx::query("UPDATE accounts SET status='active',email_verified_at=clock_timestamp() WHERE id=$1").bind(invitee).execute(&db.pool).await.unwrap();
        }
        sqlx::query("UPDATE web_sessions SET account_id=$2 WHERE id_hash=$1")
            .bind(hash)
            .bind(invitee)
            .execute(&db.pool)
            .await
            .unwrap();
        if !verify_first {
            let bound: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM referral_campaign_invitations WHERE invitee_id=$1)",
            )
            .bind(invitee)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            assert!(!bound);
            sqlx::query("UPDATE accounts SET status='active',email_verified_at=clock_timestamp() WHERE id=$1").bind(invitee).execute(&db.pool).await.unwrap();
        }
        // No reconciliation worker runs before the real store purchase.
        db.buy(invitee, 1).await;
        let paid: Option<bool> = sqlx::query_scalar("SELECT first_paid_at IS NOT NULL FROM referral_campaign_invitations WHERE invitee_id=$1").bind(invitee).fetch_optional(&db.pool).await.unwrap();
        assert_eq!(paid, Some(true));
    }
    assert_eq!(db.count("outfit").await, 1);
    assert_eq!(db.count("starter").await, 2);
    let late = db.account().await;
    db.buy(late, 1).await;
    attribution_session(&db, Some(late), &code.to_string()).await;
    let bound: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM referral_campaign_invitations WHERE invitee_id=$1)",
    )
    .bind(late)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(!bound);
    db.close().await;
}

#[tokio::test]
async fn nwave_session_end_is_retained_activity_and_backfilled() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let buddy = db.account().await;
    db.inactive(buddy, 13).await;
    let event = Uuid::now_v7();
    sqlx::query("INSERT INTO pd_game_logins(account_id,login_event_id,projection_epoch,recovery_generation,source_revision,entered_at) VALUES($1,$2,1,1,1,(extract(epoch FROM clock_timestamp()-interval '13 months')*1000)::bigint)").bind(buddy).bind(event).execute(&db.pool).await.unwrap();
    sqlx::query("UPDATE pd_game_logins SET left_at=(extract(epoch FROM clock_timestamp()-interval '1 day')*1000)::bigint,end_reason='LOGOUT' WHERE account_id=$1 AND login_event_id=$2").bind(buddy).bind(event).execute(&db.pool).await.unwrap();
    let recent: bool = sqlx::query_scalar("SELECT last_activity>clock_timestamp()-interval '2 days' FROM referral_activity WHERE account_id=$1").bind(buddy).fetch_one(&db.pool).await.unwrap();
    assert!(recent);
    // Re-run the migration's real backfill against the same ended session.
    // The migration backfill starts with an empty activity table.
    sqlx::query("DELETE FROM referral_activity")
        .execute(&db.pool)
        .await
        .unwrap();
    let migration = include_str!("../../../../migrations/20261111140004_n012_campaign.sql");
    let backfill = migration
        .split("INSERT INTO referral_activity(account_id,last_activity)")
        .nth(1)
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO referral_activity(account_id,last_activity){backfill};"
    )))
    .execute(&db.pool)
    .await
    .unwrap();
    let recent: bool = sqlx::query_scalar("SELECT last_activity>clock_timestamp()-interval '2 days' FROM referral_activity WHERE account_id=$1").bind(buddy).fetch_one(&db.pool).await.unwrap();
    assert!(recent);
    sqlx::query("DELETE FROM pd_game_logins WHERE account_id=$1")
        .bind(buddy)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        db.campaign
            .email(owner, &db.email(buddy).await, Kind::Returning)
            .await,
        Err(Error::Denied)
    );
    db.close().await;
}

#[tokio::test]
async fn nwave_loyalty_stream_tracks_credit_only_changes() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let account = db.account().await;
    sqlx::query("INSERT INTO premium_authority(account_id) VALUES($1)")
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO premium_ledger(request_id,account_id,actor_id,event_type,duration_days,reason_sha256,entitlement_id,lifecycle_revision,delta_seconds,effective_from,effective_until) VALUES($1,$2,$2,'GRANT',2,$3,$4,1,172800,date_trunc('second',now())-interval '3 days',date_trunc('second',now())-interval '1 day')").bind(Uuid::now_v7()).bind(account).bind(vec![0_u8;32]).bind(Uuid::now_v7()).execute(&db.pool).await.unwrap();
    let stream =
        oteryn_store::loyalty::stream::Stream::new(db.pool.clone(), Arc::new(DatabasePolicy), true);
    let first = stream.read(None, 500).await.unwrap();
    for (key, points, expected, revision) in
        [("credit-1", 1, 3, 2), ("credit-2", i32::MAX, i32::MAX, 3)]
    {
        sqlx::query("INSERT INTO referral_loyalty_credits(operation_key,account_id,points) VALUES($1,$2,$3)").bind(key).bind(account).bind(points).execute(&db.pool).await.unwrap();
        let page = stream.read(Some(first.next), 500).await.unwrap();
        let item = page.items.last().unwrap();
        assert_eq!(
            (
                item.spent_premium_days,
                item.loyalty_points,
                item.platform_revision
            ),
            (2, expected, revision)
        );
        let snapshot =
            oteryn_store::loyalty::Ledger::new(db.pool.clone(), Arc::new(DatabasePolicy), true)
                .snapshot(account, &"a".repeat(32), &"b".repeat(40))
                .await
                .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&snapshot).unwrap()["loyalty_points"],
            item.loyalty_points
        );
        assert!(
            stream
                .read(Some(page.next), 500)
                .await
                .unwrap()
                .items
                .is_empty()
        );
    }
    let credited_only = db.account().await;
    sqlx::query("INSERT INTO referral_loyalty_credits(operation_key,account_id,points) VALUES('credit-only',$1,1)")
        .bind(credited_only).execute(&db.pool).await.unwrap();
    let page = stream.read(None, 500).await.unwrap();
    let item = page
        .items
        .iter()
        .find(|i| i.account_id == credited_only)
        .unwrap();
    assert_eq!(
        (
            item.spent_premium_days,
            item.loyalty_points,
            item.platform_revision
        ),
        (0, 1, 1)
    );
    db.close().await;
}

#[tokio::test]
async fn nwave_stream_alone_awards_referral_consumption_credits() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let invitee = db.recruit(owner).await;
    sqlx::query("INSERT INTO premium_authority(account_id) VALUES($1)")
        .bind(invitee)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO premium_ledger(request_id,account_id,actor_id,event_type,duration_days,reason_sha256,entitlement_id,lifecycle_revision,delta_seconds,effective_from,effective_until) VALUES($1,$2,$2,'GRANT',6,$3,$4,1,518400,date_trunc('second',now())-interval '7 days',date_trunc('second',now())-interval '1 day')")
        .bind(Uuid::now_v7()).bind(invitee).bind(vec![0_u8;32]).bind(Uuid::now_v7()).execute(&db.pool).await.unwrap();
    let stream =
        oteryn_store::loyalty::stream::Stream::new(db.pool.clone(), Arc::new(DatabasePolicy), true);
    // No snapshot endpoint or campaign worker is called.
    let page = stream.read(None, 500).await.unwrap();
    let item = page
        .items
        .iter()
        .find(|i| i.account_id == owner)
        .expect("inviter credit in the same poll");
    assert_eq!(
        (
            item.spent_premium_days,
            item.loyalty_points,
            item.platform_revision
        ),
        (0, 1, 1)
    );
    assert_eq!(
        page.items
            .iter()
            .find(|i| i.account_id == invitee)
            .unwrap()
            .loyalty_points,
        6
    );
    assert!(
        stream
            .read(Some(page.next), 500)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    let credits: i64 = sqlx::query_scalar(
        "SELECT sum(points)::bigint FROM referral_loyalty_credits WHERE account_id=$1",
    )
    .bind(owner)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(credits, 1);
    db.close().await;
}

#[tokio::test]
async fn nwave_mail_backlog_respects_delivery_budget_across_workers() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    for day in 0..2 {
        for n in 0..25 {
            db.campaign
                .email(owner, &format!("backlog{day}-{n}@example.test"), Kind::New)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE referral_email_attempts SET created_at=clock_timestamp()-interval '2 days' WHERE delivered_at IS NULL").execute(&db.pool).await.unwrap();
    }
    let sender = Arc::new(oteryn_notify::CaptureSender::default());
    let first = Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: Some(sender.clone()),
    };
    let second = Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: Some(sender.clone()),
    };
    let (a, b) = tokio::join!(first.process(), second.process());
    a.unwrap();
    b.unwrap();
    assert_eq!(sender.emails.lock().unwrap().len(), 25);
    first.process().await.unwrap();
    assert_eq!(sender.emails.lock().unwrap().len(), 25);
    let other = db.account().await;
    db.campaign
        .email(other, "other@example.test", Kind::New)
        .await
        .unwrap();
    first.process().await.unwrap();
    assert_eq!(sender.emails.lock().unwrap().len(), 26);
    sqlx::query("UPDATE referral_email_attempts SET delivered_at=clock_timestamp()-interval '24 hours 1 second' WHERE inviter_id=$1 AND delivered_at IS NOT NULL").bind(owner).execute(&db.pool).await.unwrap();
    first.process().await.unwrap();
    assert_eq!(sender.emails.lock().unwrap().len(), 51);
    db.close().await;
}

#[tokio::test]
async fn nwave_returning_mail_backlog_respects_monthly_delivery_budget() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    for batch in 0..2 {
        for _ in 0..20 {
            let buddy = db.account().await;
            db.inactive(buddy, 13).await;
            db.campaign
                .email(owner, &db.email(buddy).await, Kind::Returning)
                .await
                .unwrap();
        }
        if batch == 0 {
            sqlx::query("UPDATE referral_email_attempts SET created_at=clock_timestamp()-interval '31 days'").execute(&db.pool).await.unwrap();
        }
    }
    let sender = Arc::new(oteryn_notify::CaptureSender::default());
    let worker = Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: Some(sender.clone()),
    };
    worker.process().await.unwrap();
    worker.process().await.unwrap();
    assert_eq!(sender.emails.lock().unwrap().len(), 20);
    sqlx::query("UPDATE referral_email_attempts SET delivered_at=clock_timestamp()-interval '31 days' WHERE delivered_at IS NOT NULL").execute(&db.pool).await.unwrap();
    worker.process().await.unwrap();
    assert_eq!(sender.emails.lock().unwrap().len(), 40);
    db.close().await;
}

#[tokio::test]
async fn nwave_verification_binds_before_revoking_browser_sessions() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let code = db.campaign.link(owner).await.unwrap();
    let invitee = db.account().await;
    sqlx::query(
        "UPDATE accounts SET status='pending_verification',email_verified_at=NULL WHERE id=$1",
    )
    .bind(invitee)
    .execute(&db.pool)
    .await
    .unwrap();
    attribution_session(&db, Some(invitee), &code.to_string()).await;
    sqlx::query(
        "UPDATE accounts SET status='active',email_verified_at=clock_timestamp() WHERE id=$1",
    )
    .bind(invitee)
    .execute(&db.pool)
    .await
    .unwrap();
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(invitee)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        sessions, 0,
        "verification must still invalidate browser proofs"
    );
    let binding: Option<Uuid> = sqlx::query_scalar(
        "SELECT inviter_id FROM referral_campaign_invitations WHERE invitee_id=$1",
    )
    .bind(invitee)
    .fetch_optional(&db.pool)
    .await
    .unwrap();
    assert_eq!(binding, Some(owner));
    assert_eq!(db.count("starter").await, 1);
    db.buy(invitee, 1).await;
    assert_eq!(db.count("outfit").await, 1);
    db.close().await;
}

#[derive(Debug, Default)]
struct PausedMail {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
impl oteryn_notify::EmailSender for PausedMail {
    fn send<'a>(&'a self, _: &'a oteryn_notify::Email) -> oteryn_notify::NotifyFuture<'a, ()> {
        Box::pin(async move {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(())
        })
    }
}
#[tokio::test]
async fn nwave_smtp_does_not_block_purchase_qualification() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let invitee = db.recruit(owner).await;
    db.fund(invitee).await;
    db.campaign
        .email(owner, "mail-delay@example.test", Kind::New)
        .await
        .unwrap();
    let sender = Arc::new(PausedMail::default());
    let worker = Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: Some(sender.clone()),
    };
    let sending = tokio::spawn(async move { worker.process().await });
    tokio::time::timeout(std::time::Duration::from_secs(5), sender.entered.notified())
        .await
        .unwrap();
    let purchases = db.purchases();
    let raw = db.request(invitee, 1, Uuid::now_v7());
    let purchase =
        tokio::time::timeout(std::time::Duration::from_secs(1), purchases.purchase(&raw)).await;
    sender.release.notify_one();
    sending.await.unwrap().unwrap();
    assert!(
        purchase.is_ok(),
        "SMTP held the referral qualification lock"
    );
    assert!(purchase.unwrap().is_ok());
    assert_eq!(db.count("outfit").await, 1);
    db.close().await;
}

#[derive(Debug)]
struct ConcurrentPurchaseLock {
    pool: PgPool,
    later: Uuid,
    checked: std::sync::atomic::AtomicBool,
}
impl oteryn_store::premium::Accounts for ConcurrentPurchaseLock {
    fn state<'a>(
        &'a self,
        account: Uuid,
        conn: &'a mut PgConnection,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        oteryn_store::premium::AccountState,
                        oteryn_store::premium::Error,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            if account == self.later
                && !self.checked.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                // A competing purchase must see the stream's strongest account
                // lock already held, while qualification remains available.
                let mut purchase = self.pool.begin().await.unwrap();
                let error = sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR KEY SHARE NOWAIT")
                    .bind(account)
                    .execute(&mut *purchase)
                    .await
                    .expect_err(
                        "stream must prepare UPDATE locks before invoking account adapters",
                    );
                assert_eq!(
                    error.as_database_error().unwrap().code().as_deref(),
                    Some("55P03")
                );
                purchase.rollback().await.unwrap();
                let mut purchase = self.pool.begin().await.unwrap();
                let available: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(5600)")
                    .fetch_one(&mut *purchase)
                    .await
                    .unwrap();
                purchase.rollback().await.unwrap();
                assert!(
                    available,
                    "stream retained 5600 while locking the next account"
                );
            }
            oteryn_store::premium::Accounts::state(&DatabasePolicy, account, conn).await
        })
    }
}
#[tokio::test]
async fn nwave_stream_releases_qualification_lock_before_next_account() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let first = db.recruit(owner).await;
    let later = db.recruit(owner).await;
    for account in [first, later] {
        sqlx::query("INSERT INTO premium_authority(account_id) VALUES($1)")
            .bind(account)
            .execute(&db.pool)
            .await
            .unwrap();
    }
    let accounts = Arc::new(ConcurrentPurchaseLock {
        pool: db.pool.clone(),
        later,
        checked: std::sync::atomic::AtomicBool::new(false),
    });
    // Streaming must work with one pool connection; qualification must not
    // request a second connection while retaining the publication transaction.
    let schema = db.schema.clone();
    let single_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(schema)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&std::env::var("PORTAL_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let stream =
        oteryn_store::loyalty::stream::Stream::new(single_pool.clone(), accounts.clone(), true);
    let page = tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(None, 500))
        .await
        .expect("stream must not require a second pool connection")
        .unwrap();
    assert_eq!(page.items.len(), 2);
    assert!(accounts.checked.load(std::sync::atomic::Ordering::SeqCst));
    single_pool.close().await;
    db.close().await;
}

// Wait for the competing transaction to reach a real PostgreSQL lock wait.
async fn wait_for_blocker(pool: &PgPool, blocker: i32) -> i32 {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) LIMIT 1",
            )
            .bind(blocker)
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some(pid) = waiting {
                break pid;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("competing transaction did not reach its lock wait")
}

#[tokio::test]
async fn nwave_first_link_locks_account_before_qualification() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let account = db.account().await;
    let mut purchase = db.pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *purchase)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *purchase)
        .await
        .unwrap();
    let campaign = db.campaign.clone();
    let link = tokio::spawn(async move { campaign.link(account).await });
    let waiting = wait_for_blocker(&db.pool, pid).await;
    let available: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM pg_locks WHERE pid=$1 AND locktype='advisory' AND classid=0 AND objid=5600 AND objsubid=1 AND granted)")
        .bind(waiting).fetch_one(&mut *purchase)
        .await
        .unwrap();
    purchase.commit().await.unwrap();
    link.await.unwrap().unwrap();
    assert!(
        available,
        "first link held 5600 while waiting for the purchase account lock"
    );
    db.close().await;
}

#[derive(Debug)]
struct PausedStreamAccount {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
impl oteryn_store::premium::Accounts for PausedStreamAccount {
    fn state<'a>(
        &'a self,
        account: Uuid,
        conn: &'a mut PgConnection,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        oteryn_store::premium::AccountState,
                        oteryn_store::premium::Error,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let state =
                oteryn_store::premium::Accounts::state(&DatabasePolicy, account, conn).await?;
            self.entered.notify_one();
            self.release.notified().await;
            Ok(state)
        })
    }
}

#[tokio::test]
async fn nwave_stream_creates_authority_before_qualification() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let account = db.account().await;
    sqlx::query("INSERT INTO referral_loyalty_credits(operation_key,account_id,points) VALUES('concurrent-credit',$1,1)")
        .bind(account).execute(&db.pool).await.unwrap();
    let accounts = Arc::new(PausedStreamAccount {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let stream =
        oteryn_store::loyalty::stream::Stream::new(db.pool.clone(), accounts.clone(), true);
    let reading = tokio::spawn(async move { stream.read(None, 500).await });
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        accounts.entered.notified(),
    )
    .await
    .unwrap();
    // A snapshot creates its authority before calling referral_campaign_loyalty.
    let mut snapshot = db.pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *snapshot)
        .await
        .unwrap();
    sqlx::query("INSERT INTO premium_authority(account_id) VALUES($1)")
        .bind(account)
        .execute(&mut *snapshot)
        .await
        .unwrap();
    accounts.release.notify_one();
    let waiting = wait_for_blocker(&db.pool, pid).await;
    let available: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM pg_locks WHERE pid=$1 AND locktype='advisory' AND classid=0 AND objid=5600 AND objsubid=1 AND granted)")
        .bind(waiting).fetch_one(&mut *snapshot)
        .await
        .unwrap();
    snapshot.commit().await.unwrap();
    let page = reading.await.unwrap().unwrap();
    assert_eq!(page.items[0].loyalty_points, 1);
    assert!(
        available,
        "stream held 5600 while awaiting a snapshot authority insertion"
    );
    db.close().await;
}

#[tokio::test]
async fn nwave_stream_locks_existing_authority_before_qualification() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let account = db.account().await;
    sqlx::query("INSERT INTO premium_authority(account_id) VALUES($1)")
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();
    let mut snapshot = db.pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *snapshot)
        .await
        .unwrap();
    sqlx::query("SELECT account_id FROM premium_authority WHERE account_id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *snapshot)
        .await
        .unwrap();
    let stream =
        oteryn_store::loyalty::stream::Stream::new(db.pool.clone(), Arc::new(DatabasePolicy), true);
    let reading = tokio::spawn(async move { stream.read(None, 500).await });
    let waiting = wait_for_blocker(&db.pool, pid).await;
    let available: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM pg_locks WHERE pid=$1 AND locktype='advisory' AND classid=0 AND objid=5600 AND objsubid=1 AND granted)").bind(waiting).fetch_one(&mut *snapshot).await.unwrap();
    snapshot.commit().await.unwrap();
    reading.await.unwrap().unwrap();
    assert!(
        available,
        "stream held 5600 while awaiting an existing authority row"
    );
    db.close().await;
}

#[tokio::test]
async fn nwave_accept_locks_inviter_before_qualification() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let code = db.campaign.link(owner).await.unwrap();
    let invitee = db.account().await;
    let mut purchase = db.pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *purchase)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(owner)
        .execute(&mut *purchase)
        .await
        .unwrap();
    let campaign = db.campaign.clone();
    let accepting = tokio::spawn(async move { campaign.accept(invitee, code).await });
    let waiting = wait_for_blocker(&db.pool, pid).await;
    let available: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM pg_locks WHERE pid=$1 AND locktype='advisory' AND classid=0 AND objid=5600 AND objsubid=1 AND granted)").bind(waiting).fetch_one(&mut *purchase).await.unwrap();
    purchase.commit().await.unwrap();
    accepting.await.unwrap().unwrap();
    assert!(
        available,
        "accept held 5600 while awaiting the inviter account"
    );
    db.close().await;
}

#[tokio::test]
async fn nwave_snapshot_locks_inviter_before_qualification() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let invitee = db.recruit(owner).await;
    sqlx::query("INSERT INTO premium_authority(account_id) VALUES($1)")
        .bind(invitee)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO premium_ledger(request_id,account_id,actor_id,event_type,duration_days,reason_sha256,entitlement_id,lifecycle_revision,delta_seconds,effective_from,effective_until) VALUES($1,$2,$2,'GRANT',6,$3,$4,1,518400,date_trunc('second',now())-interval '7 days',date_trunc('second',now())-interval '1 day')").bind(Uuid::now_v7()).bind(invitee).bind(vec![0u8;32]).bind(Uuid::now_v7()).execute(&db.pool).await.unwrap();
    let mut purchase = db.pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *purchase)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(owner)
        .execute(&mut *purchase)
        .await
        .unwrap();
    let ledger =
        oteryn_store::loyalty::Ledger::new(db.pool.clone(), Arc::new(DatabasePolicy), true);
    let reading = tokio::spawn(async move {
        ledger
            .snapshot(
                invitee,
                "4f1c2a9be07d4c3a8b6e5d4c3b2a1908",
                "0123456789abcdef0123456789abcdef01234567",
            )
            .await
    });
    let waiting = wait_for_blocker(&db.pool, pid).await;
    let available: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM pg_locks WHERE pid=$1 AND locktype='advisory' AND classid=0 AND objid=5600 AND objsubid=1 AND granted)").bind(waiting).fetch_one(&mut *purchase).await.unwrap();
    purchase.commit().await.unwrap();
    reading.await.unwrap().unwrap();
    assert!(
        available,
        "snapshot held 5600 while awaiting the inviter account"
    );
    let points: i64 = sqlx::query_scalar(
        "SELECT sum(points)::bigint FROM referral_loyalty_credits WHERE account_id=$1",
    )
    .bind(owner)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(points, 1);
    db.close().await;
}

#[tokio::test]
async fn nwave_signup_and_email_lock_accounts_before_qualification() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let code = db.campaign.link(owner).await.unwrap();
    let invitee = db.account().await;
    sqlx::query(
        "UPDATE accounts SET status='pending_verification',email_verified_at=NULL WHERE id=$1",
    )
    .bind(invitee)
    .execute(&db.pool)
    .await
    .unwrap();
    attribution_session(&db, Some(invitee), &code.to_string()).await;
    for signup in [true, false] {
        let mut purchase = db.pool.begin().await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *purchase)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(owner)
            .execute(&mut *purchase)
            .await
            .unwrap();
        let campaign = db.campaign.clone();
        let operation = tokio::spawn(async move {
            if signup {
                // An ordered verification caller prepares before taking the
                // invitee lock. The unprepared conflict case is tested below.
                let mut tx = campaign.pool.begin().await.unwrap();
                sqlx::query("SELECT referral_campaign_prepare(ARRAY[$1::uuid,$2::uuid])")
                    .bind(owner)
                    .bind(invitee)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                sqlx::query("UPDATE accounts SET status='active',email_verified_at=clock_timestamp() WHERE id=$1")
                    .bind(invitee).execute(&mut *tx).await.unwrap();
                tx.commit().await.unwrap();
                let bound: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM referral_campaign_invitations WHERE invitee_id=$1)")
                    .bind(invitee).fetch_one(&campaign.pool).await.unwrap();
                assert!(bound);
            } else {
                campaign
                    .email(owner, "new@example.invalid", Kind::New)
                    .await
                    .unwrap();
            }
        });
        let waiting = wait_for_blocker(&db.pool, pid).await;
        let available: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM pg_locks WHERE pid=$1 AND locktype='advisory' AND classid=0 AND objid=5600 AND objsubid=1 AND granted)").bind(waiting).fetch_one(&mut *purchase).await.unwrap();
        purchase.commit().await.unwrap();
        operation.await.unwrap();
        assert!(
            available,
            "signup/email held 5600 while awaiting an account"
        );
    }
    db.close().await;
}

#[tokio::test]
async fn nwave_signup_expanded_preparation_aborts_login_for_retry() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let code = db.campaign.link(owner).await.unwrap();
    let invitee = db.account().await;
    let hash = attribution_session(&db, None, &code.to_string()).await;
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("SELECT referral_campaign_lock(ARRAY[$1::uuid])")
        .bind(invitee)
        .execute(&mut *tx)
        .await
        .unwrap();
    let error = sqlx::query("UPDATE web_sessions SET account_id=$2 WHERE id_hash=$1")
        .bind(&hash)
        .bind(invitee)
        .execute(&mut *tx)
        .await
        .expect_err("login must abort when its prepared account set cannot expand");
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("40001")
    );
    tx.rollback().await.unwrap();
    let account: Option<Uuid> =
        sqlx::query_scalar("SELECT account_id FROM web_sessions WHERE id_hash=$1")
            .bind(&hash)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(account, None);
    let evidence: String =
        sqlx::query_scalar("SELECT data->>'referral.code' FROM web_sessions WHERE id_hash=$1")
            .bind(&hash)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(evidence, code.to_string());
    sqlx::query("UPDATE web_sessions SET account_id=$2 WHERE id_hash=$1")
        .bind(&hash)
        .bind(invitee)
        .execute(&db.pool)
        .await
        .unwrap();
    db.buy(invitee, 1).await;
    assert_eq!(db.count("outfit").await, 1);
    let inviter: Uuid = sqlx::query_scalar(
        "SELECT inviter_id FROM referral_campaign_invitations WHERE invitee_id=$1",
    )
    .bind(invitee)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(inviter, owner);
    assert_eq!(db.count("starter").await, 1);
    db.close().await;
}

#[tokio::test]
async fn nwave_purchase_retries_entire_transaction_and_replays_original_answer() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let invitee = db.recruit(owner).await;
    db.fund(invitee).await;
    // A nontransactional sequence makes only the first qualification fail,
    // after debit and order creation, just like stale inviter discovery.
    sqlx::raw_sql("CREATE SEQUENCE retry_qualification; ALTER FUNCTION referral_campaign_purchase(uuid,integer,timestamptz) RENAME TO original_campaign_purchase;
        CREATE FUNCTION referral_campaign_purchase(a uuid,days integer,paid_at timestamptz) RETURNS void LANGUAGE plpgsql AS $$
        BEGIN
            IF nextval('retry_qualification')=1 THEN
                RAISE EXCEPTION 'simulated expanded inviter set' USING ERRCODE='40001';
            END IF;
            PERFORM original_campaign_purchase(a,days,paid_at);
        END $$;").execute(&db.pool).await.unwrap();
    let raw = db.request(invitee, 1, Uuid::now_v7());
    let purchases = db.purchases();
    let answer = purchases.purchase(&raw).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&answer).unwrap()["result"],
        "ACCEPTED"
    );
    assert_eq!(purchases.purchase(&raw).await.unwrap(), answer);
    let orders: i64 = sqlx::query_scalar("SELECT count(*) FROM store_orders WHERE account_id=$1")
        .bind(invitee)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(orders, 1);
    assert_eq!(db.wallet().balance(invitee).await.unwrap().available, 9975);
    assert_eq!(db.count("outfit").await, 1);
    db.close().await;
}

#[tokio::test]
async fn nwave_transaction_retry_is_bounded_and_only_for_retryable_sqlstates() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    sqlx::raw_sql("CREATE SEQUENCE retry_attempts; CREATE TABLE retry_effects(id integer)")
        .execute(&db.pool)
        .await
        .unwrap();
    for (state, attempts) in [("40001", 3_i64), ("40P01", 3), ("23505", 1), ("55P03", 1)] {
        sqlx::query("ALTER SEQUENCE retry_attempts RESTART")
            .execute(&db.pool)
            .await
            .unwrap();
        let result: Result<(), Error> = oteryn_db::retry::transaction(|| async {
            let mut tx = db.pool.begin().await?;
            sqlx::query("SELECT nextval('retry_attempts')")
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO retry_effects VALUES(1)")
                .execute(&mut *tx)
                .await?;
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "DO $$ BEGIN RAISE EXCEPTION 'test retry' USING ERRCODE='{state}'; END $$"
            )))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        })
        .await;
        assert_eq!(result, Err(Error::Unavailable));
        let actual: i64 = sqlx::query_scalar("SELECT last_value FROM retry_attempts")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(actual, attempts, "SQLSTATE {state}");
        let effects: i64 = sqlx::query_scalar("SELECT count(*) FROM retry_effects")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(effects, 0, "failed transactions must roll back");
    }
    db.close().await;
}

#[tokio::test]
async fn nwave_returning_snapshot_and_stream_prepare_all_fk_targets() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let buddy = db.account().await;
    db.inactive(buddy, 13).await;
    db.campaign
        .email(owner, &db.email(buddy).await, Kind::Returning)
        .await
        .unwrap();
    let snapshot =
        oteryn_store::loyalty::Ledger::new(db.pool.clone(), Arc::new(DatabasePolicy), true);
    snapshot
        .snapshot(buddy, &"a".repeat(32), &"b".repeat(40))
        .await
        .unwrap();
    let stream =
        oteryn_store::loyalty::stream::Stream::new(db.pool.clone(), Arc::new(DatabasePolicy), true);
    let page = stream.read(None, 500).await.unwrap();
    assert!(page.items.iter().any(|item| item.account_id == buddy));
    assert_eq!(page.items.len(), 1);
    let owner_authority: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM premium_authority WHERE account_id=$1)")
            .bind(owner)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(!owner_authority);
    assert_eq!(db.count("outfit").await, 0);
    db.close().await;
}

#[tokio::test]
async fn nwave_snapshot_stream_campaign_and_worker_retry_fresh_transactions() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let code = db.campaign.link(owner).await.unwrap();
    let invitee = db.account().await;
    let pending = db.account().await;
    // Leave evidence for the worker rather than synchronously binding it.
    sqlx::query("UPDATE referral_campaign_settings SET enabled=false")
        .execute(&db.pool)
        .await
        .unwrap();
    attribution_session(&db, Some(pending), &code.to_string()).await;
    sqlx::query("UPDATE referral_campaign_settings SET enabled=true")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::raw_sql("CREATE SEQUENCE retry_lock; ALTER FUNCTION referral_campaign_lock(uuid[]) RENAME TO original_campaign_lock;
        CREATE FUNCTION referral_campaign_lock(ids uuid[]) RETURNS void LANGUAGE plpgsql AS $$
        BEGIN
            IF nextval('retry_lock')=1 THEN
                RAISE EXCEPTION 'test lock discovery failure' USING ERRCODE='40P01';
            END IF;
            PERFORM original_campaign_lock(ids);
        END $$;").execute(&db.pool).await.unwrap();
    let snapshot =
        oteryn_store::loyalty::Ledger::new(db.pool.clone(), Arc::new(DatabasePolicy), true);
    let bytes = snapshot
        .snapshot(invitee, &"a".repeat(32), &"b".repeat(40))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["loyalty_revision"],
        1
    );
    assert_retry_lock_restarted(&db).await;
    let stream =
        oteryn_store::loyalty::stream::Stream::new(db.pool.clone(), Arc::new(DatabasePolicy), true);
    let page = stream.read(None, 500).await.unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].platform_revision, 1);
    assert_retry_lock_restarted(&db).await;
    assert_eq!(db.campaign.link(owner).await.unwrap(), code);
    assert_retry_lock_restarted(&db).await;
    db.campaign
        .email(owner, "retry@example.test", Kind::New)
        .await
        .unwrap();
    assert_retry_lock_restarted(&db).await;
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM referral_email_attempts")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(attempts, 1);
    db.campaign.accept(invitee, code).await.unwrap();
    assert_retry_lock_restarted(&db).await;
    assert_eq!(db.campaign.invitation_kind(code).await.unwrap(), Kind::New);
    let called: bool = sqlx::query_scalar("SELECT is_called FROM retry_lock")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(!called);
    Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: None,
    }
    .process()
    .await
    .unwrap();
    assert_retry_lock_restarted(&db).await;
    let bound: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM referral_campaign_invitations WHERE invitee_id=$1)",
    )
    .bind(pending)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(bound);
    assert_eq!(db.count("starter").await, 2);
    db.close().await;
}

async fn assert_retry_lock_restarted(db: &Database) {
    let attempts: i64 = sqlx::query_scalar("SELECT last_value FROM retry_lock")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(attempts >= 2, "operation did not retry its transaction");
    sqlx::query("ALTER SEQUENCE retry_lock RESTART")
        .execute(&db.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn nwave_policy_read_failure_preserves_worker_attribution() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let code = db.campaign.link(owner).await.unwrap();
    let invitee = db.account().await;
    sqlx::query("UPDATE referral_campaign_settings SET enabled=false")
        .execute(&db.pool)
        .await
        .unwrap();
    let hash = attribution_session(&db, Some(invitee), &code.to_string()).await;
    sqlx::query("UPDATE referral_campaign_settings SET enabled=true")
        .execute(&db.pool)
        .await
        .unwrap();
    // Fail only the eligibility read, after discovery and worker candidate selection.
    sqlx::raw_sql(
        "ALTER TABLE accounts RENAME TO policy_accounts;
        CREATE FUNCTION policy_read_fault() RETURNS boolean LANGUAGE plpgsql AS $$ BEGIN
        IF current_query() LIKE 'SELECT count(*) FROM accounts%' THEN
            RAISE EXCEPTION 'eligibility read temporarily unavailable' USING ERRCODE='57014';
        END IF; RETURN true; END $$;
        CREATE VIEW accounts AS SELECT * FROM policy_accounts WHERE policy_read_fault();",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let worker = Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: None,
    };
    assert_eq!(worker.process().await, Err(Error::Unavailable));
    let evidence: Option<String> =
        sqlx::query_scalar("SELECT data->>'referral.code' FROM web_sessions WHERE id_hash=$1")
            .bind(&hash)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(evidence, Some(code.to_string()));
    sqlx::raw_sql("DROP VIEW accounts; ALTER TABLE policy_accounts RENAME TO accounts;")
        .execute(&db.pool)
        .await
        .unwrap();
    worker.process().await.unwrap();
    db.buy(invitee, 1).await;
    assert_eq!(db.count("outfit").await, 1);
    db.close().await;
}

#[tokio::test]
async fn nwave_legacy_invite_checks_campaign_graph() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let invitee = db.recruit(owner).await;
    let third = db.account().await;
    let reward_actor = db.account().await;
    let service = super::super::Referrals::new(
        db.pool.clone(),
        Flags { enabled: true },
        DatabasePolicy,
        db.wallet(),
        oteryn_notify::Notifications {
            pool: db.pool.clone(),
            accounts: Arc::new(Checks),
            unsubscribe: oteryn_notify::Unsubscribe::new(
                vec![7; 32],
                "https://portal.example.test/unsubscribe".into(),
            )
            .unwrap(),
        },
        super::super::Reward {
            actor: reward_actor,
            amount: 25,
        },
    );
    for (inviter, target) in [(invitee, owner), (third, invitee)] {
        let request = super::super::Invitation {
            id: Uuid::now_v7(),
            inviter,
            invitee: target,
            kind: Kind::New,
            expires_at: time::OffsetDateTime::now_utc() + time::Duration::days(7),
        };
        assert_eq!(service.invite(&request).await, Err(Error::Denied));
    }
    db.close().await;
}

#[tokio::test]
async fn nwave_preparation_prevents_account_and_authority_lock_upgrades_after_5600() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let account = db.account().await;
    sqlx::query("INSERT INTO premium_authority(account_id) VALUES($1)")
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();
    let mut prepared = db.pool.begin().await.unwrap();
    sqlx::query("SELECT referral_campaign_lock(ARRAY[$1::uuid])")
        .bind(account)
        .execute(&mut *prepared)
        .await
        .unwrap();
    for query in [
        "SELECT id FROM accounts WHERE id=$1 FOR KEY SHARE NOWAIT",
        "SELECT account_id FROM premium_authority WHERE account_id=$1 FOR KEY SHARE NOWAIT",
    ] {
        let mut contender = db.pool.begin().await.unwrap();
        let error = sqlx::query(query)
            .bind(account)
            .execute(&mut *contender)
            .await
            .expect_err("preparation must take strongest row locks before 5600");
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some("55P03")
        );
        contender.rollback().await.unwrap();
    }
    prepared.rollback().await.unwrap();
    db.close().await;
}

#[tokio::test]
async fn nwave_verification_contention_preserves_attribution_for_retry() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let code = db.campaign.link(owner).await.unwrap();
    let invitee = db.account().await;
    assert!(owner < invitee);
    sqlx::query(
        "UPDATE accounts SET status='pending_verification',email_verified_at=NULL WHERE id=$1",
    )
    .bind(invitee)
    .execute(&db.pool)
    .await
    .unwrap();
    let hash = attribution_session(&db, Some(invitee), &code.to_string()).await;
    // Invitation submission has locked the older inviter and next needs the invitee.
    let mut invitation = db.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(owner)
        .execute(&mut *invitation)
        .await
        .unwrap();
    let mut verification = db.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout='300ms'")
        .execute(&mut *verification)
        .await
        .unwrap();
    let error = sqlx::query(
        "UPDATE accounts SET status='active',email_verified_at=clock_timestamp() WHERE id=$1",
    )
    .bind(invitee)
    .execute(&mut *verification)
    .await
    .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("40001"),
        "verification must abort for a fresh ordered retry without waiting on the inviter"
    );
    verification.rollback().await.unwrap();
    // The failed verification released the invitee rather than completing a cycle.
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE NOWAIT")
        .bind(invitee)
        .execute(&mut *invitation)
        .await
        .unwrap();
    invitation.commit().await.unwrap();
    let evidence: Option<String> =
        sqlx::query_scalar("SELECT data->>'referral.code' FROM web_sessions WHERE id_hash=$1")
            .bind(hash)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(evidence, Some(code.to_string()));
    sqlx::query(
        "UPDATE accounts SET status='active',email_verified_at=clock_timestamp() WHERE id=$1",
    )
    .bind(invitee)
    .execute(&db.pool)
    .await
    .unwrap();
    db.buy(invitee, 1).await;
    assert_eq!(db.count("starter").await, 1);
    assert_eq!(db.count("outfit").await, 1);
    db.close().await;
}

#[tokio::test]
async fn nwave_session_contention_aborts_login_before_first_purchase() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let code = db.campaign.link(owner).await.unwrap();
    let invitee = db.account().await;
    let hash = attribution_session(&db, None, &code.to_string()).await;
    let mut invitation = db.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(owner)
        .execute(&mut *invitation)
        .await
        .unwrap();
    let mut login = db.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout='300ms'")
        .execute(&mut *login)
        .await
        .unwrap();
    let error = sqlx::query("UPDATE web_sessions SET account_id=$2 WHERE id_hash=$1")
        .bind(&hash)
        .bind(invitee)
        .execute(&mut *login)
        .await
        .expect_err("contention must not commit login without attribution");
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("40001")
    );
    login.rollback().await.unwrap();
    // The login released its invitee lock instead of waiting in reverse order.
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE NOWAIT")
        .bind(invitee)
        .execute(&mut *invitation)
        .await
        .unwrap();
    invitation.commit().await.unwrap();
    let session: (Option<Uuid>, Option<String>) = sqlx::query_as(
        "SELECT account_id,data->>'referral.code' FROM web_sessions WHERE id_hash=$1",
    )
    .bind(&hash)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(session, (None, Some(code.to_string())));
    sqlx::query("UPDATE web_sessions SET account_id=$2 WHERE id_hash=$1")
        .bind(&hash)
        .bind(invitee)
        .execute(&db.pool)
        .await
        .unwrap();
    db.buy(invitee, 1).await;
    assert_eq!(db.count("starter").await, 1);
    assert_eq!(db.count("outfit").await, 1);
    db.close().await;
}

#[derive(Debug)]
struct RejectFirst;
impl oteryn_notify::EmailSender for RejectFirst {
    fn send<'a>(&'a self, email: &'a oteryn_notify::Email) -> oteryn_notify::NotifyFuture<'a, ()> {
        Box::pin(async move {
            if email.recipient == "fail@example.test" {
                Err("recipient refused".into())
            } else {
                Ok(())
            }
        })
    }
}
#[tokio::test]
async fn bzb_referral_delivery_rotates_failed_recipient() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    for recipient in ["fail@example.test", "ready@example.test"] {
        db.campaign
            .email(owner, recipient, Kind::New)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE referral_email_attempts SET created_at=now()-interval '1 day' WHERE invitation_id IN (SELECT id FROM referral_email_invitations WHERE recipient='fail@example.test')").execute(&db.pool).await.unwrap();
    Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: Some(Arc::new(RejectFirst)),
    }
    .process()
    .await
    .unwrap();
    let rows: Vec<(String,bool,i32,bool)> = sqlx::query_as("SELECT i.recipient,a.delivered_at IS NOT NULL,a.delivery_attempts,a.next_attempt_at>clock_timestamp() FROM referral_email_attempts a JOIN referral_email_invitations i ON i.id=a.invitation_id ORDER BY i.recipient").fetch_all(&db.pool).await.unwrap();
    assert_eq!(
        rows,
        vec![
            ("fail@example.test".into(), false, 1, true),
            ("ready@example.test".into(), true, 0, false)
        ]
    );
    db.close().await;
    eprintln!(
        "bzb_referral_delivery_rotates_failed_recipient: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn l6_01_pending_termination_refuses_campaign_rewards() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await else {
        return;
    };
    let account = db.account().await;
    sqlx::query("SELECT referral_campaign_reward('pending-premium',$1,'premium',5)")
        .bind(account)
        .execute(&db.pool)
        .await
        .unwrap();
    let reward: Uuid = sqlx::query_scalar(
        "SELECT id FROM referral_campaign_rewards WHERE operation_key='pending-premium'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();

    sqlx::query("INSERT INTO account_terminations(account_id,scheduled_for) VALUES($1,now()+interval '14 days')").bind(account).execute(&db.pool).await.unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    assert!(
        !DatabasePolicy
            .allowed(&mut tx, account, account, Kind::New, Stage::Statistics)
            .await
            .unwrap()
    );
    sqlx::query("SELECT referral_campaign_reward('terminated-test',$1,'premium',5)")
        .bind(account)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SELECT referral_campaign_reward('terminated-outfit',$1,'outfit',1)")
        .bind(account)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let rewards: i64 =
        sqlx::query_scalar("SELECT count(*) FROM referral_campaign_rewards WHERE account_id=$1 AND operation_key<>'pending-premium'")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(rewards, 0);
    let ledger = oteryn_store::premium::repository::Ledger::new(
        db.pool.clone(),
        Arc::new(DatabasePolicy),
        true,
    );
    let mut tx = db.pool.begin().await.unwrap();
    assert!(ledger.grant_referral_in(&mut tx, reward).await.is_err());
    tx.rollback().await.unwrap();
    Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: None,
    }
    .process()
    .await
    .unwrap();
    let unapplied: bool =
        sqlx::query_scalar("SELECT applied_at IS NULL FROM referral_campaign_rewards WHERE id=$1")
            .bind(reward)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(unapplied);

    db.close().await;
    eprintln!(
        "PG l6_01_pending_termination_refuses_campaign_rewards {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn lock_order_policy_prepares_accounts_before_eligibility_evaluation() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PostgreSQL required for account-order regression");
    let earlier = Uuid::now_v7();
    let later = Uuid::now_v7();
    assert!(earlier < later);
    // Physical order deliberately differs from UUID order. A legal sequential
    // plan must obey the same hierarchy as an index plan.
    for id in [later, earlier] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,$1::text||'@example.invalid','test','active',clock_timestamp(),'en')")
            .bind(id).execute(&db.pool).await.unwrap();
    }
    let mut writer = db.pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(earlier)
        .execute(&mut *writer)
        .await
        .unwrap();
    let pool = db.pool.clone();
    let policy = tokio::spawn(async move {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL enable_indexscan=off")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("SET LOCAL enable_bitmapscan=off")
            .execute(&mut *tx)
            .await
            .unwrap();
        DatabasePolicy
            .allowed(&mut tx, later, earlier, Kind::New, Stage::Invite)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND wait_event_type='Lock')")
                .bind(blocker).fetch_one(&db.pool).await.unwrap();
            if waiting { break; }
            tokio::task::yield_now().await;
        }
    }).await.expect("policy did not reach the observable account wait within 2 seconds");
    sqlx::query("SET LOCAL lock_timeout='250ms'")
        .execute(&mut *writer)
        .await
        .unwrap();
    let later_lock = sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(later)
        .execute(&mut *writer)
        .await;
    writer.rollback().await.unwrap();
    let allowed = tokio::time::timeout(std::time::Duration::from_secs(4), policy)
        .await
        .expect("policy did not finish after account blocker released")
        .unwrap()
        .unwrap();
    db.close().await;
    assert!(
        later_lock.is_ok(),
        "policy retained a later account before waiting for an earlier one: {later_lock:?}"
    );
    assert!(allowed);
}

#[tokio::test]
async fn w3_c06_008_queued_mail_requires_current_invitation_permission() {
    let started = std::time::Instant::now();
    let db = Database::open().await.expect("PostgreSQL required");
    let owner = db.account().await;
    let sender = Arc::new(oteryn_notify::CaptureSender::default());
    let worker = Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: Some(sender.clone()),
    };
    for restriction in [0, 1, 2] {
        db.campaign
            .email(
                owner,
                &format!("restricted{restriction}@example.test"),
                Kind::New,
            )
            .await
            .unwrap();
        match restriction {
            0 => {
                sqlx::query("UPDATE accounts SET email_change_blocked_until=clock_timestamp()+interval '1 day' WHERE id=$1").bind(owner).execute(&db.pool).await.unwrap();
            }
            1 => {
                sqlx::query("INSERT INTO account_terminations(account_id,scheduled_for) VALUES($1,clock_timestamp()+interval '14 days')").bind(owner).execute(&db.pool).await.unwrap();
            }
            _ => {
                sqlx::query("INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES($1,'restriction','active','test',clock_timestamp()-interval '1 minute',clock_timestamp()+interval '1 day',$1)").bind(owner).execute(&db.pool).await.unwrap();
            }
        }
        worker.process().await.unwrap();
        assert_eq!(sender.emails.lock().unwrap().len(), restriction as usize);
        sqlx::query("UPDATE accounts SET email_change_blocked_until='-infinity' WHERE id=$1")
            .bind(owner)
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM account_terminations WHERE account_id=$1")
            .bind(owner)
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM sanctions WHERE account_id=$1")
            .bind(owner)
            .execute(&db.pool)
            .await
            .unwrap();
        worker.process().await.unwrap();
        assert_eq!(
            sender.emails.lock().unwrap().len(),
            restriction as usize + 1
        );
    }
    db.close().await;
    eprintln!(
        "w3_c06_008_queued_mail_requires_current_invitation_permission {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn w3_c06_011_signup_triggers_bound_ancestry() {
    let started = std::time::Instant::now();
    let db = Database::open().await.expect("PostgreSQL required");
    let owner = db.account().await;
    let code = db.campaign.link(owner).await.unwrap();
    // Unique indexed invitee lookups must ignore this unrelated graph.
    sqlx::query("INSERT INTO referral_invitations(id,inviter_id,invitee_id,kind,expires_at,reward_amount,reward_actor,reward_key) SELECT uuidv7(),uuidv7(),uuidv7(),'new',clock_timestamp()+interval '1 day',1,$1,uuidv7() FROM generate_series(1,20000)").bind(owner).execute(&db.pool).await.unwrap();
    let chain: Vec<Uuid> = (0..257).map(|_| Uuid::now_v7()).collect();
    let mut child = owner;
    for parent in &chain {
        sqlx::query("INSERT INTO referral_invitations(id,inviter_id,invitee_id,kind,expires_at,reward_amount,reward_actor,reward_key) VALUES(uuidv7(),$1,$2,'new',clock_timestamp()+interval '1 day',1,$1,uuidv7())").bind(parent).bind(child).execute(&db.pool).await.unwrap();
        child = *parent;
    }
    let invitee = db.account().await;
    assert!(db.campaign.accept(invitee, code).await.is_err());
    attribution_session(&db, Some(invitee), &code.to_string()).await;
    sqlx::query("UPDATE accounts SET email_verified_at=clock_timestamp() WHERE id=$1")
        .bind(invitee)
        .execute(&db.pool)
        .await
        .unwrap();
    let accepted: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM referral_campaign_invitations WHERE invitee_id=$1)",
    )
    .bind(invitee)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(!accepted);
    sqlx::query("DELETE FROM referral_invitations WHERE invitee_id=$1")
        .bind(chain[254])
        .execute(&db.pool)
        .await
        .unwrap();
    let accepted: bool = sqlx::query_scalar("SELECT referral_campaign_signup($1,$2)")
        .bind(invitee)
        .bind(code.to_string())
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(accepted, "within-bound ancestry must remain eligible");
    db.close().await;
    eprintln!(
        "w3_c06_011_signup_triggers_bound_ancestry {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a3_l6_05_legacy_claim_without_qualification_denied() {
    let started = std::time::Instant::now();
    let db = Database::open().await.expect("PostgreSQL required");
    let owner = db.account().await;
    let invitee = db.account().await;
    let reward_actor = db.account().await;
    let service = super::super::Referrals::new(
        db.pool.clone(),
        Flags { enabled: true },
        DatabasePolicy,
        db.wallet(),
        oteryn_notify::Notifications {
            pool: db.pool.clone(),
            accounts: Arc::new(Checks),
            unsubscribe: oteryn_notify::Unsubscribe::new(
                vec![7; 32],
                "https://portal.example.test/unsubscribe".into(),
            )
            .unwrap(),
        },
        super::super::Reward {
            actor: reward_actor,
            amount: 25,
        },
    );

    let invitation = super::super::Invitation {
        id: Uuid::now_v7(),
        inviter: owner,
        invitee,
        kind: Kind::New,
        expires_at: time::OffsetDateTime::now_utc() + time::Duration::days(7),
    };
    service.invite(&invitation).await.unwrap();
    assert_eq!(
        service.claim(invitee, invitation.id).await,
        Err(Error::Denied)
    );
    let entries: i64 = sqlx::query_scalar("SELECT count(*) FROM wallet_entries")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(entries, 0);
    db.close().await;
    eprintln!(
        "PG a3_l6_05_legacy_claim_without_qualification_denied {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test]
async fn disabled_premium_leaves_referral_reward_pending() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open_with_catalog(PREMIUM_CATALOG).await.unwrap();
    let owner = db.account().await;
    let buddy = db.account().await;
    db.inactive(buddy, 13).await;
    db.campaign
        .email(owner, &db.email(buddy).await, Kind::Returning)
        .await
        .unwrap();
    record_premium_purchase(&db.pool, buddy, 30).await;
    let worker = Worker {
        premium_enabled: false,
        campaign: db.campaign.clone(),
        sender: None,
    };
    worker.process().await.unwrap();
    let pending:bool=sqlx::query_scalar("SELECT applied_at IS NULL FROM referral_campaign_rewards WHERE account_id=$1 AND kind='premium'").bind(owner).fetch_one(&db.pool).await.unwrap();
    assert!(pending);
    db.close().await;
}

#[tokio::test]
async fn stalled_mail_enters_backoff_before_job_deadline() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let owner = db.account().await;
    db.campaign
        .email(owner, "stalled@example.test", Kind::New)
        .await
        .unwrap();
    let worker = Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: Some(Arc::new(PausedMail::default())),
    };
    tokio::time::timeout(std::time::Duration::from_secs(12), worker.process())
        .await
        .expect("SMTP attempt exceeded delivery budget")
        .unwrap();
    let deferred:bool=sqlx::query_scalar("SELECT next_attempt_at>now() AND delivered_at IS NULL FROM referral_email_attempts WHERE inviter_id=$1").bind(owner).fetch_one(&db.pool).await.unwrap();
    assert!(deferred);
    db.close().await;
}

#[tokio::test]
async fn failed_premium_batch_does_not_starve_the_next_award() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let blocked = db.account().await;
    let eligible = db.account().await;
    use oteryn_db::outbox::Cleanup;
    sqlx::query("INSERT INTO premium_authority(account_id) VALUES($1)")
        .bind(blocked)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO premium_ledger(request_id,account_id,actor_id,event_type,duration_days,reason_sha256,entitlement_id,lifecycle_revision,delta_seconds,effective_from,effective_until)
                 SELECT uuidv7(),$1,$1,'GRANT',366,decode(repeat('ab',32),'hex'),$2,n,366*86400,date_trunc('second',now()),date_trunc('second',now())+n*interval '366 days'
                 FROM generate_series(1,10) n")
        .bind(blocked).bind(Uuid::now_v7()).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO referral_campaign_rewards(operation_key,account_id,kind,amount,created_at)
                 SELECT 'blocked-' || n,$1,'premium',5,now()-interval '1 day' FROM generate_series(1,100) n
                 UNION ALL SELECT 'eligible',$2,'premium',5,now()")
        .bind(blocked).bind(eligible).execute(&db.pool).await.unwrap();
    let worker = Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: None,
    };
    assert!(worker.clean().await.is_err());
    worker.clean().await.unwrap();
    let applied: bool = sqlx::query_scalar("SELECT applied_at IS NOT NULL FROM referral_campaign_rewards WHERE operation_key='eligible'")
        .fetch_one(&db.pool).await.unwrap();
    assert!(applied);
    db.close().await;
}

#[tokio::test]
async fn overdue_premium_retry_precedes_one_hundred_fresh_awards() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let retry = db.account().await;
    use oteryn_db::outbox::Cleanup;
    sqlx::query("INSERT INTO referral_campaign_rewards(operation_key,account_id,kind,amount,created_at,next_attempt_at)
                 VALUES('retry',$1,'premium',5,now()-interval '1 hour',now()-interval '1 minute')")
        .bind(retry).execute(&db.pool).await.unwrap();
    sqlx::query(
        "WITH recipients AS (
                    INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
                    SELECT uuidv7(),'fresh-' || n || '@example.test','test-only','active',now(),'en'
                    FROM generate_series(1,100) n RETURNING id
                 ) SELECT referral_campaign_reward('fresh-' || id,id,'premium',5) FROM recipients",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    Worker {
        premium_enabled: true,
        campaign: db.campaign.clone(),
        sender: None,
    }
    .clean()
    .await
    .unwrap();
    let applied: (bool, i64) = sqlx::query_as(
        "SELECT bool_or(operation_key='retry' AND applied_at IS NOT NULL),
                                              count(*) FILTER (WHERE applied_at IS NOT NULL)
                                              FROM referral_campaign_rewards",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(applied, (true, 100));
    db.close().await;
}

#[tokio::test]
async fn emailed_invitation_expires_for_browser_and_signup() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let owner = db.account().await;
    let invitee = db.account().await;
    let code: Uuid = sqlx::query_scalar(
        "INSERT INTO referral_email_invitations(inviter_id,recipient,kind,created_at)
         SELECT $1,email,'new',now()-interval '15 days' FROM accounts WHERE id=$2
         RETURNING id",
    )
    .bind(owner)
    .bind(invitee)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        db.campaign.invitation_kind(Uuid::nil()).await,
        Err(Error::Invalid)
    );
    assert_eq!(db.campaign.invitation_kind(code).await, Err(Error::Denied));
    assert_eq!(db.campaign.accept(invitee, code).await, Err(Error::Denied));
    let signup = || {
        sqlx::query_scalar::<_, bool>("SELECT referral_campaign_signup($1,$2)")
            .bind(invitee)
            .bind(code.to_string())
            .fetch_one(&db.pool)
    };
    assert!(!signup().await.unwrap());
    sqlx::query("INSERT INTO referral_email_attempts(invitation_id,inviter_id) VALUES($1,$2)")
        .bind(code)
        .bind(owner)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(db.campaign.invitation_kind(code).await, Ok(Kind::New));
    let writer = db.campaign.begin(&[owner]).await.unwrap();
    let kind = tokio::time::timeout(Duration::from_secs(1), db.campaign.invitation_kind(code))
        .await
        .unwrap();
    assert_eq!(kind, Ok(Kind::New));
    writer.rollback().await.unwrap();
    assert_eq!(db.campaign.accept(owner, code).await, Err(Error::Denied));
    assert!(signup().await.unwrap());
    db.campaign.accept(invitee, code).await.unwrap();
    let rewards: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM referral_campaign_rewards WHERE account_id=$1 AND kind='starter'",
    )
    .bind(invitee)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(rewards, 1);

    // A player accepting the emailed code after signup also supplies exact
    // recipient evidence. A recycled address cannot claim the same invitation.
    let direct = db.account().await;
    let later = db.account().await;
    let original = db.email(direct).await;
    let direct_code: Uuid = sqlx::query_scalar(
        "INSERT INTO referral_email_invitations(inviter_id,recipient,kind,created_at)
         SELECT $1,email,'new',created_at FROM accounts WHERE id=$2 RETURNING id",
    )
    .bind(owner)
    .bind(direct)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    db.campaign.accept(direct, direct_code).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT recipient_account_id FROM referral_email_invitations WHERE id=$1"
        )
        .bind(direct_code)
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        Some(direct)
    );
    sqlx::query("UPDATE accounts SET email='former-recipient@example.test' WHERE id=$1")
        .bind(direct)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE accounts SET email=$2 WHERE id=$1")
        .bind(later)
        .bind(original)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        db.campaign.accept(later, direct_code).await,
        Err(Error::Denied)
    );
    assert!(
        !sqlx::query_scalar::<_, bool>("SELECT referral_campaign_signup($1,$2)")
            .bind(later)
            .bind(direct_code.to_string())
            .fetch_one(&db.pool)
            .await
            .unwrap()
    );
    db.close().await;
}

#[tokio::test]
async fn referral_operations_respect_staff_access_and_show_held_rewards() {
    use oteryn_admin::{
        rbac::Permission,
        web::{PanelConfig, PortalIdentity, StaffIdentity, StaffSession, guarded},
    };
    use oteryn_web::session::BrowserSession;

    #[derive(Clone)]
    struct TestStaff(StaffIdentity);
    impl StaffSession for TestStaff {
        async fn resolve(&self, _: &BrowserSession) -> Option<StaffIdentity> {
            Some(self.0)
        }
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let staff = db.account().await;
    let code = db.campaign.link(staff).await.unwrap();
    let invitee = db.account().await;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key='platform_admin'",
    )
    .bind(staff)
    .execute(&db.pool)
    .await
    .unwrap();
    db.campaign.accept(invitee, code).await.unwrap();
    db.buy(invitee, 1).await;
    let worker = Worker {
        campaign: db.campaign.clone(),
        sender: None,
        premium_enabled: false,
    };
    let endpoint = |account, mfa_satisfied, lang: &str| {
        guarded(
            operations::routes(&worker),
            db.pool.clone(),
            PanelConfig {
                admin_panel: true,
                host: "staff.example.test".into(),
            },
            TestStaff(StaffIdentity {
                account,
                mfa_satisfied,
            }),
            PortalIdentity::configured_from(db.pool.clone(), &|_| None),
            Permission::Access,
        )
        .oneshot(
            Request::get(format!("/admin/referrals?lang={lang}"))
                .header("host", "staff.example.test")
                .body(Body::empty())
                .unwrap(),
        )
    };
    assert_eq!(
        endpoint(invitee, true, "en").await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        endpoint(staff, false, "en").await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        endpoint(staff, true, "fr").await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    for (lang, label) in [
        ("pl", "Wstrzymane nagrody w grze"),
        ("en", "Game entitlements on hold"),
    ] {
        let response = endpoint(staff, true, lang).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = to_bytes(response.into_body(), 8192).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains(&format!("<dt>{label}</dt><dd>2</dd>")));
    }
    db.close().await;
}

#[tokio::test]
async fn referrals_registered_recipient_consumes_submission_quota() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let inviter = db.account().await;
    let recipient = db.account().await;
    let registered = db.email(recipient).await;
    assert_eq!(
        db.campaign.email(inviter, "bad input", Kind::New).await,
        Err(Error::Invalid)
    );
    assert_eq!(
        db.campaign.email(inviter, &registered, Kind::New).await,
        Err(Error::Denied)
    );
    for n in 0..24 {
        db.campaign
            .email(inviter, &format!("valid{n}@example.test"), Kind::New)
            .await
            .unwrap();
    }
    assert_eq!(
        db.campaign
            .email(inviter, "over-quota@example.test", Kind::New)
            .await,
        Err(Error::Denied)
    );
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM referral_email_attempts")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(attempts, 24);
    db.close().await;
}

#[tokio::test]
async fn referrals_http_submission_revalidates_session_after_delivery_write_wait() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let owner = db.account().await;
    let mut layer = oteryn_web::session::SessionLayer::new(db.pool.clone());
    layer.csrf.trusted_origins = vec![db.campaign.origin.clone()];
    let app = web::routes(db.campaign.clone())
        .merge(
            Router::new()
                .route("/test-login/{account}", get(test_login))
                .layer(Extension(db.pool.clone())),
        )
        .layer(axum::middleware::from_fn_with_state(
            layer,
            oteryn_web::session::middleware,
        ));
    for (recipient, revoke, status, count) in [
        ("expired", true, StatusCode::FORBIDDEN, 0),
        ("valid", false, StatusCode::SEE_OTHER, 1),
    ] {
        let login = app
            .clone()
            .oneshot(
                Request::get(format!("/test-login/{owner}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let cookie = login.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let csrf =
            String::from_utf8(to_bytes(login.into_body(), 4096).await.unwrap().to_vec()).unwrap();
        let request = Request::post("/en/account/referrals")
            .header("cookie", cookie)
            .header("origin", &db.campaign.origin)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "kind=new&email={recipient}%40example.test&_csrf={csrf}"
            )))
            .unwrap();
        let mut blocker = db.pool.begin().await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
        sqlx::query("LOCK TABLE referral_email_attempts IN SHARE MODE")
            .execute(&mut *blocker)
            .await
            .unwrap();
        let pending = tokio::spawn(app.clone().oneshot(request));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(&db.root)
            .await
            .unwrap()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        if revoke {
            sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
                .bind(owner)
                .execute(&db.pool)
                .await
                .unwrap();
        }
        blocker.commit().await.unwrap();
        let response = pending.await.unwrap().unwrap();
        let writes: (i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM referral_email_attempts), (SELECT count(*) FROM referral_email_invitations)")
            .fetch_one(&db.pool).await.unwrap();
        assert_eq!(writes, (count, count));
        assert_eq!(response.status(), status);
    }
    db.close().await;
}

#[tokio::test]
async fn referrals_http_link_and_accept_revalidate_after_campaign_lock() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let inviter = db.account().await;
    let mut layer = oteryn_web::session::SessionLayer::new(db.pool.clone());
    layer.csrf.trusted_origins = vec![db.campaign.origin.clone()];
    let app = web::routes(db.campaign.clone())
        .merge(
            Router::new()
                .route("/test-login/{account}", get(test_login))
                .layer(Extension(db.pool.clone())),
        )
        .layer(axum::middleware::from_fn_with_state(
            layer,
            oteryn_web::session::middleware,
        ));
    for create_link in [true, false] {
        let (actor, path, fields) = if create_link {
            (inviter, "/en/account/referrals".into(), "kind=link&email=&")
        } else {
            let code: Uuid =
                sqlx::query_scalar("SELECT code FROM referral_links WHERE account_id=$1")
                    .bind(inviter)
                    .fetch_one(&db.pool)
                    .await
                    .unwrap();
            (db.account().await, format!("/en/referrals/{code}"), "")
        };
        for revoke in [true, false] {
            let login = app
                .clone()
                .oneshot(
                    Request::get(format!("/test-login/{actor}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let cookie = login.headers()["set-cookie"]
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_owned();
            let body = to_bytes(login.into_body(), 4096).await.unwrap();
            let csrf = std::str::from_utf8(&body).unwrap();
            let request = Request::post(&path)
                .header("cookie", cookie)
                .header("origin", &db.campaign.origin)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("{fields}_csrf={csrf}")))
                .unwrap();
            let mut blocker = db.pool.begin().await.unwrap();
            sqlx::query("SELECT pg_advisory_xact_lock(5600)")
                .execute(&mut *blocker)
                .await
                .unwrap();
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *blocker)
                .await
                .unwrap();
            let pending = tokio::spawn(app.clone().oneshot(request));
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while !sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                )
                .bind(pid)
                .fetch_one(&db.root)
                .await
                .unwrap()
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            if revoke {
                sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
                    .bind(actor)
                    .execute(&db.pool)
                    .await
                    .unwrap();
            }
            blocker.rollback().await.unwrap();
            let response = pending.await.unwrap().unwrap();
            let written: bool = sqlx::query_scalar(if create_link {
                "SELECT EXISTS(SELECT 1 FROM referral_links WHERE account_id=$1)"
            } else {
                "SELECT EXISTS(SELECT 1 FROM referral_campaign_invitations WHERE invitee_id=$1)"
            })
            .bind(actor)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            assert_eq!(written, !revoke);
            assert_eq!(
                response.status(),
                if revoke {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::SEE_OTHER
                }
            );
        }
    }
    db.close().await;
}

#[tokio::test]
async fn referrals_browser_continuations_pause_without_saving_attribution() {
    use oteryn_web::register::OnboardingAvailability;

    let db = Database::open().await.expect("PostgreSQL required");
    let owner = db.account().await;
    let returning = db.account().await;
    db.inactive(returning, 13).await;
    db.campaign
        .email(owner, &db.email(returning).await, Kind::Returning)
        .await
        .unwrap();
    let returning_code: Uuid = sqlx::query_scalar(
        "SELECT id FROM referral_email_invitations WHERE inviter_id=$1 AND kind='returning'",
    )
    .bind(owner)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let new_code = db.campaign.link(owner).await.unwrap();
    let app = |login, signup| {
        web::router(db.campaign.clone()).layer(Extension(OnboardingAvailability {
            login,
            verification_delivery: signup,
        }))
    };
    for (lang, code, destination, pause) in [
        ("en", returning_code, "login", "login-paused"),
        ("pl", returning_code, "login", "login-paused"),
        ("en", new_code, "register", "signup-paused"),
        ("pl", new_code, "register", "signup-paused"),
    ] {
        let path = format!("/{lang}/referrals/{code}");
        let on = app(true, true);
        let off = app(destination == "register", false);
        let get = || Request::get(&path).body(Body::empty()).unwrap();
        let response = on.clone().oneshot(get()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let html = String::from_utf8(
            to_bytes(response.into_body(), 32768)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let hint = if destination == "login" {
            "accept-hint-returning"
        } else {
            "accept-hint-new"
        };
        assert!(html.contains(&web::translate(lang, hint).unwrap()));
        let csrf = html
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let submit = |csrf| {
            Request::post(&path)
                .header("cookie", &cookie)
                .header("origin", "https://portal.example.test")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}")))
                .unwrap()
        };
        assert_eq!(
            off.clone().oneshot(submit("bad")).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        for response in [
            off.clone().oneshot(get()).await.unwrap(),
            off.oneshot(submit(csrf)).await.unwrap(),
        ] {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(!response.headers().contains_key("location"));
            let html = String::from_utf8(
                to_bytes(response.into_body(), 32768)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(html.contains(&web::translate(lang, pause).unwrap()));
            assert!(!html.contains("<form"));
        }
        if destination == "login" {
            let account_path = format!("/{lang}/account/referrals");
            for method in ["GET", "POST"] {
                let request = || {
                    Request::builder()
                        .method(method)
                        .uri(&account_path)
                        .header("cookie", &cookie)
                        .header("origin", "https://portal.example.test")
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(Body::from(format!("kind=link&_csrf={csrf}")))
                        .unwrap()
                };
                let paused = app(false, false).oneshot(request()).await.unwrap();
                assert_eq!(paused.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert!(!paused.headers().contains_key("location"));
                let response = on.clone().oneshot(request()).await.unwrap();
                assert_eq!(response.headers()["location"], format!("/{lang}/login"));
            }
        }
        let bearer = cookie.split_once('=').unwrap().1;
        let attribution = || {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT data->>'referral.code' FROM web_sessions WHERE id_hash=sha256(convert_to($1,'UTF8'))",
            )
            .bind(bearer)
            .fetch_one(&db.pool)
        };
        assert_eq!(attribution().await.unwrap(), None);
        for _ in 0..2 {
            let response = on.clone().oneshot(submit(csrf)).await.unwrap();
            assert_eq!(
                response.headers()["location"],
                format!("/{lang}/{destination}")
            );
        }
        assert_eq!(attribution().await.unwrap(), Some(code.to_string()));
    }
    let bearer = format!("{:064x}", returning.as_u128());
    let csrf = "a".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                                  user_agent_summary,csrf_token,authorization_generation)
         SELECT sha256(convert_to($1,'UTF8')),id,now()+interval '1 hour',now()+interval '1 day',
                'fixture',$2,native_security_generation FROM accounts WHERE id=$3",
    )
    .bind(&bearer)
    .bind(&csrf)
    .bind(returning)
    .execute(&db.pool)
    .await
    .unwrap();
    let cookie = format!("{}={bearer}", oteryn_web::session::COOKIE_NAME);
    let path = format!("/pl/referrals/{returning_code}");
    let off = app(false, false);
    let response = off
        .clone()
        .oneshot(
            Request::get(&path)
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(response.into_body(), 32768)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains(&web::translate("pl", "accept-hint").unwrap()));
    let accepted = off
        .oneshot(
            Request::post(&path)
                .header("cookie", &cookie)
                .header("origin", "https://portal.example.test")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(accepted.headers()["location"], "/pl/account/referrals");
    let inviter: Uuid = sqlx::query_scalar(
        "SELECT inviter_id FROM referral_campaign_invitations WHERE invitee_id=$1",
    )
    .bind(returning)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(inviter, owner);
    db.close().await;
}

async fn dispose_referral_mailbox(db: &Database, account: Uuid) -> Uuid {
    let closure: Uuid = sqlx::query_scalar(
        "WITH closed AS (
             UPDATE accounts SET status='closed',password_hash='!closed',
                 email='terminated+' || id::text,email_verified_at=NULL
             WHERE id=$1 RETURNING id
         )
         INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at,disposal_addresses)
         SELECT id,now()-interval '60 days',now()-interval '31 days',now()-interval '31 days',
                ARRAY[sha256(convert_to(lower($2),'UTF8'))] FROM closed RETURNING id",
    )
    .bind(account)
    .bind(db.email(account).await)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT platform_dispose_account($1)")
            .bind(closure)
            .fetch_one(&db.pool)
            .await
            .unwrap()
    );
    closure
}

#[tokio::test]
async fn redeemed_referral_mail_is_disposed_for_browser_and_signup() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let inviter = db.account().await;
    for (locale, signup) in [("en", false), ("pl", true)] {
        let mailbox = format!("{locale}-redeemer@example.test");
        db.campaign
            .email(inviter, &mailbox, Kind::New)
            .await
            .unwrap();
        let code: Uuid =
            sqlx::query_scalar("SELECT id FROM referral_email_invitations WHERE recipient=$1")
                .bind(&mailbox)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        let wrong = db.account().await;
        assert_eq!(db.campaign.accept(wrong, code).await, Err(Error::Denied));
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
             VALUES($1,'test-only',$2,'active',clock_timestamp()) RETURNING id",
        )
        .bind(mailbox)
        .bind(locale)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        if signup {
            assert!(
                sqlx::query_scalar::<_, bool>("SELECT referral_campaign_signup($1,$2)")
                    .bind(account)
                    .bind(code.to_string())
                    .fetch_one(&db.pool)
                    .await
                    .unwrap()
            );
        } else {
            db.campaign.accept(account, code).await.unwrap();
        }
        // Model the address change and elapsed retention age after redemption.
        sqlx::query("UPDATE accounts SET email=$2 WHERE id=$1")
            .bind(account)
            .bind(format!("{locale}-changed@example.test"))
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE referral_email_invitations SET created_at=now()-interval '60 days' WHERE id=$1",
        )
        .bind(code)
        .execute(&db.pool)
        .await
        .unwrap();
        dispose_referral_mailbox(&db, account).await;
        assert!(
            !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM referral_email_invitations WHERE id=$1)
                   OR EXISTS(SELECT FROM referral_email_attempts WHERE invitation_id=$1)",
            )
            .bind(code)
            .fetch_one(&db.pool)
            .await
            .unwrap()
        );
    }
    db.close().await;
}

#[tokio::test]
async fn reissued_new_referral_erases_two_sends_for_one_mailbox_owner() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let inviter = db.account().await;
    for (mailbox, bound) in [
        ("accepted-twice@example.test", true),
        ("legacy-twice@example.test", false),
    ] {
        db.campaign
            .email(inviter, mailbox, Kind::New)
            .await
            .unwrap();
        let code: Uuid = sqlx::query_scalar(
            "UPDATE referral_email_invitations SET created_at=now()-interval '65 days'
             WHERE recipient=$1 RETURNING id",
        )
        .bind(mailbox)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        db.campaign
            .email(inviter, mailbox, Kind::New)
            .await
            .unwrap();
        let owner: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
             VALUES($1,'test-only','en','active',clock_timestamp()) RETURNING id",
        )
        .bind(mailbox)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        if bound {
            db.campaign.accept(owner, code).await.unwrap();
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM referral_email_attempts WHERE invitation_id=$1",
            )
            .bind(code)
            .fetch_one(&db.pool)
            .await
            .unwrap(),
            2
        );
        let closure = dispose_referral_mailbox(&db, owner).await;
        if !bound {
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT platform_erase_legacy_invitations($1,$2,$3)")
                    .bind(closure)
                    .bind(vec![code])
                    .bind(Vec::<Uuid>::new())
                    .fetch_one(&db.pool)
                    .await
                    .unwrap(),
                1
            );
        }
        assert!(
            !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM referral_email_invitations
                    WHERE id=$1 OR recipient=$2 OR recipient_account_id=$3)
                 OR EXISTS(SELECT FROM referral_email_attempts WHERE invitation_id=$1)",
            )
            .bind(code)
            .bind(mailbox)
            .bind(owner)
            .fetch_one(&db.pool)
            .await
            .unwrap()
        );
    }
    db.close().await;
}

#[tokio::test]
async fn reissued_new_referral_keeps_history_shared_by_mailbox_owners() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let inviter = db.account().await;
    let mailbox = "shared-new-referral@example.test";
    db.campaign
        .email(inviter, mailbox, Kind::New)
        .await
        .unwrap();
    let code: Uuid =
        sqlx::query_scalar("SELECT id FROM referral_email_invitations WHERE recipient=$1")
            .bind(mailbox)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let register = || {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
             VALUES($1,'test-only','pl','active',clock_timestamp()) RETURNING id",
        )
        .bind(mailbox)
    };
    let previous = register().fetch_one(&db.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,
             revert_hash,immediate,apply_after,expires_at,revert_until,confirmed_at,applied_at)
         VALUES($1,'primary',$2,'former-new-owner@example.test',sha256(convert_to('confirm','UTF8')),
                sha256(convert_to('revert','UTF8')),true,now(),now(),now(),now(),now())",
    )
    .bind(previous)
    .bind(mailbox)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE accounts SET email='former-new-owner@example.test' WHERE id=$1")
        .bind(previous)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE referral_email_invitations SET created_at=now()-interval '65 days' WHERE id=$1",
    )
    .bind(code)
    .execute(&db.pool)
    .await
    .unwrap();
    db.campaign
        .email(inviter, mailbox, Kind::New)
        .await
        .unwrap();
    let current = register().fetch_one(&db.pool).await.unwrap();
    db.campaign.accept(current, code).await.unwrap();
    let closure = dispose_referral_mailbox(&db, current).await;
    let invalid =
        sqlx::query_scalar::<_, i64>("SELECT platform_erase_legacy_invitations($1,$2,$3)")
            .bind(closure)
            .bind(Vec::<Uuid>::new())
            .bind(Vec::<Uuid>::new())
            .fetch_one(&db.pool)
            .await
            .unwrap_err();
    assert_eq!(
        invalid.as_database_error().unwrap().code().as_deref(),
        Some("22023")
    );
    let attempts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM referral_email_attempts WHERE invitation_id=$1")
            .bind(code)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT platform_erase_legacy_invitations($1,$2,$3)")
            .bind(closure)
            .bind(vec![code])
            .bind(Vec::<Uuid>::new())
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM referral_email_attempts WHERE invitation_id=$1"
        )
        .bind(code)
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        2
    );
    // The originating account still has direct ownership of its sent mail.
    dispose_referral_mailbox(&db, inviter).await;
    assert_eq!(db.campaign.invitation_kind(code).await, Err(Error::Denied));
    db.close().await;
}
