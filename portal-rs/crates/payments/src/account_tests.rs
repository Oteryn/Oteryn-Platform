use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn rejects_bad_paging() {
    for query in [
        "page=0",
        "page=-1",
        "page=10001",
        "page=9999999999999999999999",
        "page=1&page=2",
        "account_id=1",
        "page=a",
        "page=",
    ] {
        assert_eq!(paging(Some(query)), Err(StatusCode::BAD_REQUEST));
    }
    assert_eq!(paging(None), Ok(1));
    assert_eq!(paging(Some("page=2")), Ok(2));
}
#[test]
fn localized_responsive_semantics() -> TestResult {
    for lang in ["pl", "en"] {
        let locale = Locale::parse(lang).map_err(|_| "locale")?;
        for key in [
            "premium", "payments", "ACTIVE", "NONE", "status", "amount", "print",
        ] {
            assert!(!locale.text(key).is_empty());
        }
        let html = Page::new(locale, "payments").render()?;
        assert!(html.contains("width=device-width"));
        assert!(html.contains("<main"));
        assert!(html.contains("aria-label="));
        assert!(!html.contains("<table"));
    }
    Ok(())
}
#[tokio::test]
async fn anonymous_redirects_and_default_flag_hides_routes() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    for path in [
        "/en/panel/premium",
        "/en/panel/payments?page=bad",
        "/en/panel/payments/receipts/bad",
    ] {
        let response = router(pool.clone(), Flags::default())
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = router(
            pool.clone(),
            Flags {
                panel_premium_payments: true,
            },
        )
        .oneshot(Request::get(path).body(Body::empty())?)
        .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/en/login");
    }
    Ok(())
}
struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl std::ops::Deref for Database {
    type Target = PgPool;
    fn deref(&self) -> &Self::Target {
        &self.pool
    }
}
impl Database {
    async fn finish(self) -> TestResult {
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
async fn database() -> Result<Option<Database>, Box<dyn std::error::Error>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping account panel DB test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(None);
    };
    let admin = oteryn_db::lazy_pool(&url)?;
    let schema = format!("account_panel_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let search_path = format!("SET search_path TO {schema}");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .after_connect(move |connection, _| {
            let statement = search_path.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(statement))
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    // Exercise the storage contracts without the unrelated duplicate migration versions.
    for migration in [
        // Browser rotation retains the real identity resource before sessions.
        include_str!("../../../migrations/20261105155256_t03_accounts.sql"),
        include_str!("../../../migrations/20261105144852_t02_web_sessions.sql"),
        include_str!("../../../migrations/20261105220221_t08_sessions.sql"),
        include_str!("../../../migrations/20261105153000_t31_payments.sql"),
        include_str!("../../../migrations/20261105220215_t16_oauth.sql"),
        include_str!("../../../migrations/20261112100005_coin_native_orders.sql"),
        include_str!("../../../migrations/20261112100010_coin_native_reversals.sql"),
        include_str!("../../../migrations/20261130160000_order_expiry.sql"),
        include_str!("../../../migrations/20261105160000_t27_premium_ledger.sql"),
        include_str!("../../../migrations/20261105151420_t26_wallet.sql"),
        include_str!("../../../migrations/20261105220208_t29_wallet_wire.sql"),
        include_str!("../../../migrations/20261105160200_t28_catalog.sql"),
        include_str!("../../../migrations/20261105220104_t29_purchase.sql"),
        include_str!("../../../migrations/20261129140000_integration_coin_maturity_lots.sql"),
        include_str!("../../../migrations/20261130080000_stripe_events.sql"),
        include_str!("../../../migrations/20261130170000_money_stripe_recovery.sql"),
        include_str!("../../../migrations/20261205043001_payments_refund_surface.sql"),
    ] {
        sqlx::raw_sql(migration).execute(&pool).await?;
    }
    Ok(Some(Database {
        pool,
        admin,
        schema,
    }))
}
async fn login(
    Extension(session): Extension<BrowserSession>,
    State(account): State<Uuid>,
) -> StatusCode {
    match oteryn_web::session::rotate(
        &session,
        oteryn_web::session::PrivilegeChange::Login(account),
    )
    .await
    {
        Ok(()) => StatusCode::OK,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}
pub(crate) async fn cookie(
    pool: &PgPool,
    account: Uuid,
) -> Result<String, Box<dyn std::error::Error>> {
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,$1::text||'@example.invalid','test','active',clock_timestamp(),'en') ON CONFLICT (id) DO NOTHING")
        .bind(account)
        .execute(pool)
        .await?;
    let app = Router::new()
        .route("/login", get(login))
        .route_layer(middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            oteryn_web::session::middleware,
        ))
        .with_state(account);
    let response = app
        .oneshot(Request::get("/login").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_owned())
}
async fn seed(pool: &PgPool, account: Uuid) -> Result<(Uuid, Uuid), sqlx::Error> {
    let intent = Uuid::now_v7();
    let invoice = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES ($1,$2,'test',$1::text,1234,'PLN','succeeded')").bind(intent).bind(account).execute(pool).await?;
    sqlx::query("INSERT INTO invoices(id,intent_id,account_id,amount,currency) VALUES ($1,$2,$3,1234,'PLN')").bind(invoice).bind(intent).bind(account).execute(pool).await?;
    Ok((intent, invoice))
}
async fn request(
    pool: &PgPool,
    cookie: &str,
    path: &str,
) -> Result<Response, Box<dyn std::error::Error>> {
    Ok(router(
        pool.clone(),
        Flags {
            panel_premium_payments: true,
        },
    )
    .oneshot(
        Request::get(path)
            .header(header::COOKIE, cookie)
            .body(Body::empty())?,
    )
    .await?)
}
async fn cleanup(pool: &PgPool, account: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM invoices WHERE account_id=$1")
        .bind(account)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM payment_intents WHERE account_id=$1")
        .bind(account)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
        .bind(account)
        .execute(pool)
        .await?;
    Ok(())
}
#[tokio::test]
async fn db_own_history_and_receipt_with_session() -> TestResult {
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    let (intent, invoice) = seed(&pool, account).await?;
    let cookie = cookie(&pool, account).await?;
    for path in [
        "/en/panel/payments".to_owned(),
        format!("/en/panel/payments/receipts/{invoice}"),
    ] {
        let response = request(&pool, &cookie, &path).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains("1234 PLN"));
        assert!(html.contains(&if path.ends_with(&invoice.to_string()) {
            invoice.to_string()
        } else {
            intent.to_string()
        }));
    }
    let response = request(&pool, &cookie, "/en/panel/premium").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("No premium"));
    cleanup(&pool, account).await?;
    pool.finish().await?;
    Ok(())
}
#[tokio::test]
async fn db_other_accounts_receipt_is_404_and_history_is_private() -> TestResult {
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let owner = Uuid::now_v7();
    let other = Uuid::now_v7();
    let (intent, invoice) = seed(&pool, owner).await?;
    let cookie = cookie(&pool, other).await?;
    let response = request(
        &pool,
        &cookie,
        &format!("/en/panel/payments/receipts/{invoice}"),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = request(&pool, &cookie, "/en/panel/payments").await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(!html.contains(&intent.to_string()));
    assert!(!html.contains(&invoice.to_string()));
    cleanup(&pool, owner).await?;
    cleanup(&pool, other).await?;
    pool.finish().await?;
    Ok(())
}
#[tokio::test]
async fn db_paging_and_bad_input() -> TestResult {
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    for _ in 0..21 {
        seed(&pool, account).await?;
    }
    let cookie = cookie(&pool, account).await?;
    let response = request(&pool, &cookie, "/en/panel/payments").await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert_eq!(html.matches("<article").count(), 20);
    assert!(html.contains("rel=\"next\""));
    let response = request(&pool, &cookie, "/en/panel/payments?page=2").await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert_eq!(html.matches("<article").count(), 1);
    assert!(html.contains("rel=\"prev\""));
    for path in [
        "/en/panel/payments?page=0",
        "/en/panel/payments?page=1&page=2",
    ] {
        assert_eq!(
            request(&pool, &cookie, path).await?.status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        request(&pool, &cookie, "/en/panel/payments/receipts/bad")
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    cleanup(&pool, account).await?;
    pool.finish().await?;
    Ok(())
}

#[derive(Debug)]
struct KnownAccounts;
impl oteryn_store::premium::Accounts for KnownAccounts {
    fn state<'a>(
        &'a self,
        _: Uuid,
        _: &'a mut sqlx::PgConnection,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        oteryn_store::premium::AccountState,
                        oteryn_store::premium::Error,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async { Ok(oteryn_store::premium::AccountState::Known) })
    }
}
#[tokio::test]
async fn db_premium_status_end_date_and_account_isolation() -> TestResult {
    use oteryn_store::premium::{Change, Mutation, Operator, repository::Ledger};
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let owner = Uuid::now_v7();
    let other = Uuid::now_v7();
    let ledger = Ledger::new(pool.clone(), std::sync::Arc::new(KnownAccounts), true);
    let operator = Operator {
        actor: Uuid::now_v7(),
        confirmed_mfa: true,
        permission: "products.premium.manage".into(),
    };
    let value = ledger
        .mutate(
            &operator,
            &Mutation {
                account: owner,
                request: Uuid::now_v7(),
                change: Change::Grant(30),
                reason: "Account panel test grant".into(),
            },
        )
        .await?;
    let owner_cookie = cookie(&pool, owner).await?;
    let response = request(&pool, &owner_cookie, "/en/panel/premium").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Active"));
    assert!(
        html.contains(
            &date(OffsetDateTime::from_unix_timestamp(value.until)?).map_err(|_| "date")?
        )
    );
    let other_cookie = cookie(&pool, other).await?;
    let response = request(&pool, &other_cookie, "/en/panel/premium").await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("No premium"));
    ledger
        .mutate(
            &operator,
            &Mutation {
                account: owner,
                request: Uuid::now_v7(),
                change: Change::Revoke,
                reason: "Account panel test revocation".into(),
            },
        )
        .await?;
    let response = request(&pool, &owner_cookie, "/pl/panel/premium").await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Odebrane"));
    cleanup(&pool, owner).await?;
    cleanup(&pool, other).await?;
    pool.finish().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Chromium and PORTAL_BROWSER_MODULES with playwright-core and @axe-core/playwright"]
async fn db_browser_layout_labels_and_keyboard_at_360px() -> TestResult {
    let Some(database) = database().await? else {
        return Ok(());
    };
    let pool = database.pool.clone();
    let account = Uuid::now_v7();
    let (_, invoice) = seed(&pool, account).await?;
    let cookie = cookie(&pool, account).await?;
    let app = router(
        pool.clone(),
        Flags {
            panel_premium_payments: true,
        },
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let result = tokio::task::spawn_blocking(move || {
        std::process::Command::new(
            std::env::var("PORTAL_BROWSER_NODE").unwrap_or_else(|_| "node".into()),
        )
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/account_browser.cjs"
        ))
        .env("PORTAL_BROWSER_URL", format!("http://{address}"))
        .env("PORTAL_BROWSER_COOKIE", cookie)
        .env("PORTAL_BROWSER_RECEIPT", invoice.to_string())
        .status()
    })
    .await?;
    server.abort();
    cleanup(&pool, account).await?;
    database.finish().await?;
    assert!(result?.success());
    Ok(())
}

