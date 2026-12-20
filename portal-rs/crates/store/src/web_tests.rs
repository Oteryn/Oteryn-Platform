#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request as HttpRequest,
};
use oteryn_wallet::{AccountStateReader, AuditHook, TransferBlockCheck};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    async fn new() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED shop PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = oteryn_db::lazy_pool(&url)?;
        let schema = format!("shop_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(8)
            .after_connect(move |c, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(c)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
#[derive(Clone)]
struct Policy;
impl AccountStateReader for Policy {
    async fn state(&self, _: &mut sqlx::PgConnection, _: Uuid) -> oteryn_wallet::AccountState {
        oteryn_wallet::AccountState::Active
    }
}
impl TransferBlockCheck for Policy {
    async fn permission(
        &self,
        _: &mut sqlx::PgConnection,
        _: Uuid,
    ) -> oteryn_wallet::TransferPermission {
        oteryn_wallet::TransferPermission::Allowed
    }
}
impl AuditHook for Policy {
    async fn adjustment(
        &self,
        _: &mut sqlx::PgConnection,
        _: &oteryn_wallet::AdjustmentAudit,
    ) -> bool {
        true
    }
}
impl Access for Policy {
    fn active(&self, _: Uuid) -> FutureResult<'_, bool> {
        Box::pin(async { Ok(true) })
    }
    fn target<'a>(
        &'a self,
        _: &'a mut sqlx::PgConnection,
        _: Uuid,
        _: Uuid,
        _: Uuid,
    ) -> FutureResult<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    fn has_purchase_target(&self, _: Uuid) -> FutureResult<'_, bool> {
        Box::pin(async { Ok(false) })
    }
}
fn domain(pool: PgPool) -> Domain<Policy, Policy, Policy> {
    Domain {
        wallet: oteryn_wallet::Ledger::new(
            pool.clone(),
            oteryn_wallet::WalletFlags { enabled: true },
            Policy,
            Policy,
            Policy,
        ),
        catalog: crate::catalog::CatalogStore::new(
            pool,
            crate::catalog::CatalogFlags { enabled: true },
        ),
        access: Arc::new(Policy),
        purchases: None,
        top_ups: None,
    }
}
fn app(pool: PgPool, backend: Arc<dyn Backend>) -> Router {
    router(
        pool,
        Flags {
            shop: true,
            transfers: true,
            purchases: true,
            top_ups: true,
        },
        backend,
        vec!["https://portal.test".into()],
    )
}
async fn session(pool: &PgPool, account: Uuid) -> Result<(String, String), sqlx::Error> {
    use sha2::{Digest, Sha256};
    let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    let csrf = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    sqlx::query("INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,$3,'test',now()+interval '30 minutes',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$3))")
        .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(&csrf).bind(account).execute(pool).await?;
    Ok((
        format!("{}={token}", oteryn_web::session::COOKIE_NAME),
        csrf,
    ))
}
async fn body(response: Response) -> Result<String, Box<dyn std::error::Error>> {
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 1_000_000).await?.to_vec(),
    )?)
}
fn post_request(
    path: &str,
    cookie: &str,
    body: String,
) -> Result<HttpRequest<Body>, axum::http::Error> {
    HttpRequest::post(path)
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, "https://portal.test")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
}
#[test]
fn strict_amounts_and_default_flags() {
    for input in [
        "",
        "0",
        "-1",
        "01",
        "+1",
        "1.0",
        " 1",
        "9223372036854775808",
    ] {
        assert_eq!(amount(input), Err(Error::Invalid));
    }
    assert_eq!(amount("9223372036854775807"), Ok(i64::MAX));
    let f = Flags::default();
    assert!(!f.shop && !f.transfers && !f.top_ups && !f.purchases);
    for lang in ["pl", "en"] {
        let l = Locale::parse(lang).unwrap();
        for key in [
            "shop",
            "coins",
            "history",
            "transfer",
            "unavailable",
            "invalid",
            "pending",
            "denied",
            "conflict",
            "limited",
        ] {
            assert!(!l.text(key).is_empty());
        }
    }
}
#[tokio::test]
async fn postgres_transfer_success_replay_refusal_and_bad_input() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let sender = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$1::text||'@example.invalid','fixture','active','en',now())")
        .bind(sender).execute(&db.pool).await?;
    let recipient = Uuid::now_v7();
    let d = domain(db.pool.clone());
    let adjustment = Uuid::now_v7();
    d.wallet
        .adjust(adjustment, sender, 50, Uuid::now_v7(), "fixture")
        .await?;
    let app = app(db.pool.clone(), Arc::new(d));
    let (cookie, csrf) = session(&db.pool, sender).await?;
    for (lang, label) in [
        ("pl", "Twój identyfikator do przelewów"),
        ("en", "Your transfer ID"),
    ] {
        let response = app
            .clone()
            .oneshot(
                HttpRequest::get(format!("/{lang}/shop/transfer"))
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = body(response).await?;
        assert!(html.contains(label));
        assert!(html.contains(&format!("value=\"{sender}\" readonly")));
        assert!(html.contains("pattern=\"[0-9a-fA-F]{8}"));
    }
    let key = Uuid::now_v7();
    let form = format!("_csrf={csrf}&operation={key}&recipient={recipient}&amount=20");
    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(post_request("/en/shop/transfer", &cookie, form.clone())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }
    assert_eq!(
        domain(db.pool.clone())
            .wallet
            .balance(sender)
            .await?
            .available,
        30
    );
    assert_eq!(
        domain(db.pool.clone())
            .wallet
            .balance(recipient)
            .await?
            .available,
        20
    );
    for (amount, status) in [
        ("31", StatusCode::FORBIDDEN),
        ("-1", StatusCode::UNPROCESSABLE_ENTITY),
        ("01", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let form = format!(
            "_csrf={csrf}&operation={}&recipient={recipient}&amount={amount}",
            Uuid::now_v7()
        );
        assert_eq!(
            app.clone()
                .oneshot(post_request("/en/shop/transfer", &cookie, form)?)
                .await?
                .status(),
            status
        );
    }
    let response = app
        .clone()
        .oneshot(post_request(
            "/en/shop/transfer",
            &cookie,
            format!("_csrf=bad&operation={key}&recipient={recipient}&amount=20"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let reserve = Uuid::now_v7();
    let release = Uuid::now_v7();
    let d = domain(db.pool.clone());
    d.wallet.reserve(reserve, sender, 11).await?;
    d.wallet.release(release, sender, reserve).await?;
    let stranger = Uuid::now_v7();
    let (stranger_cookie, _) = session(&db.pool, stranger).await?;
    let (recipient_cookie, _) = session(&db.pool, recipient).await?;
    for (cookie, expected) in [
        (
            cookie.clone(),
            vec![
                (key, "-20 / 0"),
                (adjustment, "50 / 0"),
                (reserve, "-11 / 11"),
                (release, "11 / -11"),
            ],
        ),
        (recipient_cookie, vec![(key, "20 / 0")]),
        (stranger_cookie, vec![]),
    ] {
        let response = app
            .clone()
            .oneshot(
                HttpRequest::get("/en/shop/history")
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = body(response).await?;
        for operation in [key, adjustment, reserve, release] {
            let marker = format!("data-wallet-operation=\"{operation}\"");
            if let Some((_, delta)) = expected.iter().find(|(id, _)| *id == operation) {
                let row = html
                    .split_once(&marker)
                    .and_then(|(_, row)| row.split_once("</article>"));
                assert!(
                    row.is_some_and(|(row, _)| row.contains(delta)),
                    "{operation}: {html}"
                );
            } else {
                assert!(!html.contains(&marker), "{operation}");
            }
        }
    }
    let response = app
        .oneshot(
            HttpRequest::get("/en/shop/history")
                .header(header::COOKIE, cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await?;
    assert!(html.contains(&key.to_string()));
    assert!(html.contains("-20"));
    db.close().await
}
#[tokio::test]
async fn postgres_pages_authentication_flags_and_pagination() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    let backend: Arc<dyn Backend> = Arc::new(domain(db.pool.clone()));
    let disabled = router(
        db.pool.clone(),
        Flags::default(),
        backend.clone(),
        Vec::new(),
    );
    assert_eq!(
        disabled
            .oneshot(HttpRequest::get("/en/shop").body(Body::empty())?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let app = app(db.pool.clone(), backend);
    let (cookie, _) = session(&db.pool, account).await?;
    for lang in ["pl", "en"] {
        for path in ["shop", "shop/coins", "shop/history", "shop/transfer"] {
            let response = app
                .clone()
                .oneshot(HttpRequest::get(format!("/{lang}/{path}")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            let response = app
                .clone()
                .oneshot(
                    HttpRequest::get(format!("/{lang}/{path}"))
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let html = body(response).await?;
            assert!(html.contains(&format!("lang=\"{lang}\"")));
            assert!(html.contains("width=device-width"));
        }
    }
    let ledger = domain(db.pool.clone()).wallet;
    let history = |path: String| {
        app.clone().oneshot(
            HttpRequest::get(path)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
    };
    for i in 0..=HISTORY_PAGE_SIZE {
        ledger
            .adjust(Uuid::now_v7(), account, 1, account, "test credit")
            .await?;
        if i + 1 >= HISTORY_PAGE_SIZE {
            let html = body(history("/en/shop/history".into()).await?).await?;
            assert_eq!(
                html.contains("/en/shop/history?before="),
                i == HISTORY_PAGE_SIZE
            );
        }
    }
    let browser = app.layer(axum::middleware::from_fn_with_state(
        oteryn_web::chrome::Shell {
            registry: Default::default(),
            sessions: oteryn_web::session::SessionLayer::new(db.pool.clone()),
        },
        oteryn_web::chrome::middleware,
    ));
    for (lang, message) in [
        ("en", "Check the submitted values."),
        ("pl", "Sprawdź przesłane wartości."),
    ] {
        for query in [
            "before=bad",
            "before=00000000-0000-0000-0000-000000000000",
            "before=019b0760-0000-7000-8000-000000000001&before=019b0760-0000-7000-8000-000000000002",
            "account=other",
        ] {
            for accept in ["*/*", "text/html"] {
                let response = browser
                    .clone()
                    .oneshot(
                        HttpRequest::get(format!("/{lang}/shop/history?{query}"))
                            .header(header::ACCEPT, accept)
                            .header(header::COOKIE, &cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                let html = body(response).await?;
                assert!(html.contains(&format!("lang=\"{lang}\"")));
                assert!(html.contains(message));
            }
        }
    }
    db.close().await
}
#[tokio::test]
async fn postgres_unconfigured_mutations_and_rate_limit_deny() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    let (cookie, csrf) = session(&db.pool, account).await?;
    let app = app(db.pool.clone(), Arc::new(domain(db.pool.clone())));
    let form = format!("_csrf={csrf}&operation={}&package=unknown", Uuid::now_v7());
    assert_eq!(
        app.clone()
            .oneshot(post_request("/en/shop/coins", &cookie, form)?)
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    for _ in 0..9 {
        let _ = app
            .clone()
            .oneshot(post_request(
                "/en/shop/transfer",
                &cookie,
                format!("_csrf={csrf}&amount=bad"),
            )?)
            .await?;
    }
    let response = app
        .oneshot(post_request(
            "/en/shop/transfer",
            &cookie,
            format!("_csrf={csrf}&amount=bad"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()[header::RETRY_AFTER], "60");
    db.close().await
}

impl crate::catalog::CatalogAccess for Policy {
    async fn account_state(
        &self,
        _: Uuid,
        _: &mut sqlx::PgConnection,
    ) -> Result<crate::catalog::AccountState, crate::catalog::Error> {
        Ok(crate::catalog::AccountState::Active)
    }
    async fn permitted(
        &self,
        _: Uuid,
        _: crate::catalog::Action,
        _: &mut sqlx::PgConnection,
    ) -> Result<bool, crate::catalog::Error> {
        Ok(true)
    }
}
impl crate::purchase::Accounts for Policy {
    async fn state(
        &self,
        _: &mut sqlx::PgConnection,
        _: Uuid,
    ) -> Result<crate::purchase::AccountState, crate::purchase::Error> {
        Ok(crate::purchase::AccountState::Active)
    }
}
pub(crate) struct Target {
    pub(crate) character: Uuid,
    pub(crate) world: Uuid,
}
impl Access for Target {
    fn active(&self, _: Uuid) -> FutureResult<'_, bool> {
        Box::pin(async { Ok(true) })
    }
    fn target<'a>(
        &'a self,
        _: &'a mut sqlx::PgConnection,
        _: Uuid,
        character: Uuid,
        world: Uuid,
    ) -> FutureResult<'a, bool> {
        Box::pin(async move { Ok(self.character == character && self.world == world) })
    }
    fn has_purchase_target(&self, _: Uuid) -> FutureResult<'_, bool> {
        Box::pin(async { Ok(true) })
    }
}
const PREMIUM_CATALOG: &[u8] = br#"{"contract_version":1,"offers":[{"offer_key":"premium-time","currency":"COINS","unit_price":"25","max_quantity":1,"purchasable":true,"units":[{"product_id":"oteryn.premium_time","product_version":"1","unit_kind":"PREMIUM_TIME","grant_key":"premium_time","grant_revision":"1","quantity":5}]}]}"#;
const CATALOG: &[u8] = br#"{"contract_version":1,"offers":[{"offer_key":"potion-pack-10","currency":"COINS","unit_price":"250","max_quantity":10,"purchasable":true,"units":[{"product_id":"oteryn.store.item_grant","product_version":"2","unit_kind":"ITEM","grant_key":"item:great_health_potion","grant_revision":"12","quantity":10}]}]}"#;
async fn catalog(
    domain: &Domain<Policy, Policy, Policy>,
) -> Result<String, Box<dyn std::error::Error>> {
    let actor = Uuid::now_v7();
    let revision = domain.catalog.import(CATALOG, actor, &Policy).await?;
    domain.catalog.activate(&revision, actor, &Policy).await?;
    Ok(revision)
}

fn purchase_lookup(key: &str, unit_kinds: &str) -> Option<String> {
    Some(
        match key {
            "OTERYN_SHOP_ENABLED"
            | "OTERYN_LCFA_ENABLED"
            | "OTERYN_PREMIUM_ENABLED"
            | "PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED"
            | "PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED" => "true",
            "OTERYN_LCFA_SOURCE_AUTHORITY" => "shop-roster",
            "PORTAL_LCFA_INTERNAL_IDENTITY" => "shop-roster-peer",
            "PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY" => "shop-test",
            "PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY" => "shop-test-peer",
            "PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS" => unit_kinds,
            "OTERYN_ENV" => "testing",
            "OTERYN_PUBLIC_ORIGIN" => "https://portal.test",
            _ => return None,
        }
        .into(),
    )
}

async fn seed_checkout_roster(
    pool: &PgPool,
    account: Uuid,
    authority: &str,
    name: &str,
) -> Result<(Uuid, Uuid), sqlx::Error> {
    let character = Uuid::now_v7();
    let world = Uuid::now_v7();
    // The snapshot must be covered by this feed watermark even if seeding crosses a second boundary.
    sqlx::query(
        "WITH feed AS (
             UPDATE account_character_feed
             SET highest_epoch='1',watermark_epoch='1',source_authority=$2,
                 complete_through=floor(extract(epoch FROM statement_timestamp()))::bigint,
                 observed_at=floor(extract(epoch FROM statement_timestamp()))::bigint
             WHERE id=1
             RETURNING source_authority,highest_epoch,complete_through
         ), snapshot AS (
             INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,
                 projection_revision,source_observed_at,content_digest)
             SELECT $1,source_authority,highest_epoch,'1',complete_through,decode(repeat('00',32),'hex')
             FROM feed RETURNING account_id
         )
         INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
         SELECT account_id,$3,$4,$5,'AVAILABLE' FROM snapshot",
    )
    .bind(account)
    .bind(authority)
    .bind(character)
    .bind(world)
    .bind(name)
    .execute(pool)
    .await?;
    Ok((character, world))
}

#[tokio::test]
async fn postgres_configured_purchase_flag_controls_offer_form() -> TestResult {
    configured_purchase(CheckoutCase::Flags).await
}

#[tokio::test]
async fn postgres_configured_purchase_refuses_game_only_offer() -> TestResult {
    configured_purchase(CheckoutCase::Item).await
}

#[tokio::test]
async fn postgres_configured_purchase_replays_after_roster_expires() -> TestResult {
    configured_purchase(CheckoutCase::Replay).await
}

#[tokio::test]
async fn postgres_configured_purchase_hides_buy_without_roster_publisher() -> TestResult {
    configured_purchase(CheckoutCase::PublisherMissing).await
}

#[tokio::test]
async fn postgres_configured_purchase_fences_roster_changes() -> TestResult {
    configured_purchase(CheckoutCase::RosterFence).await
}

async fn wait_for_purchase_blocked_by(connection: &mut sqlx::PgConnection) -> TestResult {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
                                AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *connection)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await??;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckoutCase {
    Flags,
    Item,
    Replay,
    PublisherMissing,
    RosterFence,
}

async fn configured_purchase(case: CheckoutCase) -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let buyer = Uuid::now_v7();
    let other = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
         VALUES($1,'store-buyer@example.invalid',now(),'unused-test-hash','active','en'),
               ($2,'store-other@example.invalid',now(),'unused-test-hash','active','en')",
    )
    .bind(buyer)
    .bind(other)
    .execute(&db.pool)
    .await?;
    let domain = domain(db.pool.clone());
    let revision = domain
        .catalog
        .import(PREMIUM_CATALOG, buyer, &Policy)
        .await?;
    domain.catalog.activate(&revision, buyer, &Policy).await?;
    domain
        .wallet
        .adjust(Uuid::now_v7(), buyer, 50, Uuid::now_v7(), "fixture")
        .await?;
    let (cookie, csrf) = session(&db.pool, buyer).await?;
    let roster_source = "roster-test";
    let (character, world) =
        seed_checkout_roster(&db.pool, buyer, roster_source, "Store Buyer").await?;

    let configurations: &[_] = if case == CheckoutCase::Flags {
        &[
            (false, true, true, true, true, true),
            (true, false, true, true, true, true),
            (true, true, false, true, true, true),
            (true, true, true, false, true, true),
            (true, true, true, true, false, true),
            (true, true, true, true, true, false),
            (true, true, true, true, true, true),
        ]
    } else {
        &[(true, true, true, true, true, true)]
    };
    let publisher = case != CheckoutCase::PublisherMissing;
    for &(purchase, delivery, kinds, premium, snapshot, roster) in configurations {
        let settings = crate::purchase::Settings {
            purchase_enabled: purchase,
            delivery_enabled: delivery,
            premium_snapshot_available: snapshot,
            environment: "testing".into(),
            source_authority: "shop-test".into(),
            peer_identity: "shop-test-peer".into(),
            enabled_unit_kinds: match (kinds, case) {
                (true, CheckoutCase::Item) => vec!["PREMIUM_TIME".into(), "ITEM".into()],
                (true, _) => vec!["PREMIUM_TIME".into()],
                (false, _) => vec![],
            },
            ..Default::default()
        };
        let app =
            configured_router_with_topups_from(db.pool.clone(), None, settings, |key| match key {
                "OTERYN_SHOP_ENABLED" => Some("true".into()),
                "OTERYN_PREMIUM_ENABLED" => Some(premium.to_string()),
                "OTERYN_LCFA_ENABLED" => Some(roster.to_string()),
                "PORTAL_LCFA_INTERNAL_IDENTITY" => publisher.then(|| "roster-peer".into()),
                "OTERYN_LCFA_SOURCE_AUTHORITY" => Some(roster_source.into()),
                "OTERYN_PUBLIC_ORIGIN" => Some("https://portal.test".into()),
                _ => None,
            });
        let offered = purchase && delivery && kinds && premium && snapshot && roster && publisher;
        for lang in ["en", "pl"] {
            let response = app
                .clone()
                .oneshot(
                    HttpRequest::get(format!("/{lang}/shop"))
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = body(response).await?;
            assert!(html.contains("<h2>premium-time</h2>"));
            assert_eq!(
                html.contains("name=\"offer\" value=\"premium-time\""),
                offered
            );
        }
        let operation = Uuid::now_v7();
        let form = format!(
            "_csrf={csrf}&operation={operation}&character={character}&world={world}&revision={revision}&offer=premium-time&price=25&quantity=1",
        );
        let request = post_request("/en/shop", &cookie, form.clone())?;
        let response = if offered && case == CheckoutCase::RosterFence {
            // Keep the purchase between ownership validation and its debit.
            let mut catalog_writer = db.pool.begin().await?;
            sqlx::query("SELECT id FROM store_active_catalog WHERE id=1 FOR UPDATE")
                .fetch_one(&mut *catalog_writer)
                .await?;
            let purchase = tokio::spawn(app.clone().oneshot(request));
            wait_for_purchase_blocked_by(&mut catalog_writer).await?;
            // A roster publisher takes this row lock before replacing a snapshot.
            let mut publisher = db.pool.begin().await?;
            let blocked =
                sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR UPDATE NOWAIT")
                    .fetch_one(&mut *publisher)
                    .await;
            assert!(
                matches!(blocked, Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("55P03"))
            );
            publisher.rollback().await?;
            catalog_writer.commit().await?;
            purchase.await??
        } else {
            app.clone().oneshot(request).await?
        };
        assert_eq!(
            response.status(),
            if offered {
                StatusCode::SEE_OTHER
            } else if purchase && delivery && roster {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            }
        );
        assert_eq!(
            domain.wallet.balance(buyer).await?.available,
            if offered { 25 } else { 50 }
        );
        if case == CheckoutCase::Item {
            let item_revision = catalog(&domain).await?;
            let item_operation = Uuid::now_v7();
            let item = format!(
                "_csrf={csrf}&operation={item_operation}&character={character}&world={world}&revision={item_revision}&offer=potion-pack-10&price=250&quantity=1",
            );
            domain
                .wallet
                .adjust(Uuid::now_v7(), buyer, 250, Uuid::now_v7(), "fixture")
                .await?;
            assert_eq!(
                app.clone()
                    .oneshot(post_request("/en/shop", &cookie, item)?)
                    .await?
                    .status(),
                StatusCode::FORBIDDEN,
                "a Game-enabled item quote must be refused on the browser channel",
            );
            assert_eq!(domain.wallet.balance(buyer).await?.available, 275);
            let orders: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM store_orders WHERE purchase_request_id=$1",
            )
            .bind(item_operation)
            .fetch_one(&db.pool)
            .await?;
            assert_eq!(orders, 0);
        }
        if case == CheckoutCase::Replay {
            sqlx::query(
                "UPDATE account_character_feed SET complete_through=complete_through-60 WHERE id=1",
            )
            .execute(&db.pool)
            .await?;
            let (other_cookie, other_csrf) = session(&db.pool, other).await?;
            for (actor_cookie, post, expected) in [
                (&cookie, form.clone(), StatusCode::SEE_OTHER),
                (
                    &cookie,
                    form.replace("price=25", "price=26"),
                    StatusCode::CONFLICT,
                ),
                (
                    &cookie,
                    form.replace(&csrf, "invalid"),
                    StatusCode::FORBIDDEN,
                ),
                (
                    &cookie,
                    form.replace(&operation.to_string(), &Uuid::now_v7().to_string()),
                    StatusCode::FORBIDDEN,
                ),
                (
                    &other_cookie,
                    form.replace(&csrf, &other_csrf),
                    StatusCode::FORBIDDEN,
                ),
            ] {
                let response = app
                    .clone()
                    .oneshot(post_request("/en/shop", actor_cookie, post)?)
                    .await?;
                assert_eq!(response.status(), expected);
            }
            for lang in ["en", "pl"] {
                let response = app
                    .clone()
                    .oneshot(
                        HttpRequest::get(format!("/{lang}/shop"))
                            .header(header::COOKIE, &cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                let html = body(response).await?;
                assert!(html.contains("<h2>premium-time</h2>"));
                assert!(!html.contains("name=\"offer\" value=\"premium-time\""));
            }
            let orders: i64 = sqlx::query_scalar("SELECT count(*) FROM store_orders")
                .fetch_one(&db.pool)
                .await?;
            assert_eq!(orders, 1);
            assert_eq!(domain.wallet.balance(buyer).await?.available, 25);
        }
        if offered && case == CheckoutCase::RosterFence {
            // The publisher wins the fence first. The purchase must read its
            // committed removal after the wait.
            let mut publisher = db.pool.begin().await?;
            sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR UPDATE")
                .fetch_one(&mut *publisher)
                .await?;
            sqlx::query("DELETE FROM account_characters WHERE account_id=$1")
                .bind(buyer)
                .execute(&mut *publisher)
                .await?;
            let fresh = Uuid::now_v7();
            let request = post_request(
                "/pl/shop",
                &cookie,
                form.replace(&operation.to_string(), &fresh.to_string()),
            )?;
            let purchase = tokio::spawn(app.clone().oneshot(request));
            wait_for_purchase_blocked_by(&mut publisher).await?;
            publisher.commit().await?;
            assert_eq!(purchase.await??.status(), StatusCode::FORBIDDEN);
            assert!(
                !sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT FROM store_purchase_requests WHERE purchase_request_id=$1)",
                )
                .bind(fresh)
                .fetch_one(&db.pool)
                .await?
            );
            assert_eq!(domain.wallet.balance(buyer).await?.available, 25);
        }
        if offered && case == CheckoutCase::Flags {
            // The purchase has committed. Simulate a lost redirect and an expired feed.
            sqlx::query(
                "UPDATE account_character_feed SET complete_through=complete_through-30 WHERE id=1",
            )
            .execute(&db.pool)
            .await?;
            let retry = app
                .clone()
                .oneshot(post_request("/en/shop", &cookie, form.clone())?)
                .await?;
            assert_eq!(retry.status(), StatusCode::SEE_OTHER);
            assert_eq!(retry.headers()[header::LOCATION], "/en/shop/history");

            sqlx::query(
                "UPDATE account_character_feed SET complete_through=observed_at WHERE id=1",
            )
            .execute(&db.pool)
            .await?;
            sqlx::query("DELETE FROM account_characters WHERE account_id=$1")
                .bind(buyer)
                .execute(&db.pool)
                .await?;
            let (other_cookie, other_csrf) = session(&db.pool, other).await?;
            for (cookie, body, expected) in [
                (&cookie, form.clone(), StatusCode::SEE_OTHER),
                (
                    &cookie,
                    form.replace(&operation.to_string(), &Uuid::now_v7().to_string()),
                    StatusCode::FORBIDDEN,
                ),
                (
                    &cookie,
                    form.replace("price=25", "price=26"),
                    StatusCode::CONFLICT,
                ),
                (
                    &other_cookie,
                    form.replace(&csrf, &other_csrf),
                    StatusCode::FORBIDDEN,
                ),
                (
                    &cookie,
                    form.replace(&csrf, "invalid"),
                    StatusCode::FORBIDDEN,
                ),
            ] {
                let response = app
                    .clone()
                    .oneshot(post_request("/en/shop", cookie, body)?)
                    .await?;
                assert_eq!(response.status(), expected);
            }
            assert_eq!(domain.wallet.balance(buyer).await?.available, 25);
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM store_orders")
                    .fetch_one(&db.pool)
                    .await?,
                1
            );
        }
    }
    db.close().await
}

#[tokio::test]
async fn postgres_purchase_uses_quote_ownership_and_domain_idempotency() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let buyer = Uuid::now_v7();
    let character = Uuid::now_v7();
    let world = Uuid::now_v7();
    let mut d = domain(db.pool.clone());
    let revision = catalog(&d).await?;
    d.wallet
        .adjust(Uuid::now_v7(), buyer, 1000, Uuid::now_v7(), "fixture")
        .await?;
    d.access = Arc::new(Target { character, world });
    d.purchases = Some(Arc::new(
        crate::purchase::Purchases::new(
            db.pool.clone(),
            crate::purchase::Settings {
                purchase_enabled: true,
                delivery_enabled: true,
                environment: "testing".into(),
                source_authority: "shop-test".into(),
                peer_identity: "shop-test-peer".into(),
                enabled_unit_kinds: vec!["ITEM".into()],
                ..Default::default()
            },
            domain(db.pool.clone()).wallet,
            Policy,
            crate::premium::repository::Ledger::new(
                db.pool.clone(),
                std::sync::Arc::new(crate::loyalty::stream::http::DatabaseAccounts),
                false,
            ),
        )
        .with_browser_item_offers(),
    ));
    let app = app(db.pool.clone(), Arc::new(d));
    let malformed_buyer = Uuid::now_v7();
    let wallet = domain(db.pool.clone()).wallet;
    wallet
        .adjust(
            Uuid::now_v7(),
            malformed_buyer,
            1000,
            Uuid::now_v7(),
            "fixture",
        )
        .await?;
    let (malformed_cookie, malformed_csrf) = session(&db.pool, malformed_buyer).await?;
    let character_input = character.to_string();
    let world_input = world.to_string();
    let snapshot = || {
        sqlx::query_as::<_, (i64, i64, i64, i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM store_purchase_requests),
                    (SELECT count(*) FROM store_orders),
                    (SELECT count(*) FROM wallet_operations),
                    (SELECT count(*) FROM wallet_entries),
                    (SELECT count(*) FROM store_fulfilment_units),
                    (SELECT count(*) FROM store_operations)",
        )
        .fetch_one(&db.pool)
    };
    let baseline = snapshot().await?;
    for (field, invalid_value) in [
        ("operation", "invalid"),
        ("character", "invalid"),
        ("world", "invalid"),
        ("revision", "invalid"),
        ("offer", ""),
        ("price", "-1"),
        ("quantity", "invalid"),
        ("quantity", "101"),
    ] {
        let operation = Uuid::now_v7().to_string();
        let fields = [
            ("_csrf", malformed_csrf.as_str()),
            ("operation", operation.as_str()),
            ("character", character_input.as_str()),
            ("world", world_input.as_str()),
            ("revision", revision.as_str()),
            ("offer", "potion-pack-10"),
            ("price", "250"),
            ("quantity", "1"),
        ];
        let encoded = serde_urlencoded::to_string(
            fields.map(|(name, value)| (name, if name == field { invalid_value } else { value })),
        )?;
        let response = app
            .clone()
            .oneshot(post_request("/en/shop", &malformed_cookie, encoded)?)
            .await?;
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{field}"
        );
        assert!(
            body(response)
                .await?
                .contains("Check the submitted values.")
        );
        assert_eq!(
            snapshot().await?,
            baseline,
            "{field} changed purchase state"
        );
        assert_eq!(wallet.balance(malformed_buyer).await?.available, 1000);
    }

    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES
         ($1,'order-owner@example.invalid',now(),'unused-test-hash','active','en'),
         ($2,'order-other@example.invalid',now(),'unused-test-hash','active','en')",
    )
    .bind(buyer)
    .bind(malformed_buyer)
    .execute(&db.pool)
    .await?;
    let (cookie, csrf) = session(&db.pool, buyer).await?;
    let key = Uuid::now_v7();
    let form = format!(
        "_csrf={csrf}&operation={key}&character={character}&world={world}&revision={revision}&offer=potion-pack-10&price=250&quantity=1"
    );
    for _ in 0..2 {
        assert_eq!(
            app.clone()
                .oneshot(post_request("/en/shop", &cookie, form.clone())?)
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
    }
    assert_eq!(
        domain(db.pool.clone())
            .wallet
            .balance(buyer)
            .await?
            .available,
        750
    );
    let (other_cookie, _) = session(&db.pool, Uuid::now_v7()).await?;
    let operation: Uuid = sqlx::query_scalar("SELECT operation_id FROM store_operations")
        .fetch_one(&db.pool)
        .await?;
    for (cookie, visible) in [(&cookie, true), (&other_cookie, false)] {
        let response = app
            .clone()
            .oneshot(
                HttpRequest::get("/en/shop/history")
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = body(response).await?;
        assert_eq!(html.contains("-250 / 0"), visible);
        assert_eq!(html.contains("Awaiting Game delivery"), visible);
        assert_eq!(html.contains(&operation.to_string()), visible);
    }
    let response = app
        .clone()
        .oneshot(post_request(
            "/en/shop",
            &cookie,
            form.replace("quantity=1", "quantity=2"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let wrong = form
        .replace(&key.to_string(), &Uuid::now_v7().to_string())
        .replace(&character.to_string(), &Uuid::now_v7().to_string());
    assert_eq!(
        app.clone()
            .oneshot(post_request("/en/shop", &cookie, wrong)?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let stale = form
        .replace(&key.to_string(), &Uuid::now_v7().to_string())
        .replace(&revision, &"a".repeat(64));
    assert_eq!(
        app.clone()
            .oneshot(post_request("/en/shop", &cookie, stale)?)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    let (entitlement, digest): (Uuid, String) = sqlx::query_as(
        "SELECT entitlement_id, binding_digest FROM store_operations WHERE operation_id = $1",
    )
    .bind(operation)
    .fetch_one(&db.pool)
    .await?;
    let order_id: Uuid = sqlx::query_scalar("SELECT order_id FROM store_orders")
        .fetch_one(&db.pool)
        .await?;
    let detail_path = format!("/en/account/store-orders/{order_id}");
    let order_app = crate::web_orders::routes(db.pool.clone()).layer(Extension(
        oteryn_ui::Registry::default().chrome("en", &detail_path, oteryn_ui::Account::Anonymous),
    ));
    let detail = |path: &str, cookie: &str| {
        order_app.clone().oneshot(
            HttpRequest::get(path)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
    };
    let list = "/en/account/store-orders";
    assert!(
        body(detail(list, &cookie).await?)
            .await?
            .contains("Order status: Awaiting delivery")
    );
    assert!(
        !body(detail(list, &malformed_cookie).await?)
            .await?
            .contains(&order_id.to_string())
    );
    let pending = detail(&detail_path, &cookie).await?;
    assert_eq!(pending.status(), StatusCode::OK);
    assert!(body(pending).await?.contains("<p>Awaiting delivery</p>"));
    assert_eq!(
        detail(&detail_path, &malformed_cookie).await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        detail("/en/account/store-orders/invalid", &cookie)
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    use oteryn_internal_api::canonical::{self, Value};
    let mut receipt: Value = serde_json::from_str(include_str!(
        "../../../../docs/contracts/fixtures/store-wire-v1/receipt.deliver-item.committed.json"
    ))?;
    let Value::Object(fields) = &mut receipt else {
        panic!("expected receipt object");
    };
    for (key, value) in fields {
        let replacement = match key.as_str() {
            "operation_id" => operation.to_string(),
            "account_id" => buyer.to_string(),
            "entitlement_id" => entitlement.to_string(),
            "binding_digest" => digest.clone(),
            _ => continue,
        };
        *value = Value::String(replacement);
    }
    let receipt = canonical::encode(&receipt)?;
    let delivery = crate::delivery::Delivery::new(
        db.pool.clone(),
        crate::purchase::Settings {
            delivery_enabled: true,
            environment: "testing".into(),
            source_authority: "oteryn-game/store-consumer".into(),
            peer_identity: "shop-test-peer".into(),
            ..Default::default()
        },
    );
    for _ in 0..2 {
        delivery.receipt(&receipt).await?;
    }
    let history = || {
        app.clone().oneshot(
            HttpRequest::get("/en/shop/history")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
    };
    assert!(
        body(history().await?)
            .await?
            .contains("Awaiting Game claim")
    );
    let claim_pending = detail(&detail_path, &cookie).await?;
    assert_eq!(claim_pending.status(), StatusCode::OK);
    let claim_pending = body(claim_pending).await?;
    let mut restore = db.pool.begin().await?;
    assert_eq!(
        delivery
            .reopen_in(&mut restore, Uuid::now_v7(), 7, 8)
            .await?,
        1
    );
    restore.commit().await?;
    assert!(matches!(
        delivery.receipt(&receipt).await,
        Err(crate::delivery::Error::Conflict)
    ));
    let reopened = body(history().await?).await?;
    assert!(reopened.contains("Awaiting Game reconciliation after restore"));
    assert!(reopened.contains(&operation.to_string()));
    assert!(!reopened.contains("Awaiting Game claim"));
    let reopened_detail = detail(&detail_path, &cookie).await?;
    assert_eq!(reopened_detail.status(), StatusCode::OK);
    let reopened_detail = body(reopened_detail).await?;
    assert_eq!(
        (
            claim_pending.contains("<p>Claim pending</p>"),
            reopened_detail.contains("<p>Awaiting Game reconciliation after restore</p>"),
        ),
        (true, true),
        "pending claim and reopened operation must take precedence on order detail"
    );
    assert!(!claim_pending.contains("<p>Delivered</p>"));
    assert!(reopened_detail.contains("Order status: Awaiting Game reconciliation after restore"));
    assert!(!reopened_detail.contains("<p>Awaiting delivery</p>"));
    let invalid = form.replace("quantity=1", "quantity=0");
    assert_eq!(
        app.oneshot(post_request("/en/shop", &cookie, invalid)?)
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        domain(db.pool.clone())
            .wallet
            .balance(buyer)
            .await?
            .available,
        750
    );
    db.close().await
}

#[derive(Default)]
struct TestTopUps(tokio::sync::Mutex<std::collections::HashMap<Uuid, (Uuid, String, Uuid)>>);
impl TopUps for TestTopUps {
    fn packages(&self) -> Vec<Package> {
        vec![Package {
            key: "fixture".into(),
            coins: 100,
            minor_units: 250,
            currency: "PLN".into(),
        }]
    }
    fn create(&self, account: Uuid, operation: Uuid, package: String) -> FutureResult<'_, Uuid> {
        Box::pin(async move {
            let mut records = self.0.lock().await;
            if let Some((a, p, id)) = records.get(&operation) {
                return if *a == account && *p == package {
                    Ok(*id)
                } else {
                    Err(Error::Conflict)
                };
            }
            if package != "fixture" {
                return Err(Error::Invalid);
            }
            let id = Uuid::now_v7();
            records.insert(operation, (account, package, id));
            Ok(id)
        })
    }
}
#[tokio::test]
async fn postgres_topup_pending_replay_and_no_browser_credit() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let buyer = Uuid::now_v7();
    let mut d = domain(db.pool.clone());
    let topups = Arc::new(TestTopUps::default());
    d.top_ups = Some(topups.clone());
    let app = app(db.pool.clone(), Arc::new(d));
    let (cookie, csrf) = session(&db.pool, buyer).await?;
    let key = Uuid::now_v7();
    let form = format!("_csrf={csrf}&operation={key}&package=fixture");
    let first = app
        .clone()
        .oneshot(post_request("/en/shop/coins", &cookie, form.clone())?)
        .await?;
    assert_eq!(first.status(), StatusCode::OK);
    let first = body(first).await?;
    assert!(first.contains("Payment pending"));
    let second = body(
        app.clone()
            .oneshot(post_request("/en/shop/coins", &cookie, form.clone())?)
            .await?,
    )
    .await?;
    assert_eq!(first, second);
    assert_eq!(topups.0.lock().await.len(), 1);
    assert_eq!(
        domain(db.pool.clone())
            .wallet
            .balance(buyer)
            .await?
            .available,
        0
    );
    for suffix in ["&amount=1", "&account=other", "&package=other"] {
        assert_eq!(
            app.clone()
                .oneshot(post_request(
                    "/en/shop/coins",
                    &cookie,
                    format!("{form}{suffix}")
                )?)
                .await?
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    db.close().await
}

#[tokio::test]
#[ignore = "requires Chromium and PORTAL_BROWSER_MODULES"]
async fn postgres_browser_at_360px() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$1::text||'@example.invalid','fixture','active','en',now())")
        .bind(account).execute(&db.pool).await?;
    let recipient = Uuid::now_v7();
    let mut d = domain(db.pool.clone());
    d.wallet
        .adjust(
            Uuid::now_v7(),
            account,
            50,
            Uuid::now_v7(),
            "browser-fixture",
        )
        .await?;
    catalog(&d).await?;
    d.top_ups = Some(Arc::new(TestTopUps::default()));
    let (cookie, _) = session(&db.pool, account).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let app = router(
        db.pool.clone(),
        Flags {
            shop: true,
            transfers: true,
            top_ups: true,
            purchases: true,
        },
        Arc::new(d),
        vec![format!("http://{address}")],
    )
    .route(
        "/static/css/tokens.css",
        get(|| async {
            (
                [(header::CONTENT_TYPE, "text/css")],
                include_str!("../../../static/css/tokens.css"),
            )
        }),
    )
    .route(
        "/static/css/components.css",
        get(|| async {
            (
                [(header::CONTENT_TYPE, "text/css")],
                include_str!("../../../static/css/components.css"),
            )
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let result = tokio::task::spawn_blocking(move || {
        std::process::Command::new(
            std::env::var("PORTAL_BROWSER_NODE").unwrap_or_else(|_| "node".into()),
        )
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/src/web_browser.cjs"))
        .env("PORTAL_BROWSER_URL", format!("http://{address}"))
        .env("PORTAL_BROWSER_COOKIE", cookie)
        .env("PORTAL_BROWSER_RECIPIENT", recipient.to_string())
        .status()
    })
    .await?;
    server.abort();
    db.close().await?;
    assert!(result?.success());
    Ok(())
}

#[tokio::test]
async fn postgres_configured_identity_d14_transfer_and_ownership_deny() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    let backend = backend::configured(db.pool.clone(), None);
    let app = app(db.pool.clone(), backend);
    let (mut cookie, mut csrf) = session(&db.pool, account).await?;
    for state in [
        "missing",
        "pending_verification",
        "suspended",
        "closed",
        "active",
    ] {
        if state != "missing" {
            sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'fixture@example.invalid',now(),'unused-test-hash',$2,'en') ON CONFLICT(id) DO UPDATE SET status=$2")
                .bind(account).bind(state).execute(&db.pool).await?;
            // A status change revokes the account's sessions; sign in again for this state.
            (cookie, csrf) = session(&db.pool, account).await?;
        }
        let response = app
            .clone()
            .oneshot(
                HttpRequest::get("/en/shop/history")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(
            response.status(),
            if state == "active" {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            }
        );
    }
    domain(db.pool.clone())
        .wallet
        .adjust(Uuid::now_v7(), account, 100, Uuid::now_v7(), "fixture")
        .await?;
    let form = format!(
        "_csrf={csrf}&operation={}&recipient={}&amount=20",
        Uuid::now_v7(),
        Uuid::now_v7()
    );
    // Unknown recipient denies before the unknown transfer policy can grant anything.
    let response = app
        .clone()
        .oneshot(post_request("/en/shop/transfer", &cookie, form)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let form = format!(
        "_csrf={csrf}&operation={}&character={}&world={}&revision={}&offer=potion-pack-10&price=250&quantity=1",
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        "a".repeat(64)
    );
    assert_eq!(
        app.clone()
            .oneshot(post_request("/en/shop", &cookie, form)?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        domain(db.pool.clone())
            .wallet
            .balance(account)
            .await?
            .available,
        100
    );
    let recipient = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'recipient@example.invalid',now(),'unused-test-hash','active','en')").bind(recipient).execute(&db.pool).await?;
    let backend = backend::configured(db.pool.clone(), None);
    assert!(
        backend
            .transfer(account, Uuid::now_v7(), recipient, 20)
            .await
            .is_ok()
    );
    for blocked in [account, recipient] {
        sqlx::query(
            "UPDATE accounts SET email_change_blocked_until=now()+interval '72 hours' WHERE id=$1",
        )
        .bind(blocked)
        .execute(&db.pool)
        .await?;
        assert_eq!(
            backend
                .transfer(account, Uuid::now_v7(), recipient, 1)
                .await,
            Err(Error::Denied)
        );
        sqlx::query("UPDATE accounts SET email_change_blocked_until='-infinity' WHERE id=$1")
            .bind(blocked)
            .execute(&db.pool)
            .await?;
    }
    assert_eq!(
        backend
            .transfer(account, Uuid::now_v7(), recipient, 0)
            .await,
        Err(Error::Invalid)
    );
    // Another account cannot select this history through form/query parameters.
    let (other_cookie, _) = session(&db.pool, Uuid::now_v7()).await?;
    assert_eq!(
        app.oneshot(
            HttpRequest::get("/en/shop/history")
                .header(header::COOKIE, other_cookie)
                .body(Body::empty())?
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    db.close().await
}

#[test]
fn localized_currency_and_coin_plurals() {
    let pl = Locale("pl");
    let en = Locale("en");
    for (minor, polish, english) in [
        (1000, "10,00 zł", "PLN 10.00"),
        (4500, "45,00 zł", "PLN 45.00"),
        (1, "0,01 zł", "PLN 0.01"),
    ] {
        assert_eq!(pl.currency(minor, "PLN"), polish);
        assert_eq!(en.currency(minor, "PLN"), english);
    }
    for (count, suffix) in [
        (1, "coin"),
        (2, "coiny"),
        (4, "coiny"),
        (5, "coinów"),
        (12, "coinów"),
        (22, "coiny"),
        (250, "coinów"),
    ] {
        assert_eq!(
            pl.coin_count(count).replace(['\u{2068}', '\u{2069}'], ""),
            format!("{count} {suffix}")
        );
        let suffix = if count == 1 { "coin" } else { "coins" };
        assert_eq!(
            en.coin_count(count).replace(['\u{2068}', '\u{2069}'], ""),
            format!("{count} {suffix}")
        );
    }
}

#[tokio::test]
async fn postgres_value_eligibility_held_account_lock_sheds_within_read_budget() -> TestResult {
    use sqlx::Connection;
    use std::time::{Duration, Instant};
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES($1,'held@example.invalid',now(),'unused-test-hash','active','en')").bind(account).execute(&db.pool).await?;
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&db.pool)
        .await?;
    let mut blocker =
        sqlx::PgConnection::connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?).await?;
    sqlx::query("BEGIN").execute(&mut blocker).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT id FROM {schema}.accounts WHERE id=$1 FOR UPDATE"
    )))
    .bind(account)
    .execute(&mut blocker)
    .await?;

    let backend = backend::configured(db.pool.clone(), None);
    let started = Instant::now();
    let observed = tokio::time::timeout(Duration::from_secs(10), backend.active(account)).await;
    let elapsed = started.elapsed();
    sqlx::query("ROLLBACK").execute(&mut blocker).await?;
    blocker.close().await?;
    db.close().await?;

    let observed =
        observed.map_err(|_| "eligibility still waiting at 10 s on a held account lock")?;
    assert_eq!(observed, Err(Error::Unavailable));
    assert!(
        elapsed < Duration::from_secs(4),
        "budget exceeded: {elapsed:?}"
    );
    Ok(())
}

#[test]
fn r8_currency_minor_unit_scale() {
    assert_eq!(Locale("en").currency(500, "JPY"), "JPY 500");
    assert_eq!(Locale("pl").currency(500, "JPY"), "500 JPY");
    assert_eq!(Locale("en").currency(500, "KWD"), "KWD 0.500");
    assert_eq!(Locale("pl").currency(500, "CLF"), "0,0500 CLF");
}

#[tokio::test]
async fn postgres_offer_filter_renders_matching_results_and_validation() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let d = domain(db.pool.clone());
    let data = std::str::from_utf8(PREMIUM_CATALOG)?.replace("premium-time", "potion-pack-10");
    let actor = Uuid::now_v7();
    let revision = d.catalog.import(data.as_bytes(), actor, &Policy).await?;
    d.catalog.activate(&revision, actor, &Policy).await?;
    let app = app(db.pool.clone(), Arc::new(d));
    let (cookie, _) = session(&db.pool, actor).await?;
    for lang in ["en", "pl"] {
        let locale = Locale::parse(lang).unwrap();
        for (query, status, matches) in [
            ("q=PACK", StatusCode::OK, true),
            ("q=-PACK", StatusCode::OK, true),
            ("q=missing", StatusCode::OK, false),
            ("q=%00", StatusCode::UNPROCESSABLE_ENTITY, false),
        ] {
            let response = app
                .clone()
                .oneshot(
                    HttpRequest::get(format!("/{lang}/shop?{query}"))
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let html = body(response).await?;
            assert_eq!(html.contains("<h2>potion-pack-10</h2>"), matches);
            assert!(html.contains("autofocus"));
            assert!(html.contains(&locale.text("offer-filter")));
            if status == StatusCode::UNPROCESSABLE_ENTITY {
                assert!(html.contains("role=\"alert\""));
                assert!(html.contains(&locale.text("invalid")));
            } else {
                let mut args = FluentArgs::new();
                args.set("count", i64::from(matches));
                assert!(html.contains(&locale.text_args("offer-results", Some(&args))));
            }
        }
    }
    db.close().await
}

#[test]
fn offer_filter_normalizes_keys_and_rejects_bad_queries() {
    let catalogue = crate::catalog::Catalog::parse(CATALOG).unwrap();
    let unavailable = &catalogue.offers()[0];
    assert!(!OfferQuery::parse("").unwrap().matches(unavailable));

    let mut available = crate::catalog::Catalog::parse(PREMIUM_CATALOG)
        .unwrap()
        .offers()[0]
        .clone();
    available.offer_key = unavailable.offer_key.clone();
    for raw in ["", "q=", "q=+PACK-10+", "q=potion-pack-10", "q=-pack"] {
        assert!(OfferQuery::parse(raw).unwrap().matches(&available), "{raw}");
    }
    assert!(!OfferQuery::parse("q=missing").unwrap().matches(&available));
    for raw in [
        "q=%00",
        "q=%",
        "q=%3Ctag%3E",
        "q=pack+10",
        "q=pack&q=potion",
        "price=250",
        &format!("q={}", "a".repeat(129)),
        &format!("q={}", "%61".repeat(171)),
    ] {
        assert!(
            matches!(OfferQuery::parse(raw), Err(Error::Invalid)),
            "{raw}"
        );
    }
}

#[tokio::test]
async fn postgres_maturity_shop_displays_balance_and_gift_refusals() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.expect("test database required");
    let sender = Uuid::now_v7();
    let recipient = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,'sender@example.invalid','test','active','en'),($2,'recipient@example.invalid','test','active','en')")
        .bind(sender).bind(recipient).execute(&db.pool).await?;
    let mut domain = domain(db.pool.clone());
    domain.wallet = domain.wallet.with_coin_maturity(true);
    domain
        .wallet
        .adjust(Uuid::now_v7(), sender, 70, sender, "test funding")
        .await?;
    domain.wallet.reserve(Uuid::now_v7(), sender, 20).await?;
    let near = time::macros::datetime!(2090-01-01 10:15 UTC);
    let far = time::macros::datetime!(2090-01-02 12:30 UTC);
    for (date, amount) in [(near, 40), (near, 25), (far, 60)] {
        let credit = Uuid::now_v7();
        domain
            .wallet
            .adjust(credit, sender, amount, sender, "test funding")
            .await?;
        sqlx::query("INSERT INTO wallet_purchase_lots(purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
                     VALUES($1,$2,$1,'test',$1::uuid::text,'test:sandbox',true,$3::timestamptz-interval '30 days',$3,30,'test',$4,$4)")
            .bind(credit).bind(sender).bind(date).bind(amount).execute(&db.pool).await?;
    }
    let gift = domain
        .wallet
        .transfer(Uuid::now_v7(), sender, recipient, 116)
        .await;
    assert!(matches!(gift, Err(oteryn_wallet::Error::Refused(
        oteryn_wallet::Refusal::CoinsPendingMaturity { transferable: 50, eligible_at }
    )) if eligible_at == far));
    assert_eq!(domain.wallet.balance(recipient).await?.available, 0);
    let (cookie, csrf) = session(&db.pool, sender).await?;
    let backend = Arc::new(domain);
    let flags = Flags {
        shop: true,
        transfers: true,
        ..Flags::default()
    };
    let origins = vec!["https://portal.test".into()];
    let app = router_with_maturity(
        db.pool.clone(),
        flags,
        backend.clone(),
        origins.clone(),
        true,
    );
    let off = router_with_maturity(db.pool.clone(), flags, backend, origins, false);
    let response = off
        .oneshot(
            HttpRequest::get("/en/shop/transfer")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    let html = body(response).await?;
    assert!(html.contains("Transferable</dt><dd>50"));
    assert!(html.contains("Pending</dt><dd>125"));
    assert!(html.contains("Reserved coins</dt><dd>20"));
    assert!(html.contains("Next maturity</dt><dd>Jan 1, 2090, 10:15:00 UTC"));
    let response = app
        .clone()
        .oneshot(
            HttpRequest::get("/en/shop/transfer")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await?;
    for fragment in [
        "Transferable</dt><dd>50",
        "Pending</dt><dd>125",
        "Reserved coins</dt><dd>20",
        "Next maturity</dt><dd>Jan 1, 2090, 10:15:00 UTC",
        "Jan 2, 2090, 12:30:00 UTC",
        ">65</dd>",
        ">60</dd>",
    ] {
        assert!(html.contains(fragment), "missing {fragment}");
    }
    for (amount, expected, date) in [
        (115, "50 transferable", Some("Jan 1, 2090, 10:15:00 UTC")),
        (116, "50 transferable", Some("Jan 2, 2090, 12:30:00 UTC")),
        (176, "Insufficient funds", None),
    ] {
        let operation = Uuid::now_v7();
        let response = app
            .clone()
            .oneshot(post_request(
                "/en/shop/transfer",
                &cookie,
                format!("_csrf={csrf}&operation={operation}&recipient={recipient}&amount={amount}"),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let html = body(response).await?.replace(['\u{2068}', '\u{2069}'], "");
        assert!(html.contains(expected), "missing {expected}");
        if let Some(date) = date {
            assert!(html.contains(date), "missing {date}");
        } else {
            assert!(!html.contains("2090"));
        }
        let changed: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM wallet_operations WHERE id=$1)")
                .bind(operation)
                .fetch_one(&db.pool)
                .await?;
        assert!(!changed);
    }
    db.close().await
}

struct QuotedCheckout(CheckoutTransferability, bool);

impl TopUps for QuotedCheckout {
    fn test_checkout(&self) -> bool {
        self.1
    }
    fn checkout_status_available(&self) -> bool {
        true
    }
    fn checkout(&self, _: Uuid, _: Uuid, _: Option<String>) -> FutureResult<'_, Option<Checkout>> {
        Box::pin(async move {
            Ok(Some(Checkout {
                package: Package {
                    key: "test".into(),
                    coins: 100,
                    minor_units: 250,
                    currency: "PLN".into(),
                },
                pending: true,
                retry_delivery: false,
                status: "checkout-pending".into(),
                transferability: self.0,
            }))
        })
    }
    fn packages(&self) -> Vec<Package> {
        Vec::new()
    }
    fn create(&self, _: Uuid, _: Uuid, _: String) -> FutureResult<'_, Uuid> {
        Box::pin(async { Err(Error::Unavailable) })
    }
}

#[tokio::test]
async fn postgres_sandbox_topup_mount_requires_a_test_checkout_adapter() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let account = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
         VALUES($1,'topup-gate@example.invalid',now(),'unused-test-hash','active','en')",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    let (cookie, csrf) = session(&db.pool, account).await?;
    let intent = Uuid::now_v7();
    let checkout = format!("/en/shop/test-checkout/{intent}");
    let status = format!("/en/shop/coins?checkout={intent}");

    for (payments, wallet) in [(true, false), (false, true), (true, true)] {
        // web.rs mounts the action route only when the adapter supports test checkout.
        let app = configured_router_with_topups_from(
            db.pool.clone(),
            Some(Arc::new(QuotedCheckout(
                CheckoutTransferability::Immediate,
                payments && wallet,
            ))),
            Default::default(),
            |key| match key {
                "OTERYN_SHOP_ENABLED" | "OTERYN_SHOP_TOP_UPS_ENABLED" => Some("true".into()),
                "OTERYN_PAYMENTS_ENABLED" if payments => Some("true".into()),
                "OTERYN_WALLET_ENABLED" if wallet => Some("true".into()),
                "OTERYN_PUBLIC_ORIGIN" => Some("https://portal.test".into()),
                _ => None,
            },
        );
        let enabled = payments && wallet;
        let pay = app
            .clone()
            .oneshot(post_request(
                &checkout,
                &cookie,
                format!("_csrf={csrf}&action=pay"),
            )?)
            .await?;
        if enabled {
            assert_eq!(pay.status(), StatusCode::SEE_OTHER);
            assert_eq!(pay.headers()[header::LOCATION], status.as_str());
            let invalid = app
                .clone()
                .oneshot(post_request(
                    &checkout,
                    &cookie,
                    format!("_csrf={csrf}&action=invalid"),
                )?)
                .await?;
            assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        } else {
            assert_eq!(
                pay.status(),
                StatusCode::NOT_FOUND,
                "payments={payments}, wallet={wallet}"
            );
        }

        let checkout_page = app
            .clone()
            .oneshot(
                HttpRequest::get(&checkout)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        if enabled {
            assert_eq!(checkout_page.status(), StatusCode::OK);
            assert!(body(checkout_page).await?.contains("value=\"pay\""));
        } else {
            assert_eq!(checkout_page.status(), StatusCode::NOT_FOUND);
        }
        let status_page = app
            .oneshot(
                HttpRequest::get(&status)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(status_page.status(), StatusCode::OK);
        let html = body(status_page).await?;
        assert!(html.contains(if enabled {
            "Choose a test payment result."
        } else {
            "Test payment pending."
        }));
        assert!(!html.contains("/shop/test-checkout/"));
    }
    db.close().await
}

#[tokio::test]
async fn postgres_maturity_quote_precedes_checkout_confirmation() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.expect("test database required");
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,'quote@example.invalid','test','active','en')")
        .bind(account).execute(&db.pool).await?;
    let (cookie, _) = session(&db.pool, account).await?;
    let date = time::macros::datetime!(2090-01-02 13:30 +01:00);
    for (lang, transferability, flag, expected) in [
        (
            "en",
            CheckoutTransferability::Immediate,
            true,
            Some("Transferable immediately"),
        ),
        (
            "en",
            CheckoutTransferability::On(date),
            true,
            Some("Transferable on Jan 2, 2090, 12:30:00 UTC"),
        ),
        (
            "pl",
            CheckoutTransferability::On(date),
            true,
            Some("Można przekazać od 02.01.2090, 12:30:00 UTC"),
        ),
        ("en", CheckoutTransferability::On(date), false, None),
    ] {
        let mut domain = domain(db.pool.clone());
        domain.top_ups = Some(Arc::new(QuotedCheckout(transferability, true)));
        let app = router_with_maturity(
            db.pool.clone(),
            Flags {
                shop: true,
                top_ups: true,
                ..Flags::default()
            },
            Arc::new(domain),
            Vec::new(),
            flag,
        );
        let response = app
            .oneshot(
                HttpRequest::get(format!("/{lang}/shop/test-checkout/{}", Uuid::now_v7()))
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = body(response).await?.replace(['\u{2068}', '\u{2069}'], "");
        let (before, _) = html
            .split_once("value=\"pay\"")
            .expect("confirmation button");
        if let Some(expected) = expected {
            assert!(before.contains(expected), "missing {expected}");
        } else {
            assert!(!html.contains("Transferable"));
        }
    }
    db.close().await
}

#[tokio::test]
async fn postgres_scoped_auction_payment_proof_survives_rollback() -> TestResult {
    if op_auth::enabled() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "web::tests::postgres_scoped_auction_payment_proof_survives_rollback",
            ])
            .env("OTERYN_COIN_OP_AUTH_ENABLED", "false")
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("running 1 test"),
            "{stdout}"
        );
        return Ok(());
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.expect("PostgreSQL is required");
    let (buyer, seller) = (Uuid::now_v7(), Uuid::now_v7());
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES
         ($1,'winner@example.test','fixture','active','en',now()),
         ($2,'seller@example.test','fixture','active','en',now())",
    )
    .bind(buyer)
    .bind(seller)
    .execute(&db.pool)
    .await?;
    let (cookie, csrf) = session(&db.pool, buyer).await?;
    let hash: Vec<u8> = sqlx::query_scalar("SELECT id_hash FROM web_sessions WHERE account_id=$1")
        .bind(buyer)
        .fetch_one(&db.pool)
        .await?;

    for shop in [true, false] {
        let [listing, reservation, window, payment] = std::array::from_fn(|_| Uuid::now_v7());
        let path = format!("/en/shop/authorize-auction/{listing}");
        let form = format!("_csrf={csrf}&action=pay&request_id={payment}");
        let app = router(
            db.pool.clone(),
            Flags {
                shop,
                ..Flags::default()
            },
            Arc::new(domain(db.pool.clone())),
            vec!["https://portal.test".into()],
        );
        sqlx::query(
            "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,ends_at,
                                    state,leader,leader_max,reservation,tibia_funding)
         VALUES($1,$2,'character','auction','coins',113,false,now()-interval '1 minute',
                'active',$3,121,$4,true)",
        )
        .bind(listing)
        .bind(seller)
        .bind(buyer)
        .bind(reservation)
        .execute(&db.pool)
        .await?;
        sqlx::query(
            "INSERT INTO bazaar_auction_payment_windows
         (listing_id,buyer,reservation,price,original_reserve,deadline,forfeit_key)
         VALUES($1,$2,$3,113,13,now()+interval '1 hour',$4)",
        )
        .bind(listing)
        .bind(buyer)
        .bind(reservation)
        .bind(window)
        .execute(&db.pool)
        .await?;

        let bid = format!(
            "_csrf={csrf}&action=bid&request_id={}&buyer_character_id={}&maximum=200",
            Uuid::now_v7(),
            Uuid::now_v7(),
        );
        let response = app
            .clone()
            .oneshot(post_request(&path, &cookie, bid)?)
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        if shop {
            sqlx::query(
                "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 SELECT buyer,'bazaar.payment_window_scoped',listing_id::text,'null',
                        jsonb_build_object('reservation',reservation,'price',price,'deadline',deadline),
                        forfeit_key
                 FROM bazaar_auction_payment_windows WHERE listing_id=$1",
            )
            .bind(listing)
            .execute(&db.pool)
            .await?;
        } else {
            let response = app
                .clone()
                .oneshot(post_request(&path, &cookie, form.clone())?)
                .await?;
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "legacy window without a proof requirement"
            );

            // Windows predating the opening marker can still carry a scoped winning bid.
            let bid = Uuid::now_v7();
            let character = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO wallet_op_authorizations
                    (operation_id,effect,sender_id,recipient_id,amount,context,session_hash,
                     security_generation,factor,expires_at,verified_at,consumed_at)
                 SELECT $1,'bazaar_bid',$2,$3,121,$4,$5,native_security_generation,
                        'totp',now()+interval '10 minutes',now(),now() FROM accounts WHERE id=$2",
            )
            .bind(bid)
            .bind(buyer)
            .bind(seller)
            .bind(format!("{listing}:{character}"))
            .bind(&hash)
            .execute(&db.pool)
            .await?;
            sqlx::query(
                "INSERT INTO bazaar_bids(id,listing_id,account,maximum,idempotency_key,leader,price,ends_at)
                 SELECT uuidv7(),id,leader,leader_max,$2::uuid::text,leader,price,ends_at
                 FROM bazaar_listings WHERE id=$1",
            ).bind(listing).bind(bid).execute(&db.pool).await?;
            sqlx::query(
                "INSERT INTO bazaar_authority_bid_requests
                    (request_id,listing_id,buyer,character_id,maximum,funding_authorization)
                 VALUES($1,$2,$3,$4,121,$1)",
            )
            .bind(bid)
            .bind(listing)
            .bind(buyer)
            .bind(character)
            .execute(&db.pool)
            .await?;
        }
        let response = app
            .clone()
            .oneshot(post_request(&path, &cookie, form.clone())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "shop enabled: {shop}");
        assert!(body(response).await?.contains(&path));
        let code: String = sqlx::query_scalar(
            "SELECT split_part(text_body,'Code: ',2) FROM email_outbox
             WHERE account_id=$1 AND text_body LIKE '%'||$2::uuid::text||'%'",
        )
        .bind(buyer)
        .bind(payment)
        .fetch_one(&db.pool)
        .await?;
        let response = app
            .oneshot(post_request(
                &path,
                &cookie,
                format!("{form}&proof={code}"),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            body(response)
                .await?
                .contains(&format!("/en/account/bazaar/{listing}/control"))
        );
        let binding: (Uuid, Uuid, i64, String, bool) = sqlx::query_as(
            "SELECT sender_id,recipient_id,amount,context,verified_at IS NOT NULL
         FROM wallet_op_authorizations WHERE operation_id=$1 AND effect='bazaar_payment'",
        )
        .bind(payment)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(
            binding,
            (
                buyer,
                seller,
                100,
                format!("{listing}:{reservation}:113"),
                true
            )
        );
    }
    db.close().await
}

#[tokio::test]
async fn postgres_store_checkout_proof_is_bound_to_browser_channel() -> TestResult {
    if !op_auth::enabled() {
        for maturity in ["true", "false"] {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "web::tests::postgres_store_checkout_proof_is_bound_to_browser_channel",
                ])
                .env("OTERYN_COIN_OP_AUTH_ENABLED", "true")
                .env("OTERYN_COIN_MATURITY_ENABLED", maturity)
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("running 1 test"),
                "maturity={maturity}: {stdout}"
            );
        }
        return Ok(());
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.expect("PostgreSQL is required");
    let (buyer, recipient, character, world, key) = (
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
    );
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES
          ($1,'buyer@example.test','fixture','active','en',now()),
          ($2,'recipient@example.test','fixture','active','en',now())",
    )
    .bind(buyer)
    .bind(recipient)
    .execute(&db.pool)
    .await?;
    let mut d = domain(db.pool.clone());
    d.wallet = d.wallet.with_coin_maturity(true);
    let revision = catalog(&d).await?;
    d.wallet
        .adjust(Uuid::now_v7(), buyer, 500, buyer, "fixture")
        .await?;
    d.access = Arc::new(Target { character, world });
    let purchases = || {
        crate::purchase::Purchases::new(
            db.pool.clone(),
            crate::purchase::Settings {
                purchase_enabled: true,
                delivery_enabled: true,
                environment: "testing".into(),
                source_authority: "shop-test".into(),
                peer_identity: "shop-test-peer".into(),
                enabled_unit_kinds: vec!["ITEM".into()],
                ..Default::default()
            },
            d.wallet.clone(),
            Policy,
            crate::premium::repository::Ledger::new(
                db.pool.clone(),
                Arc::new(crate::loyalty::stream::http::DatabaseAccounts),
                false,
            ),
        )
        .with_browser_item_offers()
    };
    let game = crate::purchase::http::router(purchases(), vec![]);
    d.purchases = Some(Arc::new(purchases()));
    let wallet = d.wallet.clone();
    let app = app(db.pool.clone(), Arc::new(d));
    let (cookie, csrf) = session(&db.pool, buyer).await?;
    let transfer = format!(
        "_csrf={csrf}&operation={}&recipient={recipient}&amount=5",
        Uuid::now_v7()
    );
    assert_eq!(
        app.clone()
            .oneshot(post_request("/en/shop/transfer", &cookie, transfer)?)
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE,
    );
    assert_eq!(wallet.balance(recipient).await?.available, 0);

    let fields = format!(
        "operation={key}&character={character}&world={world}&revision={revision}&offer=potion-pack-10&price=250&quantity=1"
    );
    let form = format!("_csrf={csrf}&{fields}");
    let raw = serde_json::to_vec(&crate::purchase::PurchaseRequest {
        contract_version: 1,
        operation: "PurchaseStoreOfferV1".into(),
        source_authority: "shop-test".into(),
        purchase_request_id: key.to_string(),
        account_id: buyer.to_string(),
        character_id: character.to_string(),
        world_id: world.to_string(),
        catalog_revision: revision,
        offer_key: "potion-pack-10".into(),
        currency: "COINS".into(),
        unit_price: "250".into(),
        quantity: 1,
    })?;
    use sha2::{Digest, Sha256};
    let context = hex::encode(Sha256::digest(&raw));
    let session_hash: Vec<u8> =
        sqlx::query_scalar("SELECT id_hash FROM web_sessions WHERE account_id=$1")
            .bind(buyer)
            .fetch_one(&db.pool)
            .await?;
    let binding = Binding {
        operation: key,
        effect: Effect::StoreGrant,
        sender: buyer,
        recipient: buyer,
        amount: 250,
        context: &context,
    };
    let mut tx = db.pool.begin().await?;
    assert_eq!(
        op_auth::prepare_in(&mut tx, &binding, &session_hash).await?,
        Challenge::Email
    );
    tx.commit().await?;
    let code: String = sqlx::query_scalar(
        "SELECT split_part(text_body,'Code: ',2) FROM email_outbox
         WHERE account_id=$1 AND text_body LIKE '%'||$2::uuid::text||'%'",
    )
    .bind(buyer)
    .bind(key)
    .fetch_one(&db.pool)
    .await?;
    // Keep a verified proof pending without completing its purchase.
    let mut tx = db.pool.begin().await?;
    assert!(
        op_auth::approve_in(&mut tx, &binding, &session_hash, Some(code.parse()?), false).await?
    );
    tx.commit().await?;

    use oteryn_internal_api::guard::{Identity, VerifiedClient};
    let game_request = || -> Result<HttpRequest<Body>, Box<dyn std::error::Error>> {
        let mut request = HttpRequest::post(crate::purchase::http::PURCHASE_PATH)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(raw.clone()))?;
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(Identity::san(
                "shop-test-peer",
            )?));
        Ok(request)
    };
    assert_eq!(
        game.clone().oneshot(game_request()?).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE,
    );

    let (other_cookie, other_csrf) = session(&db.pool, buyer).await?;
    let other_form = format!("_csrf={other_csrf}&{fields}");
    assert_eq!(
        app.clone()
            .oneshot(post_request("/en/shop", &other_cookie, other_form.clone())?)
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE,
    );
    assert_eq!(wallet.balance(buyer).await?.available, 500);
    assert_eq!(
        app.clone()
            .oneshot(post_request("/en/shop", &cookie, form)?)
            .await?
            .status(),
        StatusCode::SEE_OTHER,
    );

    let saved: Vec<u8> = sqlx::query_scalar(
        "SELECT answer_bytes FROM store_purchase_requests WHERE purchase_request_id=$1",
    )
    .bind(key)
    .fetch_one(&db.pool)
    .await?;
    let replay = game.oneshot(game_request()?).await?;
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(to_bytes(replay.into_body(), 2048).await?.as_ref(), saved);
    assert_eq!(
        app.oneshot(post_request("/en/shop", &other_cookie, other_form)?)
            .await?
            .status(),
        StatusCode::SEE_OTHER,
    );
    assert_eq!(wallet.balance(buyer).await?.available, 250);
    db.close().await
}

#[tokio::test]
async fn postgres_sandbox_topup_requires_payments_and_wallet_and_keeps_checkout_status()
-> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let buyer = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
                 VALUES($1,'topup-buyer@example.invalid',now(),'unused','active','en')",
    )
    .bind(buyer)
    .execute(&db.pool)
    .await?;
    let wallet = domain(db.pool.clone()).wallet;
    wallet
        .adjust(Uuid::now_v7(), buyer, 50, Uuid::now_v7(), "fixture")
        .await?;
    let (cookie, csrf) = session(&db.pool, buyer).await?;
    let intent = Uuid::now_v7();
    let adapter = Arc::new(QuotedCheckout(CheckoutTransferability::Immediate, true));
    for (shop, topups, payments, wallet) in [
        ("true", "true", "false", "true"),
        ("true", "true", "true", "false"),
        ("true", "false", "true", "true"),
        ("false", "true", "true", "true"),
        ("true", "true", "true", "true"),
    ] {
        let app = configured_router_with_topups_from(
            db.pool.clone(),
            Some(adapter.clone()),
            Default::default(),
            |key| match key {
                "OTERYN_SHOP_ENABLED" => Some(shop.into()),
                "OTERYN_SHOP_TOP_UPS_ENABLED" => Some(topups.into()),
                "OTERYN_PUBLIC_ORIGIN" => Some("https://portal.test".into()),
                "OTERYN_PAYMENTS_ENABLED" => Some(payments.into()),
                "OTERYN_WALLET_ENABLED" => Some(wallet.into()),
                _ => None,
            },
        );
        let path = format!("/en/shop/test-checkout/{intent}");
        let read = app
            .clone()
            .oneshot(
                HttpRequest::get(&path)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(read.status(), StatusCode::OK);
        let ready = [shop, topups, payments, wallet]
            .into_iter()
            .all(|flag| flag == "true");
        let html = body(read).await?;
        assert_eq!(html.contains("value=\"pay\""), ready);
        assert_eq!(html.contains("href=\"/en/shop/coins\""), shop == "true");
        let response = app
            .oneshot(post_request(
                &path,
                &cookie,
                format!("_csrf={csrf}&action=pay"),
            )?)
            .await?;
        assert_eq!(
            response.status(),
            if ready {
                StatusCode::SEE_OTHER
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            }
        );
        if shop == "false" {
            assert!(!body(response).await?.contains("href=\"/en/shop/coins\""));
        }
    }
    db.close().await
}

