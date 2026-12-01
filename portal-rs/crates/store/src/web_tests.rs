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
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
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
    fn target(&self, _: Uuid, _: Uuid, _: Uuid) -> FutureResult<'_, bool> {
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
    sqlx::query("INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES($1,$2,$3,'test',now()+interval '30 minutes',now()+interval '1 day')")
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
    let recipient = Uuid::now_v7();
    let d = domain(db.pool.clone());
    d.wallet
        .adjust(Uuid::now_v7(), sender, 50, Uuid::now_v7(), "fixture")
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
struct Target {
    character: Uuid,
    world: Uuid,
}
impl Access for Target {
    fn active(&self, _: Uuid) -> FutureResult<'_, bool> {
        Box::pin(async { Ok(true) })
    }
    fn target(&self, _: Uuid, character: Uuid, world: Uuid) -> FutureResult<'_, bool> {
        Box::pin(async move { Ok(self.character == character && self.world == world) })
    }
}
const CATALOG: &[u8] = br#"{"contract_version":1,"offers":[{"offer_key":"potion-pack-10","currency":"COINS","unit_price":"250","max_quantity":10,"purchasable":true,"units":[{"product_id":"oteryn.store.item_grant","product_version":"2","unit_kind":"ITEM","grant_key":"item:great_health_potion","grant_revision":"12","quantity":10}]}]}"#;
async fn catalog(
    domain: &Domain<Policy, Policy, Policy>,
) -> Result<String, Box<dyn std::error::Error>> {
    let actor = Uuid::now_v7();
    let revision = domain.catalog.import(CATALOG, actor, &Policy).await?;
    domain.catalog.activate(&revision, actor, &Policy).await?;
    Ok(revision)
}