#[tokio::test]
async fn localized_chargeback_history() -> TestResult {
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    let (intent, _) = seed(&pool, account).await?;
    sqlx::query("UPDATE payment_intents SET state='chargeback' WHERE id=$1")
        .bind(intent)
        .execute(&*pool)
        .await?;
    let cookie = cookie(&pool, account).await?;
    for (lang, label) in [("en", "Chargeback"), ("pl", "Obciążenie zwrotne")] {
        let response = request(&pool, &cookie, &format!("/{lang}/panel/payments")).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(label), "missing history status {label}");
    }
    pool.finish().await
}

async fn settled_order(
    pool: &PgPool,
    owner: Uuid,
    matching_debit: bool,
) -> Result<(Uuid, OffsetDateTime), sqlx::Error> {
    use sha2::{Digest, Sha256};
    let order = Uuid::now_v7();
    let purchase = Uuid::now_v7();
    let wallet_operation = if matching_debit {
        purchase
    } else {
        Uuid::now_v7()
    };
    let unit = Uuid::now_v7();
    let line = Uuid::now_v7();
    let revision = format!("{:x}", Sha256::digest(line.as_bytes()));
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES ($1)")
        .bind(owner)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES ($1,'store_purchase',$2,-25)")
        .bind(wallet_operation).bind(owner).execute(pool).await?;
    sqlx::query("INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta) VALUES ($1,$2,$3,-25,0)")
        .bind(Uuid::now_v7()).bind(wallet_operation).bind(owner).execute(pool).await?;
    sqlx::query("INSERT INTO store_purchase_requests(purchase_request_id,account_id,request_bytes,request_digest,result,answer_bytes) VALUES ($1,$2,'{}',$3,'ACCEPTED','{}')")
        .bind(purchase).bind(owner).bind(&revision).execute(pool).await?;
    sqlx::query("INSERT INTO store_orders(order_id,purchase_request_id,account_id,character_id,world_id,wallet_operation_id,wallet_idempotency_key,currency,total_price) VALUES ($1,$2,$3,$4,$5,$6,$2::text,'COINS',25)")
        .bind(order).bind(purchase).bind(owner).bind(Uuid::now_v7()).bind(Uuid::now_v7()).bind(wallet_operation).execute(pool).await?;
    sqlx::query("INSERT INTO store_price_list_imports(catalog_revision,canonical_bytes,imported_by) VALUES ($1,'{}',$2)")
        .bind(&revision).bind(owner).execute(pool).await?;
    sqlx::query("INSERT INTO store_offers(catalog_revision,offer_key,currency,unit_price,max_quantity,purchasable,canonical_bytes) VALUES ($1,'premium','COINS',25,1,true,'{}')")
        .bind(&revision).execute(pool).await?;
    sqlx::query("INSERT INTO store_order_lines(line_id,order_id,catalog_revision,offer_key,quantity,unit_price) VALUES ($1,$2,$3,'premium',1,25)")
        .bind(line).bind(order).bind(&revision).execute(pool).await?;
    sqlx::query("INSERT INTO store_fulfilment_units(entitlement_id,line_id,unit_index,account_id,product_id,product_version,unit_kind,grant_key,grant_revision,quantity) VALUES ($1,$2,0,$3,'premium','1','PREMIUM_TIME','premium','1',7)")
        .bind(unit).bind(line).bind(owner).execute(pool).await?;
    sqlx::query("INSERT INTO premium_authority(account_id) VALUES ($1)")
        .bind(owner)
        .execute(pool)
        .await?;
    let end: OffsetDateTime = sqlx::query_scalar("INSERT INTO premium_ledger(request_id,account_id,actor_id,event_type,duration_days,reason_sha256,entitlement_id,lifecycle_revision,delta_seconds,effective_from,effective_until) VALUES ($1,$2,$2,'GRANT',7,decode(repeat('aa',32),'hex'),$3,1,604800,date_trunc('second',now()),date_trunc('second',now())+interval '7 days') RETURNING effective_until")
        .bind(unit).bind(owner).bind(Uuid::now_v7()).fetch_one(pool).await?;

    Ok((order, end))
}