#[tokio::test]
async fn postgres_configured_transfers_require_testing_and_wallet() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let sender = Uuid::now_v7();
    let recipient = Uuid::now_v7();
    for (account, email) in [
        (sender, "sender@example.invalid"),
        (recipient, "recipient@example.invalid"),
    ] {
        sqlx::query(
            "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
                     VALUES($1,$2,now(),'unused','active','en')",
        )
        .bind(account)
        .bind(email)
        .execute(&db.pool)
        .await?;
    }
    let wallet = domain(db.pool.clone()).wallet;
    wallet
        .adjust(Uuid::now_v7(), sender, 50, sender, "fixture")
        .await?;
    let (cookie, csrf) = session(&db.pool, sender).await?;
    let payment = |amount: &str| {
        format!(
            "_csrf={csrf}&operation={}&recipient={recipient}&amount={amount}",
            Uuid::now_v7(),
        )
    };
    for (environment, test_payments, wallet_enabled, transfer_flag) in [
        ("production", true, true, true),
        ("testing", false, true, true),
        ("testing", true, false, true),
        ("testing", true, true, false),
        ("testing", true, true, true),
    ] {
        let app =
            configured_router_with_topups_from(db.pool.clone(), None, Default::default(), |key| {
                match key {
                    "OTERYN_SHOP_ENABLED" => Some("true".into()),
                    "OTERYN_PUBLIC_ORIGIN" => Some("https://portal.test".into()),
                    "OTERYN_ENV" => Some(environment.into()),
                    "OTERYN_SHOP_TEST_PAYMENTS_ENABLED" => Some(test_payments.to_string()),
                    "OTERYN_WALLET_ENABLED" => Some(wallet_enabled.to_string()),
                    "OTERYN_SHOP_TRANSFERS_ENABLED" => Some(transfer_flag.to_string()),
                    _ => None,
                }
            });
        let enabled = environment == "testing" && test_payments && wallet_enabled && transfer_flag;
        for lang in ["en", "pl"] {
            let path = format!("/{lang}/shop/transfer");
            let read = app
                .clone()
                .oneshot(
                    HttpRequest::get(&path)
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(read.status(), StatusCode::OK);
            let html = body(read).await?;
            assert_eq!(html.contains(&format!("href=\"{path}\"")), enabled);
            assert_eq!(html.contains("name=\"recipient\""), enabled);
        }
        if enabled {
            let response = app
                .clone()
                .oneshot(post_request("/en/shop/transfer", &cookie, payment("0"))?)
                .await?;
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        }
        let response = app
            .oneshot(post_request("/en/shop/transfer", &cookie, payment("20"))?)
            .await?;
        assert_eq!(
            response.status(),
            if enabled {
                StatusCode::SEE_OTHER
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            }
        );
        assert_eq!(
            wallet.balance(sender).await?.available,
            if enabled { 30 } else { 50 }
        );
        assert_eq!(
            wallet.balance(recipient).await?.available,
            if enabled { 20 } else { 0 }
        );
    }
    db.close().await
}

