#[path = "maturity_tests.rs"]
mod maturity;

use super::*;
use crate::{AccountState, Reservation, Settlement};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, Default)]
struct TestAuthority(Arc<AtomicBool>);
impl ItemAuthority for TestAuthority {
    async fn cancellation_ready(
        &self,
        _: &mut PgConnection,
        _: &Listing,
    ) -> std::result::Result<bool, Error> {
        Ok(self.0.load(Ordering::SeqCst))
    }

    async fn preflight(
        &self,
        _: &mut PgConnection,
        _: Uuid,
        _: &CreateItem,
    ) -> std::result::Result<bool, Error> {
        Ok(self.0.load(Ordering::SeqCst))
    }
    async fn publication(
        &self,
        _: &mut PgConnection,
        row: &Listing,
    ) -> std::result::Result<Option<Publication>, Error> {
        if !self.0.load(Ordering::SeqCst) {
            return Ok(None);
        }
        Ok(Some(Publication {
            name: "Test sword".into(),
            attributes: vec![],
            escrow_id: (row.form != Form::WantToBuy).then(Uuid::now_v7),
            escrow_receipt_digest: (row.form != Form::WantToBuy).then(|| "a".repeat(64)),
            projection_epoch: "1".into(),
            recovery_generation: "1".into(),
        }))
    }
    async fn current(&self, _: &mut PgConnection, _: &Listing) -> std::result::Result<bool, Error> {
        Ok(self.0.load(Ordering::SeqCst))
    }
    async fn offer_ready(
        &self,
        _: &mut PgConnection,
        _: &Listing,
        _: Uuid,
        _: Uuid,
    ) -> std::result::Result<bool, Error> {
        Ok(self.0.load(Ordering::SeqCst))
    }
}
#[derive(Clone)]
struct TestAccounts;
impl Accounts for TestAccounts {
    async fn state(
        &self,
        _: &mut PgConnection,
        _: Uuid,
    ) -> std::result::Result<Option<AccountState>, Error> {
        Ok(Some(AccountState {
            active: true,
            email_verified: true,
            mfa: true,
            sudo: true,
            bazaar_blocked: false,
        }))
    }
}
#[derive(Clone)]
struct TestFunds;
impl Reservations for TestFunds {
    async fn lock_accounts(
        &self,
        db: &mut PgConnection,
        accounts: &[Uuid],
    ) -> std::result::Result<(), Error> {
        assert!(
            accounts.len() <= 66,
            "financial account lock batch is unbounded"
        );
        sqlx::query("SELECT pg_advisory_xact_lock(600)")
            .execute(db)
            .await?;
        Ok(())
    }
    async fn reserve(
        &self,
        db: &mut PgConnection,
        hold: Reservation,
    ) -> std::result::Result<(), Error> {
        if hold.amount > 100_000 {
            return Err(Error::InsufficientFunds);
        }
        let used: i64 = sqlx::query_scalar(
            "SELECT COALESCE(sum(amount),0)::bigint FROM test_holds WHERE account=$1 AND id<>$2",
        )
        .bind(hold.account)
        .bind(hold.id)
        .fetch_one(&mut *db)
        .await?;
        if used + hold.amount > 100_000 {
            return Err(Error::InsufficientFunds);
        }
        sqlx::query("INSERT INTO test_holds VALUES ($1,$2,$3) ON CONFLICT(id,account) DO UPDATE SET amount=excluded.amount").bind(hold.id).bind(hold.account).bind(hold.amount).execute(db).await?;
        Ok(())
    }
    async fn release(
        &self,
        db: &mut PgConnection,
        id: Uuid,
        account: Uuid,
    ) -> std::result::Result<(), Error> {
        sqlx::query("DELETE FROM test_holds WHERE id=$1 AND account=$2")
            .bind(id)
            .bind(account)
            .execute(db)
            .await?;
        Ok(())
    }
    async fn settle(&self, _: &mut PgConnection, _: &Settlement) -> std::result::Result<(), Error> {
        Err(Error::Denied)
    }
    async fn complete(
        &self,
        _: &mut PgConnection,
        _: &Settlement,
    ) -> std::result::Result<(), Error> {
        Err(Error::Denied)
    }
}
struct Harness {
    admin: PgPool,
    pool: PgPool,
    schema: String,
    api: Items<TestAccounts, TestFunds, TestAuthority>,
    authority: TestAuthority,
    owner: Uuid,
    buyer: Uuid,
}
impl Harness {
    async fn new() -> Result<Option<Self>> {
        let Some((admin, pool, schema)) = open_schema().await? else {
            return Ok(None);
        };
        sqlx::raw_sql(include_str!(
            "../../../../migrations/20261105152830_t57_bazaar_core.sql"
        ))
        .execute(&pool)
        .await?;
        sqlx::raw_sql(include_str!(
            "../../../../migrations/20261129110000_integration_bazaar_listing_deposit.sql"
        ))
        .execute(&pool)
        .await?;
        sqlx::raw_sql(include_str!(
            "../../../../migrations/20261105230103_t60_items.sql"
        ))
        .execute(&pool)
        .await?;
        sqlx::query(
            "CREATE TABLE test_holds(id uuid,account uuid,amount bigint,PRIMARY KEY(id,account))",
        )
        .execute(&pool)
        .await?;
        let authority = TestAuthority::default();
        authority.0.store(true, Ordering::SeqCst);
        let api = Items::new(
            pool.clone(),
            TestAccounts,
            TestFunds,
            authority.clone(),
            ItemFlags { enabled: true },
        );
        Ok(Some(Self {
            admin,
            pool,
            schema,
            api,
            authority,
            owner: Uuid::now_v7(),
            buyer: Uuid::now_v7(),
        }))
    }
    async fn listing(&self, mode: Mode) -> Result<Uuid> {
        let id = self.api.create(self.owner, input(mode)).await?;
        self.api.publish(id, self.owner).await?;
        Ok(id)
    }
    async fn holds(&self) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT COALESCE(sum(amount),0)::bigint FROM test_holds")
                .fetch_one(&self.pool)
                .await?,
        )
    }
    async fn finish(self) -> Result {
        close_schema(self.admin, self.pool, self.schema).await
    }
}
async fn open_schema() -> Result<Option<(PgPool, PgPool, String)>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED item PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(None);
    };
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await?;
    let schema = format!("items_test_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let path = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .after_connect(move |db, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query(AssertSqlSafe(format!("SET search_path TO {path}")))
                    .execute(db)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    Ok(Some((admin, pool, schema)))
}
async fn close_schema(admin: PgPool, pool: PgPool, schema: String) -> Result {
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    Ok(())
}
fn input(mode: Mode) -> CreateItem {
    CreateItem {
        request_id: Uuid::now_v7(),
        mode,
        definition_key: "fixture-sword".into(),
        definition_revision: "v1".into(),
        world_id: Uuid::now_v7(),
        seller_character_id: (mode != Mode::Buy).then(Uuid::now_v7),
        item_instance_id: (mode != Mode::Buy).then(Uuid::now_v7),
        quantity: 2,
        unit_price: if mode == Mode::Offers {
            None
        } else {
            Some(100)
        },
        buy_now_unit_price: None,
        auction_days: (mode == Mode::Auction).then_some(1),
        message: "Synthetic listing".into(),
    }
}

