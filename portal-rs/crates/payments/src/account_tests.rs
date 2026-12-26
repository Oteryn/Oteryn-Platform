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
        "/en/panel/payments/statement?csv=true",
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
#[tokio::test]
async fn refund_checkout_link_preserves_locale() -> TestResult {
    let db = database()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let pool = &db.pool;
    let settings = crate::coin::CoinSettings::from_lookup(|key| match key {
        "PORTAL_COIN_PURCHASES_ENABLED" => Some("true".into()),
        "OTERYN_ENV" => Some("testing".into()),
        "OTERYN_PUBLIC_ORIGIN" => Some("https://portal.example".into()),
        _ => None,
    });
    let service = Arc::new(CoinPurchases::new(
        pool.clone(),
        settings,
        crate::TestProvider::new(&[9; 32])?,
        Arc::new(crate::property_tests::Host(pool.clone())),
    ));
    let app = crate::coin_http::router_with_login(pool.clone(), Some(service), true);
    for lang in ["pl", "en"] {
        let locale = Locale::parse(lang).map_err(|_| "locale")?;
        let mut page = Page::new(locale, "payments");
        let path = crate::coin::checkout_path(Uuid::now_v7());
        page.rows.push(Entry {
            id: Uuid::now_v7(),
            sale: Sale {
                amount: "100 PLN".into(),
                order: None,
                coins: None,
                sandbox: true,
                support: false,
            },
            status: locale.text("PAID"),
            date: "2026-01-01".into(),
            receipt: None,
            payment: None,
            credit: None,
            held_checkout: None,
            refund_checkout: Some(format!("{path}?lang={lang}")),
        });
        let html = page.render()?;
        let href = html
            .split("href=\"")
            .skip(1)
            .filter_map(|part| part.split_once('"'))
            .map(|(url, _)| url)
            .find(|url| url.starts_with(&path))
            .ok_or("missing refund checkout link")?;
        let response = app
            .clone()
            .oneshot(Request::get(href).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{href}");
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{lang}/login")
        );
        for (suffix, status) in [
            ("&stripe_return=success", StatusCode::SEE_OTHER),
            ("?lang=en", StatusCode::NOT_FOUND),
            ("&lang=pl", StatusCode::BAD_REQUEST),
        ] {
            let response = app
                .clone()
                .oneshot(Request::get(format!("{href}{suffix}")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), status, "{href}{suffix}");
        }
    }
    db.finish().await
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
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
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
    oteryn_db::migrate(&pool).await?;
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
        assert!(html.contains("<dd>PLN 12.34</dd>"));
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
            INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
            VALUES(uuidv7(),$1,'stripe','cs_history_fixture',499,'PLN','succeeded')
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
    sqlx::query(
        "WITH checkout AS (
            INSERT INTO stripe_checkouts(order_id,session_id,payment_intent,captured_at)
            VALUES($1,'cs_history_fixture','pi_history_fixture',now()) RETURNING order_id
         ), binding AS (
            INSERT INTO stripe_checkout_requests(order_id,environment,merchant,request_key,minor_units,currency,request_body,status)
            SELECT o.id,o.environment,'acct_qualification',o.payment_intent_id,o.minor_units,o.currency,'{}','bound'
            FROM coin_purchase_orders o JOIN checkout s ON s.order_id=o.id RETURNING *
         )
         INSERT INTO stripe_capture_evidence(order_id,environment,merchant,capture_id,payment_intent,captured_at,method,market,authentication,minor_units,currency)
         SELECT order_id,environment,merchant,'ch_fixture','pi_history_fixture',now(),'card','PL','authenticated',minor_units,currency FROM binding",
    ).bind(order).execute(&*pool).await?;
    let stripe = crate::stripe::tests::provider_for_refund_offer_fixture(pool.pool.clone());
    let dispatch = |environment: &str, stripe| {
        crate::refund_policy::Dispatch::for_checkout(pool.pool.clone(), environment.into(), stripe)
    };
    let surface = Some(dispatch("stripe:testing", Some(stripe.clone())));
    let request = || {
        Request::get("/pl/panel/payments")
            .header(header::COOKIE, &own_cookie)
            .body(Body::empty())
    };
    let assert_link = |html: &str, visible| {
        assert_eq!(
            html.contains(&format!("{}?lang=pl", crate::coin::checkout_path(order))),
            visible
        );
    };
    let flags = Flags {
        panel_premium_payments: true,
    };
    let response = router_with_refunds(pool.pool.clone(), flags, surface.clone())
        .oneshot(request()?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_link(
        &String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?,
        false,
    );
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
    for (surface, cookie, visible) in [
        (surface.clone(), &own_cookie, true),
        (None, &own_cookie, false),
        (Some(dispatch("testing", None)), &own_cookie, false),
        (
            Some(dispatch("stripe:preprod", Some(stripe))),
            &own_cookie,
            false,
        ),
        (surface.clone(), &foreign_cookie, false),
    ] {
        let response = router_with_refunds(pool.pool.clone(), flags, surface)
            .oneshot(
                Request::get("/pl/panel/payments")
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert_eq!(
            html.contains(&format!("{}?lang=pl", crate::coin::checkout_path(order))),
            visible
        );
    }
    sqlx::query("UPDATE wallet_purchase_lots SET remaining=0 WHERE purchase_id=$1")
        .bind(order)
        .execute(&*pool)
        .await?;
    let response = router_with_refunds(pool.pool.clone(), flags, surface)
        .oneshot(request()?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_link(
        &String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?,
        false,
    );
    pool.finish().await
}

async fn statement_session(
    pool: &PgPool,
    account: Uuid,
) -> Result<String, Box<dyn std::error::Error>> {
    let session = cookie(pool, account).await?;
    sqlx::query(
        "UPDATE web_sessions s SET authorization_generation=a.native_security_generation
        FROM accounts a WHERE a.id=s.account_id AND a.id=$1",
    )
    .bind(account)
    .execute(pool)
    .await?;
    Ok(session)
}

#[tokio::test]
async fn postgres_statement_owner_filters_cursor_and_concurrent_export() -> TestResult {
    let db = database().await?.ok_or("database required")?;
    let owner = Uuid::now_v7();
    let session = statement_session(&db, owner).await?;
    let stranger = Uuid::now_v7();
    let other = statement_session(&db, stranger).await?;
    let (foreign, _) = seed(&db, stranger).await?;
    let (intent, receipt) = seed(&db, owner).await?;
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
        .bind(owner)
        .execute(&*db)
        .await?;
    sqlx::query(
        "WITH ops AS (
           INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
           SELECT CASE WHEN n=1 THEN $2 ELSE uuidv7() END,
                  CASE WHEN n=1 THEN 'top_up' ELSE 'adjustment' END,$1,25,$1,
                  CASE WHEN n=1 THEN 'wallet-top-up:'||$2::uuid::text ELSE 'coin-purchase-reversal' END
           FROM generate_series(1,21) n RETURNING id
         )
         INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
         SELECT uuidv7(),id,$1,25,0 FROM ops"
    ).bind(owner).bind(intent).execute(&*db).await?;
    let path = "/en/panel/payments/statement";
    let first = request(&db, &session, path).await?;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(first.headers()[header::CACHE_CONTROL], "private, no-store");
    let first = String::from_utf8(to_bytes(first.into_body(), 65536).await?.to_vec())?;
    assert_eq!(first.matches("<article").count(), 20);
    let cursor = first
        .split_once("before=")
        .ok_or("next")?
        .1
        .split('"')
        .next()
        .ok_or("cursor")?;
    let (recent, _) = seed(&db, owner).await?;
    let next = request(&db, &session, &format!("{path}?before={cursor}")).await?;
    let next = String::from_utf8(to_bytes(next.into_body(), 65536).await?.to_vec())?;
    assert_eq!(next.matches("<article").count(), 2);
    assert!(!next.contains(&recent.to_string()));
    let both = format!("{first}{next}");
    assert!(!both.contains(&foreign.to_string()));
    assert_eq!(
        both.matches(&format!("/payments/receipts/{receipt}"))
            .count(),
        2
    );
    assert!(both.contains("Coins added"));
    assert!(both.contains("Balance adjustment"));
    let export = format!("{path}?kind=top_up&csv=true");
    let (left, right) = tokio::try_join!(
        request(&db, &session, &export),
        request(&db, &session, &export)
    )?;
    assert_eq!(left.status(), StatusCode::OK);
    assert_eq!(
        left.headers()[header::CONTENT_TYPE],
        "text/csv; charset=utf-8"
    );
    let csv = to_bytes(left.into_body(), 65536).await?;
    assert_eq!(csv, to_bytes(right.into_body(), 65536).await?);
    let csv = std::str::from_utf8(&csv)?;
    assert_eq!(csv.lines().count(), 2);
    assert!(csv.contains(&receipt.to_string()));
    assert!(!csv.contains(&foreign.to_string()));
    for (cookie, query) in [
        (&other, "kind=top_up"),
        (&session, "from=2000-01-01&to=2000-01-01"),
    ] {
        let response = request(&db, cookie, &format!("{path}?{query}&csv=true")).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            std::str::from_utf8(&to_bytes(response.into_body(), 65536).await?)?
                .lines()
                .count(),
            1
        );
    }
    for query in [
        "kind=unknown",
        "account_id=1",
        "before=bad",
        "csv=true&csv=false",
        "from=2024-01-01&to=2026-01-01",
    ] {
        assert_eq!(
            request(&db, &session, &format!("{path}?{query}"))
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
        SELECT uuidv7(),$1,'test',n::text,10,'PLN','pending' FROM generate_series(1,1000) n")
        .bind(owner).execute(&*db).await?;
    assert_eq!(
        request(&db, &session, &format!("{path}?csv=true"))
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    sqlx::query("UPDATE web_sessions SET authorization_generation=NULL WHERE account_id=$1")
        .bind(owner)
        .execute(&*db)
        .await?;
    assert_eq!(
        request(&db, &session, &export).await?.status(),
        StatusCode::FORBIDDEN
    );
    db.finish().await
}

#[tokio::test]
async fn postgres_statement_browser_credit_and_receipt() -> TestResult {
    let db = database().await?.ok_or("database required")?;
    let owner = Uuid::now_v7();
    let session = statement_session(&db, owner).await?;
    let (intent, invoice) = seed(&db, owner).await?;
    sqlx::query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,intended_payment_intent_id)
                 VALUES(uuidv7(),$1,'coins',25,1234,'PLN',$2)").bind(owner).bind(intent).execute(&*db).await?;
    let path = format!("/en/panel/payments/receipts/{invoice}");
    for (state, expected) in [
        ("pending", "Waiting for coins"),
        ("dead", "Coins are on hold"),
    ] {
        sqlx::query(
            "INSERT INTO outbox(kind,payload,idempotency_key,state)
                     VALUES('wallet.top_up',jsonb_build_object('intent_id',$1::text),$1,$2)
                     ON CONFLICT(kind,idempotency_key) DO UPDATE SET state=excluded.state",
        )
        .bind(intent.to_string())
        .bind(state)
        .execute(&*db)
        .await?;
        for url in [
            path.as_str(),
            "/en/panel/payments",
            "/en/panel/payments/statement?csv=true",
        ] {
            let response = request(&db, &session, url).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let text = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            assert!(text.contains("Paid") && text.contains(expected));
        }
    }
    db.finish().await
}

#[test]
fn sandbox_receipt_links_use_the_payment_in_both_languages() -> TestResult {
    for lang in ["en", "pl"] {
        let locale = Locale(lang);
        let payment = Uuid::now_v7();
        let mut page = Page::new(locale, "receipt");
        page.printable = true;
        page.rows.push(Entry {
            id: Uuid::now_v7(),
            sale: Sale {
                amount: "JPY 50".into(),
                order: Some(Uuid::now_v7()),
                coins: Some(25),
                sandbox: true,
                support: true,
            },
            payment: Some(payment),
            status: locale.text("refunded"),
            date: "2026-12-01".into(),
            receipt: None,
            credit: None,
            held_checkout: None,
            refund_checkout: None,
        });
        let html = page.render()?;
        assert!(html.contains(&format!("/{lang}/support/tickets/create?payment={payment}")));
        assert!(html.contains("?download=1") && html.contains("<dd>25</dd>"));
        page.rows[0].sale.support = false;
        assert!(!page.render()?.contains("/support/tickets/"));
    }
    Ok(())
}

#[tokio::test]
async fn postgres_receipt_download_keeps_the_original_sale() -> TestResult {
    let db = database().await?.ok_or("database required")?;
    let owner = Uuid::now_v7();
    let session = cookie(&db, owner).await?;
    let other = cookie(&db, Uuid::now_v7()).await?;
    let payment = Uuid::now_v7();
    let invoice = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES ($1,$2,'test','private-reference',250,'PLN','succeeded')")
        .bind(payment).bind(owner).execute(&*db).await?;
    let order:Uuid=sqlx::query_scalar("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id)
            VALUES(uuidv7(),$1,'coins',75,250,'PLN',$2) RETURNING operation_id")
        .bind(owner).bind(payment).fetch_one(&*db).await?;
    sqlx::query(crate::storage::ISSUE_RECEIPT)
        .bind(invoice)
        .bind(payment)
        .bind(owner)
        .bind(250_i64)
        .bind("PLN")
        .execute(&*db)
        .await?;
    let url = format!("/pl/panel/payments/receipts/{invoice}?download=1");
    assert_eq!(
        request(&db, &other, &url).await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        request(&db, &session, &format!("{url}&download=1"))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let download = || async {
        let response = request(&db, &session, &url).await?;
        assert_eq!(
            response.headers()[header::CONTENT_DISPOSITION],
            "attachment; filename=receipt.txt"
        );
        Ok::<_, Box<dyn std::error::Error>>(String::from_utf8(
            to_bytes(response.into_body(), 65536).await?.to_vec(),
        )?)
    };
    let original = download().await?;
    let refused = sqlx::query("UPDATE invoices SET line_coins=1 WHERE id=$1")
        .bind(invoice)
        .execute(&*db)
        .await;
    assert!(matches!(refused,Err(sqlx::Error::Database(e)) if e.code().as_deref()==Some("23514")));
    assert!(
        original.contains("2,50 zł")
            && original.contains("75")
            && original.contains(&order.to_string())
    );
    assert!(!original.contains("private-reference"));
    sqlx::query("UPDATE payment_intents SET state='refunded' WHERE id=$1")
        .bind(payment)
        .execute(&*db)
        .await?;
    assert_eq!(original, download().await?);
    db.finish().await
}