#[tokio::test]
async fn postgres_purchase_environment_flags_control_offer_form() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let buyer = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
         VALUES($1,'store-buyer@example.invalid',now(),'unused-test-hash','active','en')",
    )
    .bind(buyer)
    .execute(&db.pool)
    .await?;
    let domain = domain(db.pool.clone());
    let premium = br#"{"contract_version":1,"offers":[{"offer_key":"premium-time","currency":"COINS","unit_price":"25","max_quantity":1,"purchasable":true,"units":[{"product_id":"oteryn.premium_time","product_version":"1","unit_kind":"PREMIUM_TIME","grant_key":"premium_time","grant_revision":"1","quantity":5}]}]}"#;
    let revision = domain.catalog.import(premium, buyer, &Policy).await?;
    domain.catalog.activate(&revision, buyer, &Policy).await?;
    domain
        .wallet
        .adjust(Uuid::now_v7(), buyer, 50, Uuid::now_v7(), "fixture")
        .await?;
    let (cookie, _) = session(&db.pool, buyer).await?;

    seed_checkout_roster(&db.pool, buyer, "shop-roster", "Store Buyer").await?;

    for (disabled, value) in [
        (None, None),
        (Some("PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED"), None),
        (
            Some("PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED"),
            Some("false"),
        ),
        (
            Some("PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED"),
            Some("false"),
        ),
        (Some("OTERYN_LCFA_SOURCE_AUTHORITY"), None),
        (Some("OTERYN_PREMIUM_ENABLED"), Some("false")),
        (
            Some("PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS"),
            Some(r#"["ITEM"]"#),
        ),
    ] {
        let app = configured_purchase_router_from_lookup(db.pool.clone(), |key| {
            if disabled == Some(key) {
                value.map(str::to_owned)
            } else {
                purchase_lookup(key, r#"["PREMIUM_TIME"]"#)
            }
        });
        for lang in ["en", "pl"] {
            let response = app
                .clone()
                .oneshot(
                    HttpRequest::get(format!("/{lang}/shop"))
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = body(response).await?;
            assert!(html.contains("<h2>premium-time</h2>"));
            assert_eq!(
                html.contains("name=\"offer\" value=\"premium-time\""),
                disabled.is_none(),
                "{lang} {disabled:?} {value:?}",
            );
        }
    }
    db.close().await
}

#[tokio::test]
async fn postgres_browser_purchase_rechecks_ownership_after_a_concurrent_transfer() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let buyer = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
                 VALUES($1,'roster-buyer@example.invalid',now(),'unused-test-hash','active','en')",
    )
    .bind(buyer)
    .execute(&db.pool)
    .await?;
    let (cookie, csrf) = session(&db.pool, buyer).await?;
    let d = domain(db.pool.clone());
    let revision = d.catalog.import(PREMIUM_CATALOG, buyer, &Policy).await?;
    d.catalog.activate(&revision, buyer, &Policy).await?;
    d.wallet
        .adjust(Uuid::now_v7(), buyer, 1000, Uuid::now_v7(), "fixture")
        .await?;
    let (character, world) = seed_checkout_roster(&db.pool, buyer, "shop-roster", "Aldric").await?;

    let app = configured_purchase_router_from_lookup(db.pool.clone(), |key| {
        purchase_lookup(key, r#"["PREMIUM_TIME"]"#)
    });
    let form = |key: Uuid, target: &str| {
        format!(
            "_csrf={csrf}&operation={key}&character={target}&world={world}&revision={revision}&offer=premium-time&price=25&quantity=1"
        )
    };
    let request = |target: &str| post_request("/en/shop", &cookie, form(Uuid::now_v7(), target));
    let result = app
        .clone()
        .oneshot(request(&character.to_string())?)
        .await?;
    assert_eq!(result.status(), StatusCode::SEE_OTHER);
    let result = app.clone().oneshot(request("bad")?).await?;
    assert_eq!(result.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let mut transfer = db.pool.begin().await?;
    // Stop the purchase after its browser precheck while the ownership change
    // remains invisible to that precheck's read.
    sqlx::query("SELECT pg_advisory_xact_lock(29,1)")
        .execute(&mut *transfer)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
        .execute(&mut *transfer)
        .await?;
    let new_owner = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,
             target_account_id,binding_json,intent_json,receipt_json,state)
         VALUES(uuidv7(),uuidv7(),'fixture-transfer','TransferCharacterOwnership',$1,$2,
             jsonb_build_object('character_id',$3::uuid)::text,'{}',
             jsonb_build_object('outcome','COMMITTED','result_code','CHAR_CMD_OK',
                                'character_id',$3::uuid,'from_account_id',$1::uuid,'to_account_id',$2::uuid,
                                'character_revision','2','projection_epoch','1',
                                'to_projection_revision','2')::text,'TERMINAL')",
    )
    .bind(buyer)
    .bind(new_owner)
    .bind(character)
    .execute(&mut *transfer)
    .await?;
    let purchase = tokio::spawn(app.oneshot(request(&character.to_string())?));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE locktype='advisory'
                 AND classid=29 AND objid=1 AND objsubid=2 AND NOT granted)",
            )
            .fetch_one(&db.pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await??;
    transfer.commit().await?;
    assert_eq!(purchase.await??.status(), StatusCode::FORBIDDEN);
    assert_eq!(d.wallet.balance(buyer).await?.available, 975);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM store_orders")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    db.close().await
}