#[tokio::test]
async fn premium_history_and_receipt_render_from_settled_order() -> TestResult {
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let owner = Uuid::now_v7();
    let owner_cookie = cookie(&pool, owner).await?;
    let other = Uuid::now_v7();
    let other_cookie = cookie(&pool, other).await?;
    let (order, end) = settled_order(&pool, owner, true).await?;

    let path = format!("/en/panel/premium?receipt={order}");
    let response = request(&pool, &owner_cookie, "/en/panel/premium").await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains(&path));
    assert!(html.contains("Active"));
    assert!(html.contains(&date(end).map_err(|_| "date")?));
    let response = request(&pool, &owner_cookie, &path).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    for value in [
        "Premium purchase receipt",
        "<dt>Coins charged</dt><dd>25</dd>",
        &order.to_string(),
        &date(end).map_err(|_| "date")?,
    ] {
        assert!(html.contains(value));
    }
    assert_eq!(
        request(&pool, &other_cookie, &path).await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        request(&pool, &owner_cookie, "/en/panel/premium?receipt=bad")
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let (order, _) = settled_order(&pool, other, false).await?;
    assert_eq!(
        request(
            &pool,
            &other_cookie,
            &format!("/en/panel/premium?receipt={order}")
        )
        .await?
        .status(),
        StatusCode::NOT_FOUND
    );
    pool.finish().await?;
    Ok(())
}