#[test]
fn rejects_bad_input_and_ambiguous_publication() {
    let mut x = input(Mode::Auction);
    assert!(x.validate().is_ok());
    x.quantity = 0;
    assert!(x.validate().is_err());
    x = input(Mode::Fixed);
    x.unit_price = Some(i64::MAX);
    assert!(x.validate().is_err());
    x = input(Mode::Buy);
    x.item_instance_id = Some(Uuid::now_v7());
    assert!(x.validate().is_err());
    let p = Publication {
        name: "Test".into(),
        attributes: vec![],
        escrow_id: None,
        escrow_receipt_digest: None,
        projection_epoch: "01".into(),
        recovery_generation: "1".into(),
    };
    assert!(p.validate(false).is_err());
}
#[tokio::test]
async fn pg_create_replay_and_publish_after_escrow() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let x = input(Mode::Fixed);
    let id = h.api.create(h.owner, x.clone()).await?;
    assert_eq!(h.api.create(h.owner, x.clone()).await?, id);
    let mut changed = x;
    changed.quantity = 3;
    assert!(matches!(
        h.api.create(h.owner, changed).await,
        Err(Error::IdempotencyConflict)
    ));
    assert!(matches!(h.api.view(id).await, Err(Error::NotFound)));
    h.authority.0.store(false, Ordering::SeqCst);
    assert!(matches!(
        h.api.publish(id, h.owner).await,
        Err(Error::Denied)
    ));
    h.authority.0.store(true, Ordering::SeqCst);
    h.api.publish(id, h.owner).await?;
    let view = h.api.view(id).await?;
    assert_eq!((view.quantity, view.unit_price), (2, Some(100)));
    let blocked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM bazaar_item_outbox WHERE dispatch_state='blocked'",
    )
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(blocked, 1);
    h.finish().await
}
#[tokio::test]
async fn pg_negotiated_offer_reserves_stack_and_accepts_once() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let id = h.listing(Mode::Offers).await?;
    assert_eq!(h.api.view(id).await?.unit_price, None);
    let request = Uuid::now_v7();
    let o = h.api.offer(id, h.buyer, 150, request).await?;
    assert_eq!(o.amount, 300);
    assert_eq!(h.holds().await?, 300);
    assert_eq!(h.api.offer(id, h.buyer, 150, request).await?.id, o.id);
    assert!(matches!(
        h.api.accept(id, h.buyer, o.id).await,
        Err(Error::Denied)
    ));
    h.api.accept(id, h.owner, o.id).await?;
    h.api.accept(id, h.owner, o.id).await?;
    assert!(matches!(
        h.api.reject(id, h.owner, o.id).await,
        Err(Error::Denied)
    ));
    let deliveries: i64 =
        sqlx::query_scalar("SELECT count(*) FROM bazaar_item_outbox WHERE step='delivery'")
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(deliveries, 1);
    h.finish().await
}
#[tokio::test]
async fn pg_fixed_price_refuses_self_wrong_amount_and_unfunded_offer() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let id = h.listing(Mode::Fixed).await?;
    assert!(h.api.offer(id, h.owner, 100, Uuid::now_v7()).await.is_err());
    assert!(h.api.offer(id, h.buyer, 99, Uuid::now_v7()).await.is_err());
    let o = h.api.offer(id, h.buyer, 100, Uuid::now_v7()).await?;
    h.api.reject(id, h.owner, o.id).await?;
    assert_eq!(h.holds().await?, 0);
    assert!(h.api.cancel(id, h.owner).await.is_err());
    let expensive = h
        .api
        .create(h.owner, {
            let mut x = input(Mode::Fixed);
            x.unit_price = Some(100_000);
            x
        })
        .await?;
    h.api.publish(expensive, h.owner).await?;
    assert!(matches!(
        h.api
            .offer(expensive, h.buyer, 100_000, Uuid::now_v7())
            .await,
        Err(Error::InsufficientFunds)
    ));
    assert_eq!(h.holds().await?, 0);
    h.finish().await
}
#[tokio::test]
async fn pg_buy_notice_requires_seller_escrow_and_buyer_funding() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let id = h.listing(Mode::Buy).await?;
    let o = h.api.offer(id, h.buyer, 90, Uuid::now_v7()).await?;
    assert_eq!(h.holds().await?, 0);
    h.authority.0.store(false, Ordering::SeqCst);
    assert!(matches!(
        h.api.accept(id, h.owner, o.id).await,
        Err(Error::Denied)
    ));
    assert_eq!(h.holds().await?, 0);
    h.authority.0.store(true, Ordering::SeqCst);
    h.api.accept(id, h.owner, o.id).await?;
    let payer: Uuid = sqlx::query_scalar("SELECT account FROM test_holds")
        .fetch_one(&h.pool)
        .await?;
    assert_eq!(payer, h.owner);
    assert_eq!(h.holds().await?, 180);
    h.finish().await
}
#[tokio::test]
async fn pg_auction_proxy_retry_and_sniping() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let id = h.listing(Mode::Auction).await?;
    let end:OffsetDateTime=sqlx::query_scalar("UPDATE bazaar_listings SET ends_at=clock_timestamp()+interval '1 minute' WHERE id=$1 RETURNING ends_at").bind(id).fetch_one(&h.pool).await?;
    let request = Uuid::now_v7();
    let first = h.api.bid(id, h.buyer, 500, request).await?;
    assert_eq!(first.price, 200);
    assert_eq!(first.ends_at, end + Duration::minutes(5));
    assert_eq!(h.api.bid(id, h.buyer, 500, request).await?, first);
    let other = Uuid::now_v7();
    let second = h.api.bid(id, other, 200, Uuid::now_v7()).await?;
    assert_eq!(second.leader, h.buyer);
    assert_eq!(second.price, 402);
    assert_eq!(h.holds().await?, 1000);
    assert!(h.api.cancel(id, h.owner).await.is_err());
    assert!(h.api.bid(id, h.owner, 900, Uuid::now_v7()).await.is_err());
    h.finish().await
}
#[tokio::test]
async fn pg_buy_now_disabled_after_bid_and_idempotent() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let mut x = input(Mode::Auction);
    x.buy_now_unit_price = Some(500);
    let id = h.api.create(h.owner, x.clone()).await?;
    h.api.publish(id, h.owner).await?;
    let request = Uuid::now_v7();
    h.api.buy_now(id, h.buyer, request).await?;
    h.api.buy_now(id, h.buyer, request).await?;
    assert_eq!(h.holds().await?, 1000);
    x.request_id = Uuid::now_v7();
    let second = h.api.create(h.owner, x).await?;
    h.api.publish(second, h.owner).await?;
    h.api.bid(second, h.buyer, 200, Uuid::now_v7()).await?;
    assert!(
        h.api
            .buy_now(second, Uuid::now_v7(), Uuid::now_v7())
            .await
            .is_err()
    );
    h.finish().await
}
#[tokio::test]
async fn pg_cancel_expire_renew_keep_blocked_compensation() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let id = h.listing(Mode::Fixed).await?;
    h.api.renew(id, h.owner, Uuid::now_v7()).await?;
    h.api.cancel(id, h.owner).await?;
    h.api.cancel(id, h.owner).await?;
    assert!(h.api.view(id).await.is_err());
    let id = h.listing(Mode::Fixed).await?;
    h.api.offer(id, h.buyer, 100, Uuid::now_v7()).await?;
    sqlx::query(
        "UPDATE bazaar_listings SET ends_at=clock_timestamp()-interval '1 second' WHERE id=$1",
    )
    .bind(id)
    .execute(&h.pool)
    .await?;
    h.api.expire(id).await?;
    assert_eq!(h.holds().await?, 0);
    let returns: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM bazaar_item_outbox WHERE step='return' AND dispatch_state='blocked'",
    )
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(returns, 2);
    h.finish().await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_competing_acceptance_commits_one_delivery() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let id = h.listing(Mode::Offers).await?;
    let a = h.api.offer(id, h.buyer, 150, Uuid::now_v7()).await?;
    let b = h.api.offer(id, Uuid::now_v7(), 200, Uuid::now_v7()).await?;
    let (a, b) = tokio::join!(
        h.api.accept(id, h.owner, a.id),
        h.api.accept(id, h.owner, b.id)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let accepted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM bazaar_offers WHERE state='accepted'")
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(accepted, 1);
    assert!([300, 400].contains(&h.holds().await?));
    h.finish().await
}
#[tokio::test]
async fn pg_stale_authority_denies_reads_bids_and_creates() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let id = h.listing(Mode::Auction).await?;
    h.authority.0.store(false, Ordering::SeqCst);
    assert!(matches!(h.api.view(id).await, Err(Error::Denied)));
    assert!(matches!(
        h.api.bid(id, h.buyer, 500, Uuid::now_v7()).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        h.api.create(h.owner, input(Mode::Fixed)).await,
        Err(Error::Denied)
    ));
    assert_eq!(h.holds().await?, 0);
    h.finish().await
}
#[tokio::test]
async fn default_router_is_localized_and_disabled() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    use tower::ServiceExt;
    let response = web::configured_router()
        .oneshot(
            axum::http::Request::builder()
                .uri("/pl/bazaar/items")
                .body(axum::body::Body::empty())?,
        )
        .await?;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    let body = axum::body::to_bytes(response.into_body(), 8192).await?;
    assert!(std::str::from_utf8(&body)?.contains("tymczasowo"));
    Ok(())
}