fn configured_purchase_router_from_lookup(
    pool: PgPool,
    get: impl Fn(&str) -> Option<String>,
) -> Router {
    let mut settings = crate::purchase::Settings::from_lookup(&get);
    settings.premium_snapshot_available = true;
    configured_router_with_topups_from(pool, None, settings, get)
}

#[tokio::test]
async fn postgres_browser_purchase_revoked_during_lock_wait_rolls_back() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PostgreSQL test URL required")?;
    let buyer = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$1::text||'@example.invalid','fixture','active','en',now())")
        .bind(buyer).execute(&db.pool).await?;
    let d = domain(db.pool.clone());
    let revision = d.catalog.import(PREMIUM_CATALOG, buyer, &Policy).await?;
    d.catalog.activate(&revision, buyer, &Policy).await?;
    d.wallet
        .adjust(Uuid::now_v7(), buyer, 100, Uuid::now_v7(), "fixture")
        .await?;
    let (character, world) = seed_checkout_roster(&db.pool, buyer, "shop-roster", "Aldric").await?;
    let app = configured_purchase_router_from_lookup(db.pool.clone(), |key| {
        purchase_lookup(key, r#"["PREMIUM_TIME"]"#)
    });
    let operation = Uuid::now_v7();
    for revoke in [true, false] {
        let (cookie, csrf) = session(&db.pool, buyer).await?;
        let mut blocker = db.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,29))")
            .bind(format!("store-purchase:{operation}"))
            .execute(&mut *blocker)
            .await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await?;
        let form = format!(
            "_csrf={csrf}&operation={operation}&character={character}&world={world}&revision={revision}&offer=premium-time&price=25&quantity=1"
        );
        let task = tokio::spawn(
            app.clone()
                .oneshot(post_request("/en/shop", &cookie, form)?),
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))")
                    .bind(pid).fetch_one(&db.pool).await?;
                if waiting {
                    break Ok::<_, sqlx::Error>(());
                }
                tokio::task::yield_now().await;
            }
        }).await??;
        if revoke {
            sqlx::query("DELETE FROM web_sessions WHERE csrf_token=$1")
                .bind(csrf)
                .execute(&db.pool)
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
        for statement in [
            "SELECT count(*) FROM store_purchase_requests WHERE purchase_request_id=$1",
            "SELECT count(*) FROM store_orders WHERE purchase_request_id=$1",
            "SELECT count(*) FROM wallet_operations WHERE id=$1",
        ] {
            assert_eq!(
                sqlx::query_scalar::<_, i64>(statement)
                    .bind(operation)
                    .fetch_one(&db.pool)
                    .await?,
                i64::from(!revoke)
            );
        }
        assert_eq!(
            d.wallet.balance(buyer).await?.available,
            if revoke { 100 } else { 75 }
        );
    }
    db.close().await
}