#[tokio::test]
async fn malformed_entitlement_revision_renders_unavailable() -> TestResult {
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let owner = Uuid::now_v7();
    let cookie = cookie(&pool, owner).await?;
    sqlx::query("INSERT INTO premium_authority(account_id) VALUES ($1)")
        .bind(owner)
        .execute(&*pool)
        .await?;
    sqlx::query("INSERT INTO premium_ledger(request_id,account_id,actor_id,event_type,duration_days,reason_sha256,entitlement_id,lifecycle_revision,delta_seconds,effective_from,effective_until) VALUES ($1,$2,$2,'GRANT',7,decode(repeat('aa',32),'hex'),$3,2,604800,date_trunc('second',now()),date_trunc('second',now())+interval '7 days')")
        .bind(Uuid::now_v7()).bind(owner).bind(Uuid::now_v7()).execute(&*pool).await?;
    let response = request(&pool, &cookie, "/en/panel/premium").await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Temporarily unavailable"));
    pool.finish().await?;
    Ok(())
}

#[tokio::test]
async fn pending_payments_are_listed_as_payments() -> TestResult {
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let owner = Uuid::now_v7();
    let cookie = cookie(&pool, owner).await?;
    let intent = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES ($1,$2,'test',$1::text,1234,'PLN','pending')")
        .bind(intent).bind(owner).execute(&*pool).await?;
    for (lang, payment, pending) in [
        ("en", "Payment", "Pending"),
        ("pl", "Płatność", "Oczekująca"),
    ] {
        let response = request(&pool, &cookie, &format!("/{lang}/panel/payments")).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(&format!("<h2>{payment}</h2>")));
        assert!(html.contains(pending));
        assert!(html.contains(&intent.to_string()));
        assert!(!html.contains("/payments/receipts/"));
    }
    pool.finish().await
}