#[tokio::test]
async fn pg_browser_authenticated_form_success_refusal_and_invalid_input() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    use axum::{
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Request, StatusCode},
    };
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261105155256_t03_accounts.sql"
    ))
    .execute(&h.pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261105144852_t02_web_sessions.sql"
    ))
    .execute(&h.pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261105220221_t08_sessions.sql"
    ))
    .execute(&h.pool)
    .await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../../migrations/20261105160300_t04a_rate_limits.sql"),
        include_str!("../../../../migrations/20261202103000_rate_limit_observed_threshold.sql")
    ))
    .execute(&h.pool)
    .await?;
    sqlx::raw_sql(
        "ALTER TABLE accounts ADD COLUMN native_security_generation bigint NOT NULL DEFAULT 1;
         ALTER TABLE web_sessions ADD COLUMN authorization_generation bigint",
    )
    .execute(&h.pool)
    .await?;
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$1::text||'@example.invalid','fixture','active','en',now())")
        .bind(h.owner).execute(&h.pool).await?;
    let token = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,authorization_generation) SELECT $1,id,now()+interval '1 hour',now()+interval '1 hour','test',$3,native_security_generation FROM accounts WHERE id=$2")
        .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(h.owner).bind(&csrf).execute(&h.pool).await?;
    let api = Items::new(
        h.pool.clone(),
        TestAccounts,
        TestFunds,
        h.authority.clone(),
        ItemFlags { enabled: true },
    );
    let app = web::router(
        api,
        h.pool.clone(),
        oteryn_web::csrf::CsrfConfig {
            trusted_origins: vec!["https://example.test".into()],
            ..Default::default()
        },
    );
    let cookie = format!("{}={token}", oteryn_web::session::COOKIE_NAME);
    let peer = ConnectInfo("127.0.0.1:44000".parse::<std::net::SocketAddr>()?);
    let x = input(Mode::Fixed);
    let form = format!(
        "_csrf={csrf}&request_id={}&mode=fixed&definition_key=fixture-sword&definition_revision=v1&world_id={}&seller_character_id={}&item_instance_id={}&quantity=2&unit_price=100&message=Hello",
        x.request_id,
        x.world_id,
        x.seller_character_id.ok_or("missing character")?,
        x.item_instance_id.ok_or("missing item")?
    );
    let post = |path: &str, body: String| {
        Request::builder()
            .method("POST")
            .uri(path)
            .header("cookie", &cookie)
            .header("origin", "https://example.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .extension(peer)
            .body(Body::from(body))
    };
    let response = app
        .clone()
        .oneshot(post("/en/bazaar/items", form.clone())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()["location"].to_str()?.to_string();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&location)
                .header("cookie", &cookie)
                .extension(peer)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Publish after deposit confirmation"));
    assert!(!html.contains("leader_max"));
    std::fs::create_dir_all("/tmp/t60-ui")?;
    std::fs::write("/tmp/t60-ui/item.html", &html)?;
    let response = app
        .clone()
        .oneshot(post(
            &format!("{location}/offer"),
            format!("_csrf={csrf}&request_id={}&amount=100", Uuid::now_v7()),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let response = app
        .clone()
        .oneshot(post(
            "/en/bazaar/items",
            form.replace("quantity=2", "quantity=0"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let response = app
        .oneshot(post(
            &format!("{location}/publish"),
            format!("_csrf=wrong&request_id={}", Uuid::now_v7()),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    h.finish().await
}

#[tokio::test]
async fn pg_auction_close_freezes_sale_without_payout_or_release() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let listing = h.listing(Mode::Auction).await?;
    h.api.bid(listing, h.buyer, 500, Uuid::now_v7()).await?;
    sqlx::query(
        "UPDATE bazaar_listings SET ends_at=clock_timestamp()-interval '1 second' WHERE id=$1",
    )
    .bind(listing)
    .execute(&h.pool)
    .await?;
    h.api.close_auction(listing).await?;
    let sale: (Uuid, Uuid, i64, i64) = sqlx::query_as(
        "SELECT buyer,seller,gross_amount,fee_amount FROM bazaar_item_sales WHERE listing_id=$1",
    )
    .bind(listing)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(sale, (h.buyer, h.owner, 200, 20));
    assert_eq!(h.holds().await?, 1000);
    assert!(h.api.close_auction(listing).await.is_err());
    assert!(h.api.cancel(listing, h.owner).await.is_err());
    assert!(h.api.expire(listing).await.is_err());
    h.finish().await
}
#[tokio::test]
async fn default_flags_deny_before_database_access() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let pool = PgPoolOptions::new().connect_lazy("postgres://unused@localhost/unused")?;
    let api = Items::new(
        pool,
        TestAccounts,
        TestFunds,
        Unavailable,
        ItemFlags::default(),
    );
    assert!(matches!(
        api.create(Uuid::now_v7(), input(Mode::Fixed)).await,
        Err(Error::Disabled)
    ));
    Ok(())
}

#[tokio::test]
async fn cancellation_without_return_stays_pending_and_keeps_the_same_request() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let listing = h.listing(Mode::Fixed).await?;
    h.authority.0.store(false, Ordering::SeqCst);
    h.api.cancel(listing, h.owner).await?;
    h.api.cancel(listing, h.owner).await?;
    let state: String = sqlx::query_scalar("SELECT state::text FROM bazaar_listings WHERE id=$1")
        .bind(listing)
        .fetch_one(&h.pool)
        .await?;
    assert_eq!(state, "active");
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM bazaar_item_outbox WHERE listing_id=$1 AND step='return'",
    )
    .bind(listing)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(count, 1);
    h.finish().await
}

#[tokio::test]
async fn postgres_item_mutation_replays_survive_changed_custody() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let auction = h.listing(Mode::Auction).await?;
    let bid_key = Uuid::now_v7();
    let bid = h.api.bid(auction, h.buyer, 500, bid_key).await?;
    let fixed = h.listing(Mode::Fixed).await?;
    let offer_key = Uuid::now_v7();
    let offer = h.api.offer(fixed, h.buyer, 100, offer_key).await?;
    let mut buy = input(Mode::Auction);
    buy.buy_now_unit_price = Some(500);
    let buying = h.api.create(h.owner, buy).await?;
    h.api.publish(buying, h.owner).await?;
    let buy_key = Uuid::now_v7();
    h.api.buy_now(buying, h.buyer, buy_key).await?;
    let renew = h.listing(Mode::Fixed).await?;
    let renew_key = Uuid::now_v7();
    h.api.renew(renew, h.owner, renew_key).await?;
    h.authority.0.store(false, Ordering::SeqCst);
    assert_eq!(h.api.bid(auction, h.buyer, 500, bid_key).await?, bid);
    assert!(matches!(
        h.api.bid(auction, h.buyer, 501, bid_key).await,
        Err(Error::IdempotencyConflict)
    ));
    let replay = h.api.offer(fixed, h.buyer, 100, offer_key).await?;
    assert_eq!(
        (replay.id, replay.account, replay.amount),
        (offer.id, offer.account, offer.amount)
    );
    assert!(matches!(
        h.api.offer(fixed, h.buyer, 101, offer_key).await,
        Err(Error::IdempotencyConflict)
    ));
    h.api.buy_now(buying, h.buyer, buy_key).await?;
    h.api.renew(renew, h.owner, renew_key).await?;
    assert!(matches!(
        h.api.buy_now(renew, h.owner, renew_key).await,
        Err(Error::IdempotencyConflict)
    ));
    h.finish().await?;
    eprintln!(
        "postgres_item_mutation_replays_survive_changed_custody: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_many_offer_accounts_have_bounded_admission() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let listing = h.listing(Mode::Fixed).await?;
    for _ in 0..128 {
        h.api
            .offer(listing, Uuid::now_v7(), 100, Uuid::now_v7())
            .await?;
    }
    assert!(matches!(
        h.api
            .offer(listing, Uuid::now_v7(), 100, Uuid::now_v7())
            .await,
        Err(Error::Denied)
    ));
    h.finish().await?;
    eprintln!(
        "postgres_many_offer_accounts_have_bounded_admission: {:?}",
        started.elapsed()
    );
    Ok(())
}
#[tokio::test]
async fn postgres_legacy_offers_release_in_bounded_batches_without_losing_competitors() -> Result {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(h) = Harness::new().await? else {
        return Ok(());
    };
    let listing = h.listing(Mode::Fixed).await?;
    let expiring = h.listing(Mode::Fixed).await?;
    let mut selected = Uuid::nil();
    let mut fail_release = Uuid::nil();
    for listing in [listing, expiring] {
        for index in 0..140 {
            selected = Uuid::now_v7();
            if listing == expiring && index == 70 {
                fail_release = selected;
            }
            let actor = Uuid::now_v7();
            sqlx::query("INSERT INTO bazaar_offers(id,listing_id,account,amount,idempotency_key) VALUES($1,$2,$3,200,$1::text)").bind(selected).bind(listing).bind(actor).execute(&h.pool).await?;
            sqlx::query("INSERT INTO test_holds(id,account,amount) VALUES($1,$2,200)")
                .bind(selected)
                .bind(actor)
                .execute(&h.pool)
                .await?;
        }
    }
    // Choose the last competitor, outside the first bounded page.
    sqlx::raw_sql(AssertSqlSafe(format!("CREATE FUNCTION injected_release_failure() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF OLD.id='{fail_release}'::uuid THEN RAISE EXCEPTION 'injected release failure'; END IF; RETURN OLD; END; $$; CREATE TRIGGER injected_release_failure BEFORE DELETE ON test_holds FOR EACH ROW EXECUTE FUNCTION injected_release_failure()"))).execute(&h.pool).await?;
    assert!(h.api.accept(expiring, h.owner, selected).await.is_err());
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM bazaar_offers WHERE listing_id=$1 AND state='pending'",
    )
    .bind(expiring)
    .fetch_one(&h.pool)
    .await?;
    assert_eq!(pending, 75);
    sqlx::raw_sql("DROP TRIGGER injected_release_failure ON test_holds; DROP FUNCTION injected_release_failure()").execute(&h.pool).await?;
    h.api.accept(expiring, h.owner, selected).await?;
    sqlx::query("UPDATE bazaar_listings SET ends_at=now()-interval '1 second' WHERE id=$1")
        .bind(listing)
        .execute(&h.pool)
        .await?;
    h.api.expire(listing).await?;
    assert_eq!(h.holds().await?, 200);
    let pending: i64 =
        sqlx::query_scalar("SELECT count(*) FROM bazaar_offers WHERE state='pending'")
            .fetch_one(&h.pool)
            .await?;
    assert_eq!(pending, 0);
    h.finish().await?;
    eprintln!(
        "postgres_legacy_offers_release_in_bounded_batches_without_losing_competitors: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_item_bid_revoked_during_wallet_lock_rolls_back() -> Result {
    item_last_wait(false).await
}

#[tokio::test]
async fn postgres_item_accept_revoked_in_second_batch_rolls_back_all_batches() -> Result {
    item_last_wait(true).await
}

async fn item_last_wait(accept: bool) -> Result {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (admin, pool, schema) = open_schema().await?.ok_or("PostgreSQL test URL required")?;
    oteryn_db::migrate(&pool).await?;
    sqlx::query(
        "CREATE TABLE test_holds(id uuid,account uuid,amount bigint,PRIMARY KEY(id,account))",
    )
    .execute(&pool)
    .await?;
    let authority = TestAuthority(Arc::new(AtomicBool::new(true)));
    let api = Items::new(
        pool.clone(),
        TestAccounts,
        TestFunds,
        authority,
        ItemFlags { enabled: true },
    );
    let owner = Uuid::now_v7();
    let buyer = Uuid::now_v7();
    let actor = if accept { owner } else { buyer };
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$1::text||'@example.invalid','fixture','active','en',now())")
        .bind(actor).execute(&pool).await?;
    let mode = if accept { Mode::Fixed } else { Mode::Auction };
    let listing = api.create(owner, input(mode)).await?;
    api.publish(listing, owner).await?;
    let mut offers = Vec::new();
    if accept {
        for _ in 0..crate::bounded::OFFER_BATCH + 2 {
            let offer = Uuid::now_v7();
            let contender = Uuid::now_v7();
            sqlx::query("INSERT INTO bazaar_offers(id,listing_id,account,amount,idempotency_key) VALUES($1,$2,$3,200,$1::text)")
                .bind(offer).bind(listing).bind(contender).execute(&pool).await?;
            sqlx::query("INSERT INTO test_holds VALUES ($1,$2,200)")
                .bind(offer)
                .bind(contender)
                .execute(&pool)
                .await?;
            offers.push(offer);
        }
    }
    let router = super::web::router(
        api,
        pool.clone(),
        oteryn_web::csrf::CsrfConfig {
            trusted_origins: vec!["https://portal.test".into()],
            api_allow_list: vec![],
        },
    );
    let operation = Uuid::now_v7();
    for revoke in [true, false] {
        let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        let csrf = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        let hash = Sha256::digest(token.as_bytes()).to_vec();
        sqlx::query("INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,$2,id,'fixture',now()+interval '1 hour',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$3")
            .bind(&hash).bind(&csrf).bind(actor).execute(&pool).await?;
        let mut blocker = pool.begin().await?;
        if accept {
            sqlx::query("SELECT id FROM bazaar_offers WHERE id=$1 FOR UPDATE")
                .bind(offers[crate::bounded::OFFER_BATCH])
                .execute(&mut *blocker)
                .await?;
        } else {
            sqlx::query("SELECT pg_advisory_xact_lock(600)")
                .execute(&mut *blocker)
                .await?;
        }
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await?;
        let (action, fields) = if accept {
            ("accept", format!("offer_id={}", offers[offers.len() - 1]))
        } else {
            ("bid", "amount=120".into())
        };
        let request = Request::post(format!("/en/bazaar/items/{listing}/{action}"))
            .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                1337,
            ))))
            .header("origin", "https://portal.test")
            .header(
                "cookie",
                format!("{}={token}", oteryn_web::session::COOKIE_NAME),
            )
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&request_id={operation}&{fields}"
            )))?;
        let task = tokio::spawn(router.clone().oneshot(request));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))")
                    .bind(pid).fetch_one(&pool).await?;
                if waiting {
                    break Ok::<_, sqlx::Error>(());
                }
                tokio::task::yield_now().await;
            }
        }).await??;
        if revoke {
            sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
                .bind(hash)
                .execute(&pool)
                .await?;
        }
        blocker.rollback().await?;
        assert_eq!(
            task.await??.status(),
            if revoke {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::SEE_OTHER
            }
        );
        let effect = if accept {
            "SELECT count(*) FROM bazaar_item_sales"
        } else {
            "SELECT count(*) FROM bazaar_bids"
        };
        assert_eq!(
            sqlx::query_scalar::<_, i64>(effect)
                .fetch_one(&pool)
                .await?,
            i64::from(!revoke)
        );
        let expected_holds = match (accept, revoke) {
            (true, true) => i64::try_from(offers.len())?,
            (_, false) => 1,
            (false, true) => 0,
        };
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM test_holds")
                .fetch_one(&pool)
                .await?,
            expected_holds
        );
        if accept {
            assert_eq!(
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM bazaar_offers WHERE state='pending'"
                )
                .fetch_one(&pool)
                .await?,
                if revoke {
                    i64::try_from(offers.len())?
                } else {
                    0
                }
            );
        }
    }
    close_schema(admin, pool, schema).await
}