#[tokio::test]
async fn postgres_configured_purchase_flag_controls_offer_form() -> TestResult {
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
    let (cookie, csrf) = session(&db.pool, buyer).await?;
    let character = Uuid::now_v7();
    let world = Uuid::now_v7();
    sqlx::query(
        "UPDATE account_character_feed SET highest_epoch='1', watermark_epoch='1', source_authority='shop-roster',
            complete_through=floor(extract(epoch FROM now())), observed_at=floor(extract(epoch FROM now())) WHERE id=1",
    )
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest)
         VALUES($1,'shop-roster','1','1',0,decode(repeat('00',32),'hex'))",
    )
    .bind(buyer)
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
         VALUES($1,$2,$3,'Aldric','AVAILABLE')",
    )
    .bind(buyer)
    .bind(character)
    .bind(world)
    .execute(&db.pool)
    .await?;

    let config = [
        ("OTERYN_SHOP_ENABLED", "true"),
        ("OTERYN_ENV", "testing"),
        ("OTERYN_PUBLIC_ORIGIN", "https://portal.test"),
        ("PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED", "true"),
        ("PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED", "true"),
        (
            "PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS",
            r#"["PREMIUM_TIME"]"#,
        ),
        ("PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY", "shop-test"),
        (
            "PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY",
            "shop-test-peer",
        ),
        ("OTERYN_PREMIUM_ENABLED", "true"),
        ("OTERYN_LCFA_ENABLED", "true"),
        ("OTERYN_LCFA_SOURCE_AUTHORITY", "shop-roster"),
    ];
    let make_app = |override_value: Option<(&str, Option<&str>)>| {
        configured_router_from_lookup(db.pool.clone(), None, |key| {
            if let Some((name, value)) = override_value
                && key == name
            {
                return value.map(str::to_owned);
            }
            config
                .iter()
                .find_map(|(name, value)| (*name == key).then(|| (*value).to_owned()))
        })
    };
    let counts = || {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM store_orders),
                    (SELECT count(*) FROM store_operations),
                    (SELECT count(*) FROM premium_ledger)",
        )
        .fetch_one(&db.pool)
    };
    for (setting, value, refusal) in [
        (
            "PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED",
            None,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            "PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED",
            Some("false"),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            "PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED",
            Some("false"),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        ("OTERYN_LCFA_ENABLED", Some("false"), StatusCode::FORBIDDEN),
        ("OTERYN_LCFA_SOURCE_AUTHORITY", None, StatusCode::FORBIDDEN),
        (
            "PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS",
            Some("[]"),
            StatusCode::FORBIDDEN,
        ),
        (
            "OTERYN_PREMIUM_ENABLED",
            Some("false"),
            StatusCode::FORBIDDEN,
        ),
    ] {
        let app = make_app(Some((setting, value)));
        for lang in ["en", "pl"] {
            let route = format!("/{lang}/shop");
            let response = app
                .clone()
                .oneshot(
                    HttpRequest::get(&route)
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = body(response).await?;
            assert!(html.contains("<h2>premium-time</h2>"));
            assert!(
                !html.contains("name=\"offer\" value=\"premium-time\""),
                "{lang}: {setting}"
            );
        }
        let operation = Uuid::now_v7();
        let form = format!(
            "_csrf={csrf}&operation={operation}&character={character}&world={world}&revision={revision}&offer=premium-time&price=25&quantity=1"
        );
        assert_eq!(
            app.oneshot(post_request("/en/shop", &cookie, form)?)
                .await?
                .status(),
            refusal,
            "{setting}",
        );
        assert_eq!(counts().await?, (0, 0, 0));
        assert_eq!(domain.wallet.balance(buyer).await?.available, 50);
    }

    sqlx::query("DELETE FROM store_wire_limits")
        .execute(&db.pool)
        .await?;
    let app = make_app(None);
    let mut forms = Vec::new();
    for lang in ["en", "pl"] {
        let route = format!("/{lang}/shop");
        let response = app
            .clone()
            .oneshot(
                HttpRequest::get(&route)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = body(response).await?;
        assert!(html.contains("name=\"offer\" value=\"premium-time\""));
        let operation = html
            .split_once("name=\"operation\" value=\"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .ok_or("missing operation")?
            .0;
        let form = format!(
            "_csrf={csrf}&operation={operation}&character={character}&world={world}&revision={revision}&offer=premium-time&price=25&quantity=1"
        );
        for (bad_form, status) in [
            (form.replace(&csrf, "bad"), StatusCode::FORBIDDEN),
            (
                form.replace(&character.to_string(), "bad"),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                form.replace(&character.to_string(), &Uuid::now_v7().to_string()),
                StatusCode::FORBIDDEN,
            ),
        ] {
            assert_eq!(
                app.clone()
                    .oneshot(post_request(&route, &cookie, bad_form)?)
                    .await?
                    .status(),
                status,
            );
        }
        let response = app
            .clone()
            .oneshot(post_request(&route, &cookie, form.clone())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let history = response.headers()[header::LOCATION].to_str()?;
        assert_eq!(history, format!("/{lang}/shop/history"));
        let history = app
            .clone()
            .oneshot(
                HttpRequest::get(history)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(history.status(), StatusCode::OK);
        assert!(body(history).await?.contains(operation));
        forms.push((route, form));
    }
    assert_eq!(counts().await?, (2, 2, 2));
    assert_eq!(domain.wallet.balance(buyer).await?.available, 0);

    // Existing accepted operations return their recorded decisions across a restart,
    // even when this unit kind is unavailable for new purchases.
    let app = make_app(Some((
        "PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS",
        Some("[]"),
    )));
    for (route, form) in forms {
        assert_eq!(
            app.clone()
                .oneshot(post_request(&route, &cookie, form)?)
                .await?
                .status(),
            StatusCode::SEE_OTHER,
        );
    }
    assert_eq!(counts().await?, (2, 2, 2));
    db.close().await
}

#[tokio::test]
async fn postgres_disabled_offer_cannot_issue_purchase_confirmation() -> TestResult {
    if !op_auth::enabled() || std::env::var("OTERYN_COIN_OP_AUTH_THRESHOLD").as_deref() != Ok("1") {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "web::tests::postgres_disabled_offer_cannot_issue_purchase_confirmation",
            ])
            .env("OTERYN_COIN_OP_AUTH_ENABLED", "true")
            .env("OTERYN_COIN_OP_AUTH_THRESHOLD", "1")
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("running 1 test"),
            "{stdout}"
        );
        return Ok(());
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let (buyer, character, world) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
         VALUES($1,'confirm@example.invalid',now(),'unused-test-hash','active','en')",
    )
    .bind(buyer)
    .execute(&db.pool)
    .await?;
    let d = domain(db.pool.clone());
    let premium = br#"{"contract_version":1,"offers":[{"offer_key":"premium-time-v2","currency":"COINS","unit_price":"25","max_quantity":1,"purchasable":true,"units":[{"product_id":"oteryn.premium_time","product_version":"2","unit_kind":"PREMIUM_TIME","grant_key":"premium_time","grant_revision":"1","quantity":5}]}]}"#;
    let revision = d.catalog.import(premium, buyer, &Policy).await?;
    d.catalog.activate(&revision, buyer, &Policy).await?;
    d.wallet
        .adjust(Uuid::now_v7(), buyer, 50, buyer, "fixture")
        .await?;
    let (cookie, csrf) = session(&db.pool, buyer).await?;

    for (lang, enabled) in [("en", false), ("pl", true)] {
        let mut d = domain(db.pool.clone());
        d.access = Arc::new(Target { character, world });
        d.purchases = Some(Arc::new(crate::purchase::database(
            db.pool.clone(),
            crate::purchase::Settings {
                purchase_enabled: true,
                delivery_enabled: true,
                environment: "testing".into(),
                source_authority: "shop-test".into(),
                peer_identity: "shop-test-peer".into(),
                enabled_unit_kinds: if enabled {
                    vec!["PREMIUM_TIME".into()]
                } else {
                    vec![]
                },
                ..Default::default()
            },
            true,
        )));
        let app = app(db.pool.clone(), Arc::new(d));
        let route = format!("/{lang}/shop");
        let operation = Uuid::now_v7();
        let form = format!(
            "_csrf={csrf}&operation={operation}&character={character}&world={world}&revision={revision}&offer=premium-time-v2&price=25&quantity=1"
        );
        let response = app
            .clone()
            .oneshot(post_request(
                &route,
                &cookie,
                format!("{form}&authorize=yes"),
            )?)
            .await?;
        let proof: Option<bool> = sqlx::query_scalar(
            "SELECT consumed_at IS NOT NULL FROM wallet_op_authorizations WHERE operation_id=$1",
        )
        .bind(operation)
        .fetch_optional(&db.pool)
        .await?;
        if !enabled {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert_eq!(proof, None);
            continue;
        }
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(proof, Some(false));
        assert!(body(response).await?.contains("name=\"proof\""));
        let code: String = sqlx::query_scalar(
            "SELECT split_part(text_body,'Code: ',2) FROM email_outbox
             WHERE account_id=$1 AND text_body LIKE '%'||$2::uuid::text||'%'",
        )
        .bind(buyer)
        .bind(operation)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(
            app.clone()
                .oneshot(post_request(&route, &cookie, format!("{form}&proof=bad"))?)
                .await?
                .status(),
            StatusCode::OK,
        );
        assert_eq!(
            app.oneshot(post_request(
                &route,
                &cookie,
                format!("{form}&proof={}", code.trim())
            )?)
            .await?
            .status(),
            StatusCode::SEE_OTHER,
        );
        let consumed: bool = sqlx::query_scalar(
            "SELECT consumed_at IS NOT NULL FROM wallet_op_authorizations WHERE operation_id=$1",
        )
        .bind(operation)
        .fetch_one(&db.pool)
        .await?;
        assert!(consumed);
    }
    assert_eq!(d.wallet.balance(buyer).await?.available, 25);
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
    d.purchases = Some(Arc::new(crate::purchase::Purchases::new(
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
    )));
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
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale) VALUES
         ($1,'order-owner@example.invalid',now(),'unused-test-hash','active','en'),
         ($2,'order-other@example.invalid',now(),'unused-test-hash','active','en')",
    )
    .bind(buyer)
    .bind(malformed_buyer)
    .execute(&db.pool)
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
    let data = std::str::from_utf8(CATALOG)?.replace("ITEM", "PREMIUM_TIME");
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

    let mut available = unavailable.clone();
    available.units[0].unit_kind = "PREMIUM_TIME".into();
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

struct QuotedCheckout(CheckoutTransferability);

impl TopUps for QuotedCheckout {
    fn test_checkout(&self) -> bool {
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
async fn postgres_sandbox_topup_requires_payments_and_wallet_and_keeps_checkout_status()
-> TestResult {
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
        let enabled = payments && wallet;
        let app = configured_router_from_lookup(
            db.pool.clone(),
            Some(Arc::new(QuotedCheckout(CheckoutTransferability::Immediate))),
            |key| match key {
                "OTERYN_SHOP_ENABLED" | "OTERYN_SHOP_TOP_UPS_ENABLED" => Some("true".into()),
                "OTERYN_PAYMENTS_ENABLED" => Some(payments.to_string()),
                "OTERYN_WALLET_ENABLED" => Some(wallet.to_string()),
                "OTERYN_PUBLIC_ORIGIN" => Some("https://portal.test".into()),
                _ => None,
            },
        );
        let pay = app
            .clone()
            .oneshot(post_request(
                &checkout,
                &cookie,
                format!("_csrf={csrf}&action=pay"),
            )?)
            .await?;
        let page = app
            .clone()
            .oneshot(
                HttpRequest::get(&checkout)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        if enabled {
            assert_eq!(pay.status(), StatusCode::SEE_OTHER);
            assert_eq!(pay.headers()[header::LOCATION], status);
            assert_eq!(page.status(), StatusCode::OK);
            assert!(body(page).await?.contains("value=\"pay\""));
            let invalid = app
                .clone()
                .oneshot(post_request(
                    &checkout,
                    &cookie,
                    format!("_csrf={csrf}&action=unknown"),
                )?)
                .await?;
            assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        } else {
            assert_eq!(pay.status(), StatusCode::NOT_FOUND);
            assert_eq!(page.status(), StatusCode::NOT_FOUND);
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
            "Payment pending. Test checkout is unavailable."
        }));
        assert_eq!(html.contains("href=\"/en/shop/coins\""), enabled);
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
        domain.top_ups = Some(Arc::new(QuotedCheckout(transferability)));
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
    let context = format!("{:x}", Sha256::digest(&raw));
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