#[tokio::test]
async fn cancelled_coin_order_is_labelled_in_payment_history() -> TestResult {
    let pool = database()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL must be set")?;
    let account = Uuid::now_v7();
    let cookie = cookie(&pool, account).await?;
    sqlx::query(
        "WITH intent AS (
             INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
             VALUES(uuidv7(),$1,'test','expiry-history',1234,'PLN','failed') RETURNING id
         ), quote AS (
             INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
             VALUES(uuidv7(),$1,uuidv7(),100,1234,'PLN',2,'testing',now()) RETURNING id,package_id
         )
         INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,
             currency,exponent,environment,payment_intent_id,state,code,cancelled_at)
         SELECT uuidv7(),$1,uuidv7(),quote.id,quote.package_id,100,1234,
             'PLN',2,'testing',intent.id,'failed','COIN_ORDER_CANCELLED',now()
         FROM quote CROSS JOIN intent",
    )
    .bind(account)
    .execute(&*pool)
    .await?;

    let response = request(&pool, &cookie, "/en/panel/payments").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Cancelled after 24 hours without payment"));
    pool.finish().await
}

#[tokio::test]
async fn db_round_two_history_only_links_matching_refund_surface() -> TestResult {
    let pool = database()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261128124000_gap_store_5_coin_order_review.sql"
    ))
    .execute(&*pool)
    .await?;
    let account = Uuid::now_v7();
    let own_cookie = cookie(&pool, account).await?;
    let foreign_cookie = cookie(&pool, Uuid::now_v7()).await?;
    let order: Uuid = sqlx::query_scalar(
        "WITH q AS (
            INSERT INTO coin_purchase_quotes
                (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
            VALUES (uuidv7(),$1,uuidv7(),100,499,'PLN',2,'stripe:testing',now()+'1 minute'::interval)
            RETURNING *
         ), p AS (
            INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state,created_at)
            VALUES(uuidv7(),$1,'stripe','cs_history_fixture',499,'PLN','succeeded',now()-interval '30 days')
            RETURNING *
         ), i AS (
            INSERT INTO invoices(id,intent_id,account_id,amount,currency)
            SELECT uuidv7(),id,account_id,amount,currency FROM p RETURNING *
         )
         INSERT INTO coin_purchase_orders
            (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,
             environment,payment_intent_id,state,code,receipt_id)
         SELECT uuidv7(),$1,uuidv7(),q.id,q.package_id,q.coins,q.minor_units,q.currency,q.exponent,
                q.environment,i.intent_id,'paid','COIN_ORDER_PAID',i.id FROM q,i RETURNING id",
    ).bind(account).fetch_one(&*pool).await?;
    // The paid order remains visible before its exact-lot inventory is available.
    let surface = Some(("stripe:testing".into(), "stripe"));
    let request = || {
        Request::get("/pl/panel/payments")
            .header(header::COOKIE, &own_cookie)
            .body(Body::empty())
    };
    let checkout_path = crate::coin::checkout_path(order);
    let checkout_href_prefix = format!("href=\"{checkout_path}");
    let checkout_href_suffix = |html: &str| {
        html.split_once(&checkout_href_prefix)
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(suffix, _)| suffix.to_owned())
    };
    let flags = Flags {
        panel_premium_payments: true,
    };
    let response = router_with_refunds(pool.pool.clone(), flags, surface.clone())
        .oneshot(request()?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert_eq!(checkout_href_suffix(&html), None);
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
        .bind(account)
        .execute(&*pool)
        .await?;
    sqlx::query(
        "WITH credit AS (
             INSERT INTO wallet_operations(id,kind,account_id,amount)
             SELECT payment_intent_id,'adjustment',payer_account_id,coins
             FROM coin_purchase_orders WHERE id=$1 RETURNING id,account_id,amount
         )
         INSERT INTO wallet_purchase_lots(purchase_id,account_id,credit_operation_id,provider,capture_id,
             method_code,sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
         SELECT $1,account_id,id,'stripe','ch_fixture','card',true,now(),now(),0,'fixture',amount,20
         FROM credit",
    ).bind(order).execute(&*pool).await?;
    let dir = std::env::temp_dir().join(format!("stripe-history-{}", Uuid::now_v7()));
    std::fs::create_dir(&dir)?;
    let key = dir.join("key");
    let webhook = dir.join("webhook");
    std::fs::write(&key, "sk_test_history_configuration_fixture")?;
    std::fs::write(&webhook, "whsec_history_configuration_fixture")?;
    let lookup = |name: &str| match name {
        "OTERYN_PAYMENTS_ENABLED" | "OTERYN_STRIPE_ENABLED" | "OTERYN_REFUNDS_ENABLED" => {
            Some("true".into())
        }
        "OTERYN_ENV" => Some("testing".into()),
        "OTERYN_PUBLIC_ORIGIN" => Some("https://portal.example.invalid".into()),
        "OTERYN_STRIPE_MERCHANT_ACCOUNT" => Some("acct_history".into()),
        "OTERYN_STRIPE_SECRET_KEY_FILE" => Some(key.display().to_string()),
        "OTERYN_STRIPE_WEBHOOK_SECRET_FILE" => Some(webhook.display().to_string()),
        _ => None,
    };
    let refund_off = refund_surface(&pool, |name| match name {
        "OTERYN_REFUNDS_ENABLED" => Some("false".into()),
        _ => lookup(name),
    });
    let settlement_off = refund_surface(&pool, |name| match name {
        "OTERYN_STRIPE_ENABLED" => Some("false".into()),
        _ => lookup(name),
    });
    let sales_off = refund_surface(&pool, |name| match name {
        "OTERYN_PAYMENTS_ENABLED" => Some("false".into()),
        _ => lookup(name),
    });
    let configured = refund_surface(&pool, lookup);
    assert!(
        crate::stripe::StripeProvider::configured_checkout(pool.pool.clone(), lookup).is_none()
    );
    let (settings, provider) =
        crate::stripe::StripeProvider::configured_settlement(pool.pool.clone(), lookup)
            .ok_or("Stripe settlement fixture")?;
    std::fs::remove_dir_all(dir)?;
    let coins = || {
        crate::coin_store::CoinPurchases::with_stripe(
            pool.pool.clone(),
            settings.clone(),
            provider.clone(),
            std::sync::Arc::new(crate::property_tests::Host(pool.pool.clone())),
        )
    };
    let checkout =
        |coins| crate::coin_http::router(pool.pool.clone(), Some(std::sync::Arc::new(coins)));
    let checkout_off = checkout(coins().without_test_refunds());
    let checkout_on = checkout(coins().with_test_refunds("stripe:testing"));
    let csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .fetch_one(&*pool)
            .await?;
    let get = async |app: Router, path: &str, cookie: &str| {
        let request = Request::get(path)
            .header(header::COOKIE, cookie)
            .body(Body::empty())?;
        Ok::<_, axum::http::Error>(app.oneshot(request).await?)
    };
    for (lang, label) in [("pl", "Szczegóły zwrotu"), ("en", "Refund details")] {
        let mut href = None;
        for (surface, cookie, visible) in [
            (surface.clone(), &own_cookie, true),
            (configured.clone(), &own_cookie, true),
            (sales_off.clone(), &own_cookie, true),
            (refund_off.clone(), &own_cookie, false),
            (settlement_off.clone(), &own_cookie, false),
            (None, &own_cookie, false),
            (Some(("testing".into(), "test")), &own_cookie, false),
            (
                Some(("stripe:preprod".into(), "stripe")),
                &own_cookie,
                false,
            ),
            (surface.clone(), &foreign_cookie, false),
        ] {
            let response = get(
                router_with_refunds(pool.pool.clone(), flags, surface),
                &format!("/{lang}/panel/payments"),
                cookie,
            )
            .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            let suffix = checkout_href_suffix(&html);
            assert_eq!(suffix.is_some(), visible);
            assert_eq!(html.contains(label), visible);
            if cookie == &own_cookie {
                assert!(html.contains(&format!("href=\"/{lang}/panel/payments/receipts/")));
            }
            if let Some(suffix) = suffix {
                href = Some(format!("{checkout_path}{suffix}"));
            }
        }

        let href = href.ok_or("missing refund details href")?;
        let response = get(checkout_on.clone(), &href, &own_cookie).await?;
        assert_eq!(response.status(), StatusCode::OK, "{href}");
        assert_eq!(href, format!("{checkout_path}?lang={lang}"));
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(&format!("<html lang=\"{lang}\">")));
        assert!(html.contains("name=\"refund_request\""));
        assert!(html.contains("max=\"20\""));

        let rejected = checkout_off
            .clone()
            .oneshot(
                Request::post(&href)
                    .header(header::COOKIE, &own_cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={csrf}&action=refund&coins=1&refund_request={}",
                        Uuid::now_v7()
                    )))?,
            )
            .await?;
        assert_eq!(rejected.status(), StatusCode::NOT_FOUND);

        let response = get(checkout_off.clone(), &href, &own_cookie).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(&order.to_string()));
        assert!(!html.contains("name=\"refund_request\""));

        let response = get(checkout_on.clone(), &href, &foreign_cookie).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = get(
            checkout_on.clone(),
            &format!("{href}?lang={lang}"),
            &own_cookie,
        )
        .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    sqlx::query("UPDATE wallet_purchase_lots SET remaining=0 WHERE purchase_id=$1")
        .bind(order)
        .execute(&*pool)
        .await?;
    let response = router_with_refunds(pool.pool.clone(), flags, surface)
        .oneshot(request()?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert_eq!(checkout_href_suffix(&html), None);
    pool.finish().await
}
