use super::*;
use serde_json::json;
#[derive(Debug, Clone, Copy)]
struct Rules;
impl Collection for Rules {
    fn available(&self) -> bool {
        true
    }
    fn view(&self, state: &Value, _: Side) -> Result<Value> {
        Ok(json!({"turn":state["turn"]}))
    }
    async fn deck(
        &self,
        _: &mut Transaction<'_, Postgres>,
        owner: Uuid,
        deck: Uuid,
    ) -> Result<Value> {
        if owner != deck {
            return Err(Error::Refused);
        }
        Ok(json!({"owner":owner}))
    }
    async fn revalidate(
        &self,
        _: &mut Transaction<'_, Postgres>,
        owner: Uuid,
        snapshot: &Value,
    ) -> Result<()> {
        if snapshot["owner"] == json!(owner) {
            Ok(())
        } else {
            Err(Error::Refused)
        }
    }
    fn begin(&self, left: &Value, right: &Value) -> Result<Value> {
        Ok(json!({"left":left,"right":right,"turn":0}))
    }
    fn turn(&self, state: &Value, side: Side, action: &Value) -> Result<Turn> {
        if side != Side::Left || action != &json!({"attack":1}) || state["turn"] != 0 {
            return Err(Error::Invalid);
        }
        Ok(Turn {
            state: json!({"turn":1}),
            outcome: Some(Outcome::Left),
        })
    }
    async fn grant(
        &self,
        conn: &mut Transaction<'_, Postgres>,
        owner: Uuid,
        cards: &Value,
    ) -> Result<()> {
        sqlx::query("INSERT INTO t91_test_grants(owner,cards) VALUES($1,$2)")
            .bind(owner)
            .bind(cards)
            .execute(&mut **conn)
            .await?;
        Ok(())
    }
}
impl SetPayment for Rules {
    async fn debit(
        &self,
        conn: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        owner: Uuid,
        amount: i64,
        _: Uuid,
    ) -> Result<()> {
        let changed = sqlx::query(
            "UPDATE t91_test_balances SET balance=balance-$2 WHERE owner=$1 AND balance >= $2",
        )
        .bind(owner)
        .bind(amount)
        .execute(&mut **conn)
        .await?
        .rows_affected();
        if changed == 1 {
            Ok(())
        } else {
            Err(Error::Refused)
        }
    }
}
async fn database() -> std::result::Result<Option<PgPool>, Box<dyn std::error::Error>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("PostgreSQL test skipped: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(None);
    };
    let admin = PgPool::connect(&url).await?;
    let schema = format!("t91_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    admin.close().await;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |c, _| {
            let search = format!("SET search_path TO {schema}");
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(search)).execute(c).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    // Real identity and value eligibility are part of the purchase contract.
    oteryn_db::migrate(&pool).await?;
    sqlx::raw_sql("CREATE TABLE t91_test_balances(owner uuid PRIMARY KEY,balance bigint NOT NULL); CREATE TABLE t91_test_grants(owner uuid,cards jsonb);").execute(&pool).await?;
    Ok(Some(pool))
}
async fn account(pool: &PgPool) -> Result<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,$1::text||'@example.invalid','test','active',now(),'en')")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(id)
}
async fn cleanup(pool: PgPool) -> std::result::Result<(), sqlx::Error> {
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&pool)
        .await?;
    assert!(
        schema.starts_with("t91_")
            && schema
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    );
    oteryn_db::test_support::drop_fixture_schema(&pool, &schema).await?;
    pool.close().await;
    Ok(())
}
#[tokio::test]
async fn postgres_battle_consent_authorization_replay_and_rankings()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let a = account(&pool).await?;
    let b = account(&pool).await?;
    let outsider = account(&pool).await?;
    let s = Service::new(
        pool.clone(),
        Flags {
            pvp: true,
            sets: false,
        },
        Rules,
        Rules,
    );
    assert!(matches!(s.challenge(a, a, a).await, Err(Error::Invalid)));
    assert!(matches!(s.challenge(a, b, b).await, Err(Error::Refused)));
    let id = s.challenge(a, b, a).await?;
    assert!(matches!(s.battle(outsider, id).await, Err(Error::Refused)));
    assert!(matches!(s.accept(a, id, a).await, Err(Error::Refused)));
    s.accept(b, id, b).await?;
    let visible = s.battle(a, id).await?;
    assert!(visible.state.get("left").is_none());
    assert!(matches!(
        s.play(a, id, 0, json!({"attack":1})).await,
        Err(Error::Refused)
    ));
    assert!(matches!(
        s.play(a, id, 1, json!({"attack":9})).await,
        Err(Error::Invalid)
    ));
    let (first, second) = tokio::join!(
        s.play(a, id, 1, json!({"attack":1})),
        s.play(a, id, 1, json!({"attack":1}))
    );
    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    let rank = s.rankings(None).await?;
    assert_eq!(rank.len(), 2);
    assert_eq!(rank[0].account_id, a);
    assert_eq!(rank[0].points, 3);
    let declined = s.challenge(a, b, a).await?;
    s.decline(b, declined).await?;
    assert!(matches!(
        s.accept(b, declined, b).await,
        Err(Error::Refused)
    ));
    cleanup(pool).await?;
    Ok(())
}
#[tokio::test]
async fn postgres_tournament_capacity_ownership_and_completion()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let a = account(&pool).await?;
    let b = account(&pool).await?;
    let c = account(&pool).await?;
    let s = Service::new(
        pool.clone(),
        Flags {
            pvp: true,
            sets: false,
        },
        Rules,
        Rules,
    );
    assert!(matches!(
        s.create_tournament(a, 1).await,
        Err(Error::Invalid)
    ));
    let id = s.create_tournament(a, 2).await?;
    s.join(a, id, a).await?;
    assert!(matches!(s.start(a, id).await, Err(Error::Refused)));
    s.join(b, id, b).await?;
    assert!(matches!(s.join(c, id, c).await, Err(Error::Refused)));
    assert!(matches!(s.start(b, id).await, Err(Error::Refused)));
    s.start(a, id).await?;
    assert!(matches!(s.start(a, id).await, Err(Error::Refused)));
    let (battle, left): (Uuid, Uuid) =
        sqlx::query_as("SELECT id,left_account FROM collection_pvp_battles WHERE tournament_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    s.play(left, battle, 0, json!({"attack":1})).await?;
    let status: String =
        sqlx::query_scalar("SELECT status FROM collection_pvp_tournaments WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(status, "completed");
    assert_eq!(s.rankings(Some(id)).await?.len(), 2);
    cleanup(pool).await?;
    Ok(())
}
#[tokio::test]
async fn postgres_fixed_contents_price_replay_and_atomic_refusal()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let a = account(&pool).await?;
    let set = Uuid::now_v7();
    let request = Uuid::now_v7();
    sqlx::query("INSERT INTO t91_test_balances VALUES($1,20)")
        .bind(a)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO collection_pvp_sets(id,version,price,cards,published) VALUES($1,1,10,$2,true)",
    )
    .bind(set)
    .bind(json!({"monster-a":2}))
    .execute(&pool)
    .await?;
    let s = Service::new(
        pool.clone(),
        Flags {
            pvp: false,
            sets: true,
        },
        Rules,
        Rules,
    );
    assert_eq!(s.sets().await?[0].cards, json!({"monster-a":2}));
    assert!(matches!(
        s.buy_set(a, set, 1, 9, request).await,
        Err(Error::Refused)
    ));
    assert!(matches!(
        s.buy_set(a, set, 1, 10, Uuid::nil()).await,
        Err(Error::Invalid)
    ));
    let (first, second) = tokio::join!(
        s.buy_set(a, set, 1, 10, request),
        s.buy_set(a, set, 1, 10, request)
    );
    first?;
    second?;
    assert!(
        sqlx::query("UPDATE collection_pvp_sets SET price=11 WHERE id=$1")
            .bind(set)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(matches!(
        s.buy_set(a, set, 2, 10, request).await,
        Err(Error::Refused)
    ));
    let balance: i64 = sqlx::query_scalar("SELECT balance FROM t91_test_balances WHERE owner=$1")
        .bind(a)
        .fetch_one(&pool)
        .await?;
    assert_eq!(balance, 10);
    let grants: i64 = sqlx::query_scalar("SELECT count(*) FROM t91_test_grants")
        .fetch_one(&pool)
        .await?;
    assert_eq!(grants, 1);
    assert!(matches!(
        s.buy_set(a, set, 1, 10, Uuid::now_v7()).await,
        Err(Error::Refused)
    ));
    let unavailable_set = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO collection_pvp_sets(id,version,price,cards,published) VALUES($1,1,10,$2,true)",
    )
    .bind(unavailable_set)
    .bind(json!({"monster-b":1}))
    .execute(&pool)
    .await?;
    let failing = Service::new(
        pool.clone(),
        Flags {
            pvp: false,
            sets: true,
        },
        Unavailable,
        Rules,
    );
    assert!(matches!(
        failing
            .buy_set(a, unavailable_set, 1, 10, Uuid::now_v7())
            .await,
        Err(Error::Unavailable)
    ));
    let balance: i64 = sqlx::query_scalar("SELECT balance FROM t91_test_balances WHERE owner=$1")
        .bind(a)
        .fetch_one(&pool)
        .await?;
    assert_eq!(balance, 10);
    cleanup(pool).await?;
    Ok(())
}
#[tokio::test]
async fn flags_and_missing_adapters_deny_without_io() -> Result<()> {
    let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let s = Service::new(pool, Flags::default(), Unavailable, Unavailable);
    assert!(matches!(
        s.challenge(Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7())
            .await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(s.sets().await, Err(Error::Unavailable)));
    Ok(())
}

#[test]
fn navigation_follows_configured_collection_flags() {
    use oteryn_ui::{Account, Registry};

    let mut registry = Registry::default();
    crate::navigation::register(&mut registry);
    registry.login = true;
    let enabled = [
        "OTERYN_COLLECTION_PVP_ENABLED",
        "OTERYN_COLLECTION_SETS_ENABLED",
    ]
    .iter()
    .any(|key| std::env::var(key).as_deref() == Ok("true"));
    for lang in ["en", "pl"] {
        let chrome = registry.chrome(lang, "/", Account::Anonymous);
        assert_eq!(
            chrome.link("collection-pvp").map(|link| link.url.clone()),
            enabled.then(|| format!("/{lang}/collection-pvp"))
        );
    }
}

#[test]
fn fixed_contents_reject_unknown_random_and_bad_quantities() {
    for value in [
        json!({}),
        json!([]),
        json!({"rat":0}),
        json!({"rat":-1}),
        json!({"rat":1.5}),
        json!({"rat":"random"}),
        json!({"rat":101}),
    ] {
        assert!(validate_cards(&value).is_err());
    }
    assert!(validate_cards(&json!({"rat":2,"wolf":1})).is_ok());
}

pub(crate) async fn browser_login(
    pool: &PgPool,
    actor: Uuid,
) -> std::result::Result<(String, String), Box<dyn std::error::Error>> {
    use axum::{
        Extension, Router,
        body::{Body, to_bytes},
        extract::State,
        http::{Request, StatusCode, header},
        middleware,
        routing::get,
    };
    use oteryn_web::session::{self, BrowserSession, PrivilegeChange, SessionLayer};
    use tower::ServiceExt;

    async fn login(
        State(actor): State<Uuid>,
        Extension(session): Extension<BrowserSession>,
    ) -> std::result::Result<String, StatusCode> {
        session::rotate(&session, PrivilegeChange::AuthorizedLogin(actor, 1))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }
    let login = Router::new()
        .route("/login-test", get(login))
        .route_layer(middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            session::middleware,
        ))
        .with_state(actor);
    let response = login
        .oneshot(Request::get("/login-test").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing session cookie")?
        .to_owned();
    let csrf = String::from_utf8(to_bytes(response.into_body(), 4096).await?.to_vec())?;
    Ok((cookie, csrf))
}

#[tokio::test]
async fn postgres_browser_success_refusal_csrf_and_bad_input()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use oteryn_web::csrf::CsrfConfig;
    use tower::ServiceExt;
    let Some(pool) = database().await? else {
        return Ok(());
    };
    let a = account(&pool).await?;
    let (cookie, csrf) = browser_login(&pool, a).await?;
    let app = http::router(
        Service::new(
            pool.clone(),
            Flags {
                pvp: true,
                sets: true,
            },
            Rules,
            Rules,
        ),
        CsrfConfig {
            trusted_origins: vec!["https://portal.example.invalid".into()],
            ..CsrfConfig::default()
        },
    );
    crate::browser::assert_login_availability(app.clone(), "/pl/collection-pvp").await?;
    for (lang, title) in [("pl", "Kolekcja potworów"), ("en", "Monster collection")] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/collection-pvp"))
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::REFERRER_POLICY], "same-origin");
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(title));
        assert!(html.contains(&csrf));
        assert!(html.contains("width=device-width"));
        if let Ok(directory) = std::env::var("PORTAL_TEST_RENDER_DIR") {
            std::fs::write(
                std::path::Path::new(&directory).join(format!("collection-pvp-{lang}.html")),
                html,
            )?;
        }
    }
    for (body, status) in [
        (
            format!("op=create&capacity=2&_csrf={csrf}"),
            StatusCode::SEE_OTHER,
        ),
        (
            format!("op=create&capacity=bad&_csrf={csrf}"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            format!("op=start&id={}&_csrf={csrf}", Uuid::now_v7()),
            StatusCode::FORBIDDEN,
        ),
        ("op=create&capacity=2".into(), StatusCode::FORBIDDEN),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post("/en/collection-pvp")
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, "https://portal.example.invalid")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
            .await?;
        assert_eq!(response.status(), status);
    }
    let unsupported = app
        .clone()
        .oneshot(
            Request::put("/en/collection-pvp")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "https://portal.example.invalid")
                .header("x-csrf-token", &csrf)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(unsupported.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(
        unsupported.headers()[header::ALLOW]
            .to_str()?
            .contains("POST")
    );

    use sha2::{Digest, Sha256};
    sqlx::query(
        "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
         SELECT 'collection-pvp-action',$1,date_trunc('minute',statement_timestamp())+delta,60
         FROM unnest(ARRAY[interval '0',interval '1 minute']) AS offsets(delta)
         ON CONFLICT(limiter_name,key_hash,window_start) DO UPDATE SET count=60",
    )
    .bind(Sha256::digest(a.as_bytes()).to_vec())
    .execute(&pool)
    .await?;
    let response = app
        .oneshot(
            Request::post("/en/collection-pvp")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "https://portal.example.invalid")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("op=create&capacity=2&_csrf={csrf}")))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry_after: u32 = response.headers()[header::RETRY_AFTER].to_str()?.parse()?;
    assert!((1..=60).contains(&retry_after));
    let tournaments: i64 =
        sqlx::query_scalar("SELECT count(*) FROM collection_pvp_tournaments WHERE organizer=$1")
            .bind(a)
            .fetch_one(&pool)
            .await?;
    assert_eq!(tournaments, 1);
    let disabled = http::router(
        Service::new(pool.clone(), Flags::default(), Unavailable, Unavailable),
        CsrfConfig::default(),
    );
    assert_eq!(
        disabled
            .oneshot(Request::get("/en/collection-pvp").body(Body::empty())?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    cleanup(pool).await?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct WalletAuthority;
impl oteryn_wallet::AccountStateReader for WalletAuthority {
    async fn state(&self, _: &mut sqlx::PgConnection, _: Uuid) -> oteryn_wallet::AccountState {
        oteryn_wallet::AccountState::Active
    }
}
impl oteryn_wallet::TransferBlockCheck for WalletAuthority {
    async fn permission(
        &self,
        _: &mut sqlx::PgConnection,
        _: Uuid,
    ) -> oteryn_wallet::TransferPermission {
        oteryn_wallet::TransferPermission::Allowed
    }
}
impl oteryn_wallet::AuditHook for WalletAuthority {
    async fn adjustment(
        &self,
        _: &mut sqlx::PgConnection,
        _: &oteryn_wallet::AdjustmentAudit,
    ) -> bool {
        true
    }
}

#[tokio::test]
async fn postgres_store_wallet_receipt_cannot_buy_a_set()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("PostgreSQL test skipped: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let admin = PgPool::connect(&url).await?;
    let schema = format!("t91_wallet_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    admin.close().await;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |c, _| {
            let search = schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search)
                    .execute(c)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    sqlx::query("CREATE TABLE t91_test_grants(owner uuid,cards jsonb)")
        .execute(&pool)
        .await?;
    let owner = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,'set@example.invalid','unused','active',now(),'en')").bind(owner).execute(&pool).await?;
    let ledger = oteryn_wallet::Ledger::new(
        pool.clone(),
        oteryn_wallet::WalletFlags { enabled: true },
        WalletAuthority,
        WalletAuthority,
        WalletAuthority,
    );
    ledger
        .adjust(Uuid::now_v7(), owner, 200, owner, "synthetic test credit")
        .await?;
    let operation = Uuid::now_v7();
    let mut store_tx = pool.begin().await?;
    let receipt = ledger
        .clone()
        .with_adjustment_kind(oteryn_wallet::AdjustmentKind::StorePurchase)
        .adjust_in(
            &mut store_tx,
            operation,
            owner,
            -10,
            owner,
            &format!("store-purchase:{operation}"),
        )
        .await?;
    assert!(!receipt.replayed);
    store_tx.commit().await?;
    let set = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO collection_pvp_sets(id,version,price,cards,published) VALUES($1,1,10,$2,true)",
    )
    .bind(set)
    .bind(json!({"monster-a":2}))
    .execute(&pool)
    .await?;
    let service = Service::new(
        pool.clone(),
        Flags {
            pvp: false,
            sets: true,
        },
        Rules,
        WalletPayment::new(ledger.clone()),
    );
    assert!(matches!(
        service.buy_set(owner, set, 1, 10, operation).await,
        Err(Error::Refused)
    ));
    let grants: i64 = sqlx::query_scalar("SELECT count(*) FROM t91_test_grants")
        .fetch_one(&pool)
        .await?;
    assert_eq!(grants, 0);
    assert_eq!(ledger.balance(owner).await?.available, 190);
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;
    let token = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation)
        SELECT $1,id,$3,'card set test',now()+interval '1 hour',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$2")
        .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(owner).bind(&csrf).execute(&pool).await?;
    oteryn_db::test_support::coin_chargeback_hold(&pool, owner).await?;
    let app = http::router(
        Service::new(
            pool.clone(),
            Flags {
                pvp: false,
                sets: true,
            },
            Rules,
            WalletPayment::new(ledger.clone()),
        ),
        oteryn_web::csrf::CsrfConfig {
            trusted_origins: vec!["https://portal.example.invalid".into()],
            ..Default::default()
        },
    );
    for held in [true, false] {
        if !held {
            sqlx::query("DELETE FROM coin_purchase_holds WHERE account_id=$1")
                .bind(owner)
                .execute(&pool)
                .await?;
        }
        let response = app
            .clone()
            .oneshot(
                Request::post("/en/collection-pvp")
                    .header("cookie", format!("__Host-oteryn_session={token}"))
                    .header("origin", "https://portal.example.invalid")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={csrf}&op=buy&id={set}&version=1&price=10&request={}",
                        Uuid::now_v7()
                    )))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    ledger
        .adjust(Uuid::now_v7(), owner, 10, owner, "Synthetic debt repayment")
        .await?;
    // A fresh local purchase and its own retry remain valid.
    let fresh = Uuid::now_v7();
    service.buy_set(owner, set, 1, 10, fresh).await?;
    service.buy_set(owner, set, 1, 10, fresh).await?;
    assert_eq!(ledger.balance(owner).await?.available, 180);
    cleanup(pool).await?;
    Ok(())
}

#[tokio::test]
async fn lock_order_challenge_prepares_all_accounts_before_waiting()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let pool = database()
        .await?
        .ok_or("PostgreSQL is required for lock-order regression")?;
    let earlier = account(&pool).await?;
    let later = account(&pool).await?;
    assert!(earlier < later);
    let mut writer = pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(earlier)
        .execute(&mut *writer)
        .await?;
    let service = Service::new(
        pool.clone(),
        Flags {
            pvp: true,
            sets: false,
        },
        Rules,
        Rules,
    );
    let challenge = tokio::spawn(async move { service.challenge(later, earlier, later).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND wait_event_type='Lock')")
                .bind(blocker).fetch_one(&pool).await?;
            if waiting { return Ok::<_, sqlx::Error>(()); }
            tokio::task::yield_now().await;
        }
    }).await.map_err(|_| "challenge did not reach the observable account lock wait within 2 seconds")??;
    sqlx::query("SET LOCAL lock_timeout='250ms'")
        .execute(&mut *writer)
        .await?;
    let later_lock = sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(later)
        .execute(&mut *writer)
        .await;
    writer.rollback().await?;
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(4), challenge)
        .await
        .map_err(|_| "challenge did not finish after releasing account blocker")??;
    cleanup(pool).await?;
    assert!(
        later_lock.is_ok(),
        "challenge retained the later account while waiting for the earlier one: {later_lock:?}"
    );
    outcome?;
    Ok(())
}

async fn seed_rat(pool: &PgPool, revision: &str) -> Result<(Uuid, Uuid)> {
    let world = Uuid::now_v7();
    let card = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO world_versions(id,source_commit,status) VALUES($1,repeat($2,40),'ready')",
    )
    .bind(world)
    .bind(revision)
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES($1,'Creature','rat',$2,true)")
        .bind(world).bind(json!({
            "definition":{"identity":{"family":"Creature","key":"rat"},"client_projection":"ClientSafe"},
            "authoring":{"profile":{"details":{"display_name":"Rat","bestiary":{}}}}
        })).execute(pool).await?;
    sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES('Creature','rat',true) ON CONFLICT DO NOTHING")
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO collection_cards(id,definition,sprite) VALUES($1,$2,decode('01','hex'))")
        .bind(card).bind(json!({
            "id":card,"world_version":world,"kind":"Creature","key":"rat","race_key":"rat",
            "race_revision":"1","final_kill_threshold":1,"name":{"en":"Rat","pl":"Szczur"},"appearance_id":1
        })).execute(pool).await?;
    Ok((world, card))
}

fn platform_collection(pool: &PgPool) -> PlatformCollection {
    use crate::collection;
    use oteryn_world::{WorldOptions, WorldStore};

    PlatformCollection::new(
        collection::Collection::new(
            pool.clone(),
            WorldStore::new(pool.clone(), WorldOptions { enabled: true }),
            oteryn_playerdata::progress::ProgressStore::new(
                pool.clone(),
                Default::default(),
                Vec::new(),
            ),
            collection::Flags { collection: true },
            None,
        ),
        true,
    )
}

#[tokio::test]
async fn postgres_browser_join_refuses_rotated_tournament()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use oteryn_identity::export::{ExportConfig, stream_download};
    use oteryn_web::csrf::CsrfConfig;
    use oteryn_world::{WorldOptions, WorldStore};
    use tower::ServiceExt;

    let Some(pool) = database().await? else {
        return Ok(());
    };
    let organizer = account(&pool).await?;
    let entrant = account(&pool).await?;
    let (world_a, card_a) = seed_rat(&pool, "a").await?;
    let (world_b, card_b) = seed_rat(&pool, "b").await?;
    let activate = async |world| {
        sqlx::query("UPDATE world_active_version SET previous_version_id=version_id,version_id=$1 WHERE singleton")
            .bind(world).execute(&pool).await
    };
    activate(world_a).await?;
    let flags = Flags {
        pvp: true,
        sets: false,
    };
    let service = Service::new(pool.clone(), flags, platform_collection(&pool), Unavailable);
    let app = |flags| {
        http::router(
            Service::new(pool.clone(), flags, platform_collection(&pool), Unavailable),
            CsrfConfig {
                trusted_origins: vec!["https://portal.example.invalid".into()],
                ..CsrfConfig::default()
            },
        )
    };
    let deck = async |owner, card: Uuid| -> Result<Uuid> {
        // These are already purchased cards. The real adapter still qualifies
        // the entitlement and published card when saving and joining.
        sqlx::query(
            "WITH offer AS (
                INSERT INTO collection_pvp_sets(id,version,price,cards,published)
                VALUES(uuidv7(),1,10,$2,true) RETURNING id
             )
             INSERT INTO collection_pvp_purchases(id,account_id,set_id,version,price,cards)
             SELECT uuidv7(),$1,id,1,10,$2 FROM offer",
        )
        .bind(owner)
        .bind(json!({card.to_string():1}))
        .execute(&pool)
        .await?;
        let name = card.to_string();
        service.save_deck(owner, &name, &[card]).await?;
        Ok(sqlx::query_scalar(
            "SELECT id FROM collection_pvp_owned_decks WHERE account_id=$1 AND name=$2",
        )
        .bind(owner)
        .bind(name)
        .fetch_one(&pool)
        .await?)
    };
    let organizer_deck = deck(organizer, card_a).await?;
    let entrant_deck_a = deck(entrant, card_a).await?;
    let tournament = service.create_tournament(organizer, 2).await?;
    let (organizer_cookie, organizer_csrf) = browser_login(&pool, organizer).await?;
    let (cookie, csrf) = browser_login(&pool, entrant).await?;
    let post = async |router: &Router,
                      lang: &str,
                      cookie: &str,
                      body: String|
           -> std::result::Result<StatusCode, axum::http::Error> {
        Ok(router
            .clone()
            .oneshot(
                Request::post(format!("/{lang}/collection-pvp"))
                    .header(header::COOKIE, cookie)
                    .header(header::ORIGIN, "https://portal.example.invalid")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
            .await
            .expect("infallible router")
            .status())
    };
    let get = async |router: &Router, path: &str| -> std::result::Result<_, axum::http::Error> {
        Ok(router
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await
            .expect("infallible router"))
    };
    let join_form = |id: Uuid, deck: Uuid| format!("op=join&id={id}&deck={deck}&_csrf={csrf}");
    let join = async |router: &Router, lang: &str, id, deck| {
        post(router, lang, &cookie, join_form(id, deck)).await
    };
    let initial_app = app(flags);
    assert_eq!(
        post(
            &initial_app,
            "pl",
            &organizer_cookie,
            format!("op=join&id={tournament}&deck={organizer_deck}&_csrf={organizer_csrf}")
        )
        .await?,
        StatusCode::SEE_OTHER,
    );
    let disabled = app(Flags::default());
    for (lang, label) in [("en", "Join a tournament"), ("pl", "Dołącz do turnieju")] {
        let path = format!("/{lang}/collection-pvp");
        let page = get(&initial_app, &path).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(page.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(label));
        assert_eq!(get(&disabled, &path).await?.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            join(&disabled, lang, tournament, entrant_deck_a).await?,
            StatusCode::NOT_FOUND
        );
    }
    for (form, status) in [
        (
            format!("op=join&id={tournament}&deck={entrant_deck_a}"),
            StatusCode::FORBIDDEN,
        ),
        (
            format!("op=join&id={tournament}&deck=bad-id&_csrf={csrf}"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (join_form(tournament, organizer_deck), StatusCode::FORBIDDEN),
    ] {
        assert_eq!(post(&initial_app, "en", &cookie, form).await?, status);
    }
    drop(initial_app);

    activate(world_b).await?;
    let entrant_deck_b = deck(entrant, card_b).await?;
    let restarted_app = app(flags);
    let original = vec![(
        organizer,
        json!({"character":null,"world":world_a,"cards":[card_a]}),
    )];
    for lang in ["en", "pl"] {
        let page = get(&restarted_app, &format!("/{lang}/collection-pvp")).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(page.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(&format!(r#"data-tournament="{tournament}""#)));
        assert!(html.contains("1 / 2"));
        assert!(!html.contains(r#"name="op" value="join""#));
        let status = join(&restarted_app, lang, tournament, entrant_deck_b).await?;
        let entries: Vec<(Uuid, Value)> = sqlx::query_as(
            "SELECT account_id,deck FROM collection_pvp_entries WHERE tournament_id=$1 ORDER BY account_id",
        )
        .bind(tournament)
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            (status, &entries),
            (StatusCode::FORBIDDEN, &original),
            "stale {lang} Join"
        );
    }
    let standings = format!("/en/collection-pvp?standings={tournament}");
    assert_eq!(
        get(&restarted_app, &standings).await?.status(),
        StatusCode::FORBIDDEN
    );

    let (_, session) = cookie.split_once('=').ok_or("missing session value")?;
    sqlx::query(
        "UPDATE web_sessions SET sudo_until=now()+interval '5 minutes' WHERE account_id=$1",
    )
    .bind(entrant)
    .execute(&pool)
    .await?;
    let export = async || -> std::result::Result<Value, Box<dyn std::error::Error>> {
        let body = stream_download(&pool, &ExportConfig { enabled: true }, session)
            .await
            .map_err(|status| status.to_string())?;
        Ok(serde_json::from_slice(&to_bytes(body, 65536).await?)?)
    };
    assert_eq!(export().await?["collection_pvp_entries"], json!([]));

    let current_tournament = service.create_tournament(organizer, 2).await?;
    for status in [StatusCode::SEE_OTHER, StatusCode::FORBIDDEN] {
        assert_eq!(
            join(&restarted_app, "en", current_tournament, entrant_deck_b).await?,
            status,
        );
    }
    let exported = export().await?;
    let exported_entries = exported["collection_pvp_entries"]
        .as_array()
        .ok_or("missing exported entries")?;
    assert_eq!(exported_entries.len(), 1);
    assert_eq!(
        exported_entries[0]["tournament_id"],
        json!(current_tournament)
    );
    assert_eq!(exported_entries[0]["deck"]["world"], json!(world_b));

    let world = WorldStore::new(pool.clone(), WorldOptions { enabled: true });
    assert_eq!(world.rollback().await?, world_a);
    assert_eq!(
        join(&restarted_app, "pl", tournament, entrant_deck_a).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(
            &restarted_app,
            "en",
            &organizer_cookie,
            format!("op=start&id={tournament}&_csrf={organizer_csrf}")
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        get(&restarted_app, &standings).await?.status(),
        StatusCode::OK
    );
    let fixture: (Value, Value) = sqlx::query_as(
        "SELECT left_deck,right_deck FROM collection_pvp_battles WHERE tournament_id=$1 AND status='active'",
    ).bind(tournament).fetch_one(&pool).await?;
    assert_eq!(fixture.0["world"], json!(world_a));
    assert_eq!(fixture.1["world"], json!(world_a));
    cleanup(pool).await?;
    Ok(())
}

#[tokio::test]
async fn postgres_published_cards_fund_a_qualifying_tournament()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use oteryn_wallet::{Ledger, WalletFlags, wire::DatabasePolicy};

    let Some(pool) = database().await? else {
        return Ok(());
    };
    let left = account(&pool).await?;
    let right = account(&pool).await?;
    let (world, card) = seed_rat(&pool, "a").await?;
    let set = Uuid::now_v7();
    let bad_set = Uuid::now_v7();
    sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
        .bind(world)
        .execute(&pool)
        .await?;
    for (sku, contents) in [
        (set, json!({card.to_string():2})),
        (bad_set, json!({"rat":1})),
    ] {
        sqlx::query("INSERT INTO collection_pvp_sets(id,version,price,cards,published) VALUES($1,1,10,$2,true)")
            .bind(sku).bind(contents).execute(&pool).await?;
    }
    let service = Service::new(
        pool.clone(),
        Flags {
            pvp: true,
            sets: true,
        },
        platform_collection(&pool),
        platform::payment(pool.clone(), true),
    );
    let wallet = Ledger::new(
        pool.clone(),
        WalletFlags { enabled: true },
        DatabasePolicy,
        DatabasePolicy,
        WalletAuthority,
    );
    assert!(matches!(
        service.buy_set(left, set, 1, 10, Uuid::now_v7()).await,
        Err(Error::Refused)
    ));
    assert!(matches!(
        service.save_deck(left, "Rat", &[card]).await,
        Err(Error::Refused)
    ));
    for actor in [left, right] {
        wallet
            .adjust(Uuid::now_v7(), actor, 40, actor, "Test credit")
            .await?;
        assert!(matches!(
            service.buy_set(actor, bad_set, 1, 10, Uuid::now_v7()).await,
            Err(Error::Invalid)
        ));
        assert_eq!(wallet.balance(actor).await?.available, 40);
        let operation = Uuid::now_v7();
        service.buy_set(actor, set, 1, 10, operation).await?;
        service.buy_set(actor, set, 1, 10, operation).await?;
        assert!(matches!(
            service.buy_set(actor, set, 1, 10, Uuid::now_v7()).await,
            Err(Error::Refused)
        ));
        assert_eq!(wallet.balance(actor).await?.available, 30);
        let entitlement: Value = sqlx::query_scalar(
            "SELECT cards FROM collection_pvp_purchases WHERE id=$1 AND account_id=$2",
        )
        .bind(operation)
        .bind(actor)
        .fetch_one(&pool)
        .await?;
        assert_eq!(entitlement, json!({card.to_string():2}));
        assert!(matches!(
            service.save_deck(actor, "Rat", &[card, card]).await,
            Err(Error::Invalid)
        ));
        service.save_deck(actor, "Rat", &[card]).await?;
    }
    let deck_id = async |owner| -> std::result::Result<Uuid, sqlx::Error> {
        sqlx::query_scalar("SELECT id FROM collection_pvp_owned_decks WHERE account_id=$1")
            .bind(owner)
            .fetch_one(&pool)
            .await
    };
    let left_deck = deck_id(left).await?;
    let right_deck = deck_id(right).await?;
    assert!(matches!(
        service.challenge(left, right, right_deck).await,
        Err(Error::Refused)
    ));
    let tournament = service.create_tournament(left, 2).await?;
    service.join(left, tournament, left_deck).await?;
    service.join(right, tournament, right_deck).await?;
    assert!(matches!(
        service.start(right, tournament).await,
        Err(Error::Refused)
    ));
    service.start(left, tournament).await?;
    let id: Uuid =
        sqlx::query_scalar("SELECT id FROM collection_pvp_battles WHERE tournament_id=$1")
            .bind(tournament)
            .fetch_one(&pool)
            .await?;
    let first = service.battle(left, id).await?;
    assert!(matches!(
        service
            .play(left, id, first.revision, json!("teleport"))
            .await,
        Err(Error::Invalid)
    ));
    service
        .play(left, id, first.revision, json!("strike"))
        .await?;
    let waiting = service.battle(left, id).await?;
    assert_eq!(waiting.state["waiting"], true);
    assert_eq!(service.battle(right, id).await?.state["waiting"], false);
    assert!(matches!(
        service
            .play(left, id, waiting.revision, json!("guard"))
            .await,
        Err(Error::Refused)
    ));
    service
        .play(right, id, waiting.revision, json!("strike"))
        .await?;
    for _ in 0..4 {
        let current = service.battle(left, id).await?;
        if current.status == "completed" {
            break;
        }
        service
            .play(left, id, current.revision, json!("strike"))
            .await?;
        service
            .play(right, id, current.revision + 1, json!("strike"))
            .await?;
    }
    assert_eq!(service.battle(left, id).await?.status, "completed");
    assert_eq!(service.tournaments(left).await?[0].status, "completed");
    assert_eq!(service.rankings(Some(tournament)).await?.len(), 2);
    for _ in 0..9 {
        service.create_tournament(left, 2).await?;
    }
    assert!(matches!(
        service.create_tournament(left, 2).await,
        Err(Error::Refused)
    ));
    service.save_deck(left, "Another deck", &[card]).await?;
    assert_tournaments_can_close_after_catalogue_rotation(
        &service, &pool, left, right, left_deck, right_deck,
    )
    .await?;
    cleanup(pool).await?;
    Ok(())
}

async fn assert_tournaments_can_close_after_catalogue_rotation(
    service: &Service<PlatformCollection, impl SetPayment>,
    pool: &PgPool,
    left: Uuid,
    right: Uuid,
    left_deck: Uuid,
    right_deck: Uuid,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use oteryn_web::csrf::CsrfConfig;
    use tower::ServiceExt;

    let registration = service.create_tournament(right, 2).await?;
    let active = service.create_tournament(right, 2).await?;
    for tournament in [registration, active] {
        service.join(left, tournament, left_deck).await?;
        service.join(right, tournament, right_deck).await?;
    }
    service.start(right, active).await?;
    let fixture: Uuid =
        sqlx::query_scalar("SELECT id FROM collection_pvp_battles WHERE tournament_id=$1")
            .bind(active)
            .fetch_one(pool)
            .await?;
    let before = service.battle(right, fixture).await?;
    service
        .play(right, fixture, before.revision, json!("strike"))
        .await?;
    let before = service.battle(right, fixture).await?;
    let previous_scores = service.rankings(None).await?;

    let app = http::router(
        Service::new(
            pool.clone(),
            service.flags,
            service.collection.clone(),
            platform::payment(pool.clone(), service.flags.sets),
        ),
        CsrfConfig {
            trusted_origins: vec!["https://portal.example.invalid".into()],
            ..CsrfConfig::default()
        },
    );
    let (owner_cookie, owner_csrf) = browser_login(pool, right).await?;
    let (entrant_cookie, entrant_csrf) = browser_login(pool, left).await?;
    let cancel = async |cookie: &str,
                        csrf: Option<&str>,
                        id: &str|
           -> std::result::Result<StatusCode, Box<dyn std::error::Error>> {
        let mut body = format!("op=cancel-tournament&id={id}");
        if let Some(csrf) = csrf {
            body.push_str(&format!("&_csrf={csrf}"));
        }
        Ok(app
            .clone()
            .oneshot(
                Request::post("/en/collection-pvp")
                    .header(header::COOKIE, cookie)
                    .header(header::ORIGIN, "https://portal.example.invalid")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
            .await?
            .status())
    };
    let active_id = active.to_string();
    let registration_id = registration.to_string();
    let healthy_cancel = cancel(&owner_cookie, Some(&owner_csrf), &active_id).await?;

    let new_world = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO world_versions(id,source_commit,status) VALUES($1,repeat('b',40),'ready')",
    )
    .bind(new_world)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO world_entities(version_id,kind,key,data,publishable)
         SELECT $1,kind,key,data,publishable FROM world_entities WHERE kind='Creature' AND key='rat'",
    )
    .bind(new_world)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE world_active_version SET previous_version_id=version_id,version_id=$1 WHERE singleton")
        .bind(new_world)
        .execute(pool)
        .await?;
    assert!(matches!(
        service.start(right, registration).await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        service
            .play(left, fixture, before.revision, json!("strike"))
            .await,
        Err(Error::Unavailable)
    ));
    assert_eq!(
        cancel(&owner_cookie, Some(&owner_csrf), &registration_id).await?,
        StatusCode::SEE_OTHER,
    );
    assert_eq!(healthy_cancel, StatusCode::FORBIDDEN);
    assert_eq!(
        cancel(&entrant_cookie, Some(&entrant_csrf), &active_id).await?,
        StatusCode::FORBIDDEN,
    );
    assert_eq!(
        cancel(&owner_cookie, None, &active_id).await?,
        StatusCode::FORBIDDEN,
    );
    assert_eq!(
        cancel(&owner_cookie, Some(&owner_csrf), "bad-id").await?,
        StatusCode::UNPROCESSABLE_ENTITY,
    );
    let page = app
        .clone()
        .oneshot(
            Request::get("/en/collection-pvp")
                .header(header::COOKIE, &owner_cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(page.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Cancel unavailable tournament"));
    assert!(!html.contains(r#"name="op" value="create""#));
    assert!(!html.contains(r#"name="op" value="play""#));

    assert_eq!(
        cancel(&owner_cookie, Some(&owner_csrf), &active_id).await?,
        StatusCode::SEE_OTHER,
    );
    assert_eq!(
        cancel(&owner_cookie, Some(&owner_csrf), &active_id).await?,
        StatusCode::FORBIDDEN,
    );
    let tournaments = service.tournaments(right).await?;
    for id in [registration, active] {
        let row = tournaments
            .iter()
            .find(|row| row.id == id)
            .ok_or("missing tournament")?;
        assert_eq!(row.status, "cancelled");
        assert_eq!(row.entrants, 2);
        assert!(service.rankings(Some(id)).await?.is_empty());
    }
    let after = service.battle(right, fixture).await?;
    assert_eq!(after.status, "cancelled");
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(after.state, json!({}));
    assert_eq!(after.winner, None);
    assert!(matches!(
        service
            .play(left, fixture, after.revision, json!("strike"))
            .await,
        Err(Error::Refused)
    ));
    let scores = service.rankings(None).await?;
    assert_eq!(
        serde_json::to_value(scores)?,
        serde_json::to_value(previous_scores)?
    );
    Ok(())
}

#[tokio::test]
async fn postgres_pvp_action_budget_rolls_back_if_session_revoked_during_row_wait()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let pool = database()
        .await?
        .ok_or("PostgreSQL is required for session lock regression")?;
    let actor = account(&pool).await?;
    let app = http::router(
        Service::new(
            pool.clone(),
            Flags {
                pvp: true,
                sets: false,
            },
            Rules,
            Rules,
        ),
        oteryn_web::csrf::CsrfConfig {
            trusted_origins: vec!["https://portal.example.invalid".into()],
            ..Default::default()
        },
    );
    for revoked in [true, false] {
        let (cookie, csrf) = browser_login(&pool, actor).await?;
        // Cover either side of a minute boundary during the request.
        sqlx::query("INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
            SELECT 'collection-pvp-action',sha256(uuid_send($1)),date_trunc('minute',clock_timestamp()) + offset_min * interval '1 minute',1
            FROM generate_series(-1,1) AS offset_min ON CONFLICT DO NOTHING")
            .bind(actor).execute(&pool).await?;
        let mut blocker = pool.begin().await?;
        sqlx::query("SELECT count FROM web_rate_limits WHERE limiter_name='collection-pvp-action' FOR UPDATE")
            .fetch_all(&mut *blocker).await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await?;
        let request = app.clone().oneshot(
            Request::post("/en/collection-pvp")
                .header("cookie", cookie)
                .header("origin", "https://portal.example.invalid")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("op=create&capacity=2&_csrf={csrf}")))?,
        );
        let release = async {
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))")
                        .bind(pid).fetch_one(&pool).await?;
                    if waiting { return Ok::<_, sqlx::Error>(()); }
                    tokio::task::yield_now().await;
                }
            }).await??;
            if revoked {
                sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
                    .bind(actor)
                    .execute(&pool)
                    .await?;
            }
            blocker.rollback().await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        };
        let (response, released) = tokio::join!(request, release);
        released?;
        assert_eq!(
            response?.status(),
            if revoked {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::SEE_OTHER
            }
        );
        let charged: i64 = sqlx::query_scalar("SELECT count(*) FROM web_rate_limits WHERE limiter_name='collection-pvp-action' AND count=2")
            .fetch_one(&pool).await?;
        let tournaments: i64 =
            sqlx::query_scalar("SELECT count(*) FROM collection_pvp_tournaments")
                .fetch_one(&pool)
                .await?;
        assert_eq!(charged, i64::from(!revoked));
        assert_eq!(tournaments, i64::from(!revoked));
    }
    cleanup(pool).await?;
    Ok(())
}

#[tokio::test]
async fn postgres_cancel_tournament_after_entrant_retention()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use oteryn_db::outbox::Cleanup;
    use oteryn_identity::termination::retention::Retention;
    use oteryn_web::csrf::CsrfConfig;
    use tower::ServiceExt;

    let Some(pool) = database().await? else {
        return Ok(());
    };
    let (pinned_world, card) = seed_rat(&pool, "a").await?;
    sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
        .bind(pinned_world)
        .execute(&pool)
        .await?;
    let collection = platform_collection(&pool);
    let owner = account(&pool).await?;
    let outsider = account(&pool).await?;
    let entrants = [account(&pool).await?, account(&pool).await?];
    let service = Service::new(
        pool.clone(),
        Flags {
            pvp: true,
            sets: false,
        },
        collection.clone(),
        platform::payment(pool.clone(), false),
    );
    let tournament = service.create_tournament(owner, 2).await?;
    let offer = Uuid::now_v7();
    let contents = json!({card.to_string(): 1});
    sqlx::query("INSERT INTO collection_pvp_sets(id,version,price,cards) VALUES($1,1,10,$2)")
        .bind(offer)
        .bind(&contents)
        .execute(&pool)
        .await?;
    for entrant in entrants {
        // Seed pre-existing receipts so this PvP-only test needs no wallet activity.
        sqlx::query(
            "INSERT INTO collection_pvp_purchases(id,account_id,set_id,version,price,cards)
             VALUES($1,$2,$3,1,10,$4)",
        )
        .bind(Uuid::now_v7())
        .bind(entrant)
        .bind(offer)
        .bind(&contents)
        .execute(&pool)
        .await?;
        service.save_deck(entrant, "Rat", &[card]).await?;
        let deck: Uuid =
            sqlx::query_scalar("SELECT id FROM collection_pvp_owned_decks WHERE account_id=$1")
                .bind(entrant)
                .fetch_one(&pool)
                .await?;
        service.join(entrant, tournament, deck).await?;
    }
    service.start(owner, tournament).await?;
    drop(service);

    sqlx::query("UPDATE accounts SET status='closed' WHERE id=ANY($1)")
        .bind(&entrants[..])
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at)
         SELECT entrant,now()-interval '32 days',now()-interval '31 days',now()-interval '31 days'
         FROM unnest($1::uuid[]) AS entrant",
    )
    .bind(&entrants[..])
    .execute(&pool)
    .await?;
    Retention(pool.clone()).clean().await?;
    Retention(pool.clone()).clean().await?;
    let disposed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM account_terminations WHERE account_id=ANY($1) AND disposed_at IS NOT NULL",
    )
    .bind(&entrants[..])
    .fetch_one(&pool)
    .await?;
    assert_eq!(disposed, 2);
    let entries: i64 =
        sqlx::query_scalar("SELECT count(*) FROM collection_pvp_entries WHERE tournament_id=$1")
            .bind(tournament)
            .fetch_one(&pool)
            .await?;
    assert_eq!(entries, 0);

    let fixture =
        async || -> std::result::Result<(String, i64, Value, Option<Uuid>), sqlx::Error> {
            sqlx::query_as(
                "SELECT status,revision,state,winner FROM collection_pvp_battles
             WHERE tournament_id=$1 AND left_deck->>'world'=$2 AND right_deck->>'world'=$2",
            )
            .bind(tournament)
            .bind(pinned_world.to_string())
            .fetch_one(&pool)
            .await
        };
    let before = fixture().await?;
    assert_eq!(before.0, "active");
    assert_ne!(before.2, json!({}));

    let app = |pvp, sets| {
        http::router(
            Service::new(
                pool.clone(),
                Flags { pvp, sets },
                collection.clone(),
                platform::payment(pool.clone(), sets),
            ),
            CsrfConfig {
                trusted_origins: vec!["https://portal.example.invalid".into()],
                ..CsrfConfig::default()
            },
        )
    };
    let enabled = app(true, false);
    let (cookie, csrf) = browser_login(&pool, owner).await?;
    let (foreign_cookie, foreign_csrf) = browser_login(&pool, outsider).await?;
    let command = format!("op=cancel-tournament&id={tournament}");
    let valid = format!("{command}&_csrf={csrf}");
    let foreign = format!("{command}&_csrf={foreign_csrf}");
    let invalid = format!("op=cancel-tournament&id=bad-id&_csrf={csrf}");
    let cancel = async |router: &axum::Router,
                        lang: &str,
                        cookie: &str,
                        body: &str|
           -> std::result::Result<
        axum::response::Response,
        Box<dyn std::error::Error>,
    > {
        let request = Request::post(format!("/{lang}/collection-pvp"))
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, "https://portal.example.invalid")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body.to_owned()))?;
        Ok(router.clone().oneshot(request).await?)
    };
    let page = async |router: &axum::Router,
                      lang: &str,
                      query: &str|
           -> std::result::Result<(StatusCode, String), Box<dyn std::error::Error>> {
        let request = Request::get(format!("/{lang}/collection-pvp{query}"))
            .header(header::COOKIE, &cookie)
            .body(Body::empty())?;
        let response = router.clone().oneshot(request).await?;
        let status = response.status();
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        Ok((status, html))
    };
    assert_eq!(
        cancel(&enabled, "en", &cookie, &valid).await?.status(),
        StatusCode::FORBIDDEN
    );

    let rotated = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO world_versions(id,source_commit,status) VALUES($1,repeat('b',40),'ready')",
    )
    .bind(rotated)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE world_active_version SET previous_version_id=version_id,version_id=$1 WHERE singleton")
        .bind(rotated)
        .execute(&pool)
        .await?;

    let disabled = app(false, false);
    let sets_only = app(false, true);
    let tournament_marker = format!("data-tournament=\"{tournament}\"");
    for (lang, label) in [
        ("en", "Cancel unavailable tournament"),
        ("pl", "Anuluj niedostępny turniej"),
    ] {
        assert_eq!(page(&disabled, lang, "").await?.0, StatusCode::NOT_FOUND);
        assert_eq!(
            cancel(&disabled, lang, &cookie, &valid).await?.status(),
            StatusCode::NOT_FOUND
        );
        let (status, html) = page(&sets_only, lang, "").await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains(&tournament_marker));
        assert_eq!(
            cancel(&sets_only, lang, &cookie, &valid).await?.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let older = format!("?tournaments_before={}", Uuid::now_v7());
        for query in ["", &older] {
            let (status, html) = page(&enabled, lang, query).await?;
            assert_eq!(status, StatusCode::OK);
            assert!(html.contains(&tournament_marker));
            assert!(html.contains(label), "missing {lang} cancellation form");
        }
    }

    for (actor_cookie, body, expected) in [
        (&foreign_cookie, &foreign, StatusCode::FORBIDDEN),
        (&cookie, &command, StatusCode::FORBIDDEN),
        (&cookie, &invalid, StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        assert_eq!(
            cancel(&enabled, "en", actor_cookie, body).await?.status(),
            expected
        );
    }
    assert_eq!(fixture().await?, before);
    let response = cancel(&enabled, "pl", &cookie, &valid).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/pl/collection-pvp");
    let cancelled = fixture().await?;
    assert_eq!(
        cancelled,
        ("cancelled".into(), before.1 + 1, json!({}), None)
    );

    // Rebuild the router over the same persisted data and replay the request.
    drop(enabled);
    let restarted = app(true, false);
    assert_eq!(
        cancel(&restarted, "en", &cookie, &valid).await?.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(fixture().await?, cancelled);
    let standings = format!("?standings={tournament}");
    for (lang, label) in [("en", "Cancelled"), ("pl", "Anulowano")] {
        let (status, html) = page(&restarted, lang, &standings).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&format!("{label} · 0 / 2")));
        assert!(!html.contains(r#"name="op" value="cancel-tournament""#));
    }
    let status: String =
        sqlx::query_scalar("SELECT status FROM collection_pvp_tournaments WHERE id=$1")
            .bind(tournament)
            .fetch_one(&pool)
            .await?;
    assert_eq!(status, "cancelled");
    cleanup(pool).await?;
    Ok(())
}

#[tokio::test]
async fn postgres_browser_battle_controls_follow_pinned_catalogue()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use oteryn_wallet::{Ledger, WalletFlags, wire::DatabasePolicy};
    use oteryn_web::csrf::CsrfConfig;
    use oteryn_world::{WorldOptions, WorldStore};
    use tower::ServiceExt;

    type TestResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn battle_panel(html: &str, id: Uuid) -> TestResult<&str> {
        let (_, article) = html
            .split_once(&format!(r#"data-battle="{id}">"#))
            .ok_or_else(|| format!("missing battle panel {id}"))?;
        Ok(article
            .split_once("</article>")
            .ok_or("unclosed battle panel")?
            .0)
    }

    let Some(pool) = database().await? else {
        return Ok(());
    };
    let left = account(&pool).await?;
    let right = account(&pool).await?;
    let (left_cookie, left_csrf) = browser_login(&pool, left).await?;
    let (right_cookie, right_csrf) = browser_login(&pool, right).await?;
    let make_service = |pvp, sets| {
        let catalogue = crate::collection::Collection::with_journal(
            pool.clone(),
            WorldStore::new(pool.clone(), WorldOptions { enabled: true }),
            None,
            crate::collection::Flags { collection: true },
        );
        Service::new(
            pool.clone(),
            Flags { pvp, sets },
            PlatformCollection::new(catalogue, true),
            platform::payment(pool.clone(), sets),
        )
    };
    let app = |pvp, sets| {
        http::router(
            make_service(pvp, sets),
            CsrfConfig {
                trusted_origins: vec!["https://portal.example.invalid".into()],
                ..CsrfConfig::default()
            },
        )
    };
    let get = async |app: axum::Router, path: &str, cookie: &str| -> TestResult<_> {
        let response = app
            .oneshot(
                Request::get(path)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?;
        let status = response.status();
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        Ok((status, html))
    };
    let post = async |app: axum::Router,
                      lang: &str,
                      cookie: &str,
                      csrf: &str,
                      form: &str|
           -> TestResult<StatusCode> {
        Ok(app
            .oneshot(
                Request::post(format!("/{lang}/collection-pvp"))
                    .header(header::COOKIE, cookie)
                    .header(header::ORIGIN, "https://portal.example.invalid")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("{form}&_csrf={csrf}")))?,
            )
            .await?
            .status())
    };
    let service = make_service(true, true);
    let wallet = Ledger::new(
        pool.clone(),
        WalletFlags { enabled: true },
        DatabasePolicy,
        DatabasePolicy,
        WalletAuthority,
    );
    for actor in [left, right] {
        wallet
            .adjust(Uuid::now_v7(), actor, 20, actor, "Test credit")
            .await?;
    }
    sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES('Creature','rat',true)")
        .execute(&pool)
        .await?;
    let rotate = async |commit: &str| -> TestResult<Uuid> {
        let world = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO world_versions(id,source_commit,status) VALUES($1,repeat($2,40),'ready')",
        )
        .bind(world)
        .bind(commit)
        .execute(&pool)
        .await?;
        sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES($1,'Creature','rat',$2,true)")
            .bind(world).bind(json!({
                "definition":{"identity":{"family":"Creature","key":"rat"},"client_projection":"ClientSafe"},
                "authoring":{"profile":{"details":{"display_name":"Rat","bestiary":{}}}}
            })).execute(&pool).await?;
        sqlx::query("UPDATE world_active_version SET previous_version_id=version_id,version_id=$1 WHERE singleton")
            .bind(world).execute(&pool).await?;
        Ok(world)
    };
    let publish_decks = async |world: Uuid, name: &str| -> TestResult<(Uuid, Uuid)> {
        let card = Uuid::now_v7();
        sqlx::query("INSERT INTO collection_cards(id,definition,sprite) VALUES($1,$2,decode('01','hex'))")
            .bind(card).bind(json!({
                "id":card,"world_version":world,"kind":"Creature","key":"rat","race_key":"rat",
                "race_revision":"1","final_kill_threshold":1,"name":{"en":"Rat","pl":"Szczur"},"appearance_id":1
            })).execute(&pool).await?;
        let set = Uuid::now_v7();
        sqlx::query("INSERT INTO collection_pvp_sets(id,version,price,cards,published) VALUES($1,1,10,$2,true)")
            .bind(set).bind(json!({card.to_string():1})).execute(&pool).await?;
        for actor in [left, right] {
            service.buy_set(actor, set, 1, 10, Uuid::now_v7()).await?;
            service.save_deck(actor, name, &[card]).await?;
        }
        Ok(sqlx::query_as("SELECT l.id,r.id FROM collection_pvp_owned_decks l
            JOIN collection_pvp_owned_decks r ON r.name=l.name WHERE l.account_id=$1 AND r.account_id=$2 AND l.name=$3")
            .bind(left).bind(right).bind(name).fetch_one(&pool).await?)
    };

    let world_a = rotate("a").await?;
    let (left_deck_a, right_deck_a) = publish_decks(world_a, "Deck A").await?;
    let fixture_tournament = service.create_tournament(left, 2).await?;
    service.join(left, fixture_tournament, left_deck_a).await?;
    service
        .join(right, fixture_tournament, right_deck_a)
        .await?;
    service.start(left, fixture_tournament).await?;
    let fixture =
        sqlx::query_scalar("SELECT id FROM collection_pvp_battles WHERE tournament_id=$1")
            .bind(fixture_tournament)
            .fetch_one(&pool)
            .await?;
    let challenge = service.challenge(left, right, left_deck_a).await?;
    let early_decline = service.challenge(left, right, left_deck_a).await?;
    let fixture_before = service.battle(right, fixture).await?;
    let challenge_before = service.battle(right, challenge).await?;
    let op = |panel: &str, name: &str| panel.contains(&format!(r#"name="op" value="{name}""#));

    for (lang, accept, decline, play) in [
        (
            "en",
            "Accept a challenge",
            "Decline a challenge",
            "Play a turn",
        ),
        ("pl", "Przyjmij wyzwanie", "Odrzuć wyzwanie", "Wykonaj turę"),
    ] {
        let path = format!("/{lang}/collection-pvp");
        let (status, html) = get(app(true, false), &path, &right_cookie).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(battle_panel(&html, challenge)?.contains(accept));
        assert!(battle_panel(&html, challenge)?.contains(decline));
        assert!(battle_panel(&html, fixture)?.contains(play));
        assert_eq!(
            get(app(false, false), &path, &right_cookie).await?.0,
            StatusCode::NOT_FOUND
        );
        let (status, html) = get(app(false, true), &path, &right_cookie).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("id=\"sets\""));
        assert!(!html.contains("data-battle="));
    }

    // Assert all three controls together so the base failure exposes both rotation stages.
    let controls = |html: &str| -> TestResult<[bool; 3]> {
        let pending = battle_panel(html, challenge)?;
        Ok([
            op(pending, "accept"),
            op(pending, "decline"),
            op(battle_panel(html, fixture)?, "play"),
        ])
    };
    let world_b = rotate("b").await?;
    let mut before_publication = Vec::new();
    for lang in ["en", "pl"] {
        let path = format!("/{lang}/collection-pvp");
        let (status, html) = get(app(true, false), &path, &right_cookie).await?;
        assert_eq!(status, StatusCode::OK);
        before_publication.push(controls(&html)?);
    }
    assert_eq!(
        post(
            app(true, false),
            "pl",
            &right_cookie,
            &right_csrf,
            &format!("op=decline&id={early_decline}")
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        service.battle(right, early_decline).await?.status,
        "declined"
    );

    let (left_deck_b, right_deck_b) = publish_decks(world_b, "Deck B").await?;
    let current = service.challenge(left, right, left_deck_b).await?;
    let restarted = app(true, false);
    for (lang, before_publication) in ["en", "pl"].into_iter().zip(before_publication) {
        let path = format!("/{lang}/collection-pvp");
        let (status, html) = get(restarted.clone(), &path, &right_cookie).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(op(battle_panel(&html, current)?, "accept"));

        let (status, older) = get(
            restarted.clone(),
            &format!("{path}?battles_before={current}"),
            &right_cookie,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!older.contains(&format!(r#"data-battle="{current}""#)));
        assert_eq!(
            [before_publication, controls(&html)?, controls(&older)?],
            [[false, true, false]; 3],
            "{lang}: Accept, Decline, Play before B publication, after B publication, and on the older page",
        );
    }

    let accept_stale = format!("op=accept&id={challenge}&deck={right_deck_b}");
    let decline = format!("op=decline&id={challenge}");
    let play_stale = format!(
        "op=play&id={fixture}&revision={}&action=%22strike%22",
        fixture_before.revision
    );
    for (cookie, csrf, form, expected) in [
        (
            &right_cookie,
            right_csrf.as_str(),
            accept_stale.as_str(),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            &right_cookie,
            right_csrf.as_str(),
            play_stale.as_str(),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            &left_cookie,
            left_csrf.as_str(),
            decline.as_str(),
            StatusCode::FORBIDDEN,
        ),
        (&right_cookie, "", decline.as_str(), StatusCode::FORBIDDEN),
        (
            &right_cookie,
            right_csrf.as_str(),
            "op=decline&id=bad-id",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            post(restarted.clone(), "en", cookie, csrf, form).await?,
            expected
        );
    }
    assert_eq!(
        post(
            app(false, false),
            "pl",
            &right_cookie,
            &right_csrf,
            &decline
        )
        .await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(app(false, true), "pl", &right_cookie, &right_csrf, &decline).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        serde_json::to_value(service.battle(right, fixture).await?)?,
        serde_json::to_value(&fixture_before)?
    );
    assert_eq!(
        serde_json::to_value(service.battle(right, challenge).await?)?,
        serde_json::to_value(&challenge_before)?
    );

    assert_eq!(
        post(
            restarted.clone(),
            "pl",
            &right_cookie,
            &right_csrf,
            &decline
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(
            restarted.clone(),
            "pl",
            &right_cookie,
            &right_csrf,
            &decline
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(service.battle(right, challenge).await?.status, "declined");
    let accept = format!("op=accept&id={current}&deck={right_deck_b}");
    assert_eq!(
        post(restarted.clone(), "en", &right_cookie, &right_csrf, &accept).await?,
        StatusCode::SEE_OTHER
    );
    let active = service.battle(right, current).await?;
    assert_eq!(active.status, "active");
    let (status, html) = get(restarted.clone(), "/en/collection-pvp", &right_cookie).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(op(battle_panel(&html, current)?, "play"));
    let play = format!(
        "op=play&id={current}&revision={}&action=%22strike%22",
        active.revision
    );
    assert_eq!(
        post(restarted.clone(), "en", &right_cookie, &right_csrf, &play).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(restarted.clone(), "en", &right_cookie, &right_csrf, &play).await?,
        StatusCode::FORBIDDEN
    );
    let played = service.battle(right, current).await?;
    assert_eq!(played.revision, active.revision + 1);
    assert_eq!(played.state["waiting"], true);

    sqlx::query(
        "UPDATE world_active_version SET version_id=$1,previous_version_id=$2 WHERE singleton",
    )
    .bind(world_a)
    .bind(world_b)
    .execute(&pool)
    .await?;
    let (status, html) = get(restarted, "/pl/collection-pvp", &right_cookie).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(op(battle_panel(&html, fixture)?, "play"));
    assert!(!op(battle_panel(&html, challenge)?, "decline"));
    cleanup(pool).await?;
    Ok(())
}

#[tokio::test]
async fn postgres_worker_expires_rotated_tournament_of_closed_organizer()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use oteryn_db::outbox::Cleanup;
    use oteryn_web::csrf::CsrfConfig;
    use oteryn_world::{WorldOptions, WorldStore};
    use tower::ServiceExt;

    let Some(pool) = database().await? else {
        return Ok(());
    };
    let organizer = account(&pool).await?;
    let left = account(&pool).await?;
    let right = account(&pool).await?;
    let other = account(&pool).await?;
    let original = Uuid::now_v7();
    let replacement = Uuid::now_v7();
    for version in [original, replacement] {
        sqlx::query(
            "INSERT INTO world_versions(id,source_commit,status) VALUES($1,repeat('a',40),'ready')",
        )
        .bind(version)
        .execute(&pool)
        .await?;
    }
    let activate = async |version| {
        sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
            .bind(version)
            .execute(&pool)
            .await
    };
    activate(original).await?;

    let flags = Flags {
        pvp: true,
        sets: false,
    };
    let world = WorldStore::new(pool.clone(), WorldOptions { enabled: true });
    let collection = PlatformCollection::new(
        crate::collection::Collection::with_journal(
            pool.clone(),
            world,
            None,
            crate::collection::Flags { collection: true },
        ),
        true,
    );
    let service = Service::new(pool.clone(), flags, collection.clone(), Unavailable);
    // Tournament creation requires a published card in the active catalogue.
    let card = super::fixed_sets_tests::seed_card(&pool, original, "rat", "Rat", "Szczur").await?;
    let orphan = service.create_tournament(organizer, 3).await?;
    let registration = service.create_tournament(organizer, 2).await?;
    let owned = service.create_tournament(left, 2).await?;
    let malformed = service.create_tournament(organizer, 2).await?;
    let unrotated = service.create_tournament(organizer, 2).await?;
    let cards = json!({card.to_string(): 1});
    let set = Uuid::now_v7();
    sqlx::query("INSERT INTO collection_pvp_sets(id,version,price,cards) VALUES($1,1,1,$2)")
        .bind(set)
        .bind(&cards)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO collection_pvp_purchases(id,account_id,set_id,version,price,cards)
         VALUES(uuidv7(),$1,$3,1,1,$4),(uuidv7(),$2,$3,1,1,$4)",
    )
    .bind(left)
    .bind(right)
    .bind(set)
    .bind(&cards)
    .execute(&pool)
    .await?;
    let deck = json!({"world":original,"character":null,"cards":[card]});
    let state = collection
        .turn(
            &collection.begin(&deck, &deck)?,
            Side::Left,
            &json!("strike"),
        )?
        .state;
    let fixture = Uuid::now_v7();
    let completed = Uuid::now_v7();
    // Seed the durable snapshots saved by previous versions, including a pending hidden move.
    for (tournament, actor, snapshot) in [
        (orphan, left, deck.clone()),
        (orphan, right, deck.clone()),
        (orphan, other, deck.clone()),
        (registration, right, deck.clone()),
        (owned, left, deck.clone()),
        (malformed, left, json!({"world":"invalid"})),
    ] {
        sqlx::query(
            "INSERT INTO collection_pvp_entries(tournament_id,account_id,deck) VALUES($1,$2,$3)",
        )
        .bind(tournament)
        .bind(actor)
        .bind(snapshot)
        .execute(&pool)
        .await?;
    }
    sqlx::query("UPDATE collection_pvp_tournaments SET status='active' WHERE id=$1")
        .bind(orphan)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO collection_pvp_battles
             (id,left_account,right_account,left_deck,right_deck,state,status,revision,winner,tournament_id)
         VALUES($1,$2,$3,$5,$5,$6,'active',4,NULL,$7),
               ($8,$2,$4,$5,$5,$6,'completed',9,$2,$7)",
    )
    .bind(fixture).bind(left).bind(right).bind(other).bind(&deck).bind(&state).bind(orphan)
    .bind(completed).execute(&pool).await?;
    let before_scores = serde_json::to_value(service.visible_rankings(left, Some(orphan)).await?)?;
    let (owner_cookie, owner_csrf) = browser_login(&pool, organizer).await?;
    let (entrant_cookie, entrant_csrf) = browser_login(&pool, right).await?;
    // Load the account state committed by the termination worker before catalogue rotation.
    sqlx::query("UPDATE accounts SET status='closed',password_hash='!closed',email_verified_at=NULL WHERE id=$1")
        .bind(organizer).execute(&pool).await?;

    let csrf_config = CsrfConfig {
        trusted_origins: vec!["https://portal.example.invalid".into()],
        ..CsrfConfig::default()
    };
    let app = http::router(
        Service::new(pool.clone(), flags, collection.clone(), Unavailable),
        csrf_config.clone(),
    );
    let disabled = http::router(
        Service::new(pool.clone(), Flags::default(), collection, Unavailable),
        csrf_config,
    );
    let post = async |router: &axum::Router,
                      cookie: &str,
                      body: String|
           -> std::result::Result<StatusCode, Box<dyn std::error::Error>> {
        Ok(router
            .clone()
            .oneshot(
                Request::post("/en/collection-pvp")
                    .header(header::COOKIE, cookie)
                    .header(header::ORIGIN, "https://portal.example.invalid")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
            .await?
            .status())
    };
    let play = format!("op=play&id={fixture}&revision=4&action=%22strike%22&_csrf={entrant_csrf}");
    let cancel = format!("op=cancel-tournament&id={orphan}");
    assert_eq!(
        post(
            &app,
            &entrant_cookie,
            play.replace("%22strike%22", "%22teleport%22")
        )
        .await?,
        StatusCode::UNPROCESSABLE_ENTITY,
    );
    activate(replacement).await?;
    assert_eq!(
        post(&app, &entrant_cookie, play.clone()).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        post(&app, &owner_cookie, format!("{cancel}&_csrf={owner_csrf}")).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            &app,
            &entrant_cookie,
            format!("{cancel}&_csrf={entrant_csrf}")
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&app, &entrant_cookie, cancel.clone()).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            &app,
            &entrant_cookie,
            format!("op=cancel-tournament&id=bad-id&_csrf={entrant_csrf}")
        )
        .await?,
        StatusCode::UNPROCESSABLE_ENTITY,
    );
    assert_eq!(
        post(&disabled, &entrant_cookie, play.clone()).await?,
        StatusCode::NOT_FOUND
    );

    assert!(
        expiry::TournamentExpiry::new(
            pool.clone(),
            Flags {
                pvp: false,
                sets: true
            },
            true
        )
        .is_none()
    );
    assert!(expiry::TournamentExpiry::new(pool.clone(), flags, false).is_none());
    let worker = expiry::TournamentExpiry::new(pool.clone(), flags, true)
        .ok_or("expiry worker must be enabled")?;
    // A catalogue rollback makes this tournament playable again before any sweep sees it.
    activate(original).await?;
    worker.clean().await?;
    assert_eq!(service.battle(right, fixture).await?.revision, 4);
    assert_eq!(service.battle(right, fixture).await?.status, "active");
    activate(replacement).await?;
    sqlx::query(
        "INSERT INTO collection_pvp_entries(tournament_id,account_id,deck) VALUES($1,$2,$3)",
    )
    .bind(unrotated)
    .bind(left)
    .bind(json!({"world":replacement}))
    .execute(&pool)
    .await?;

    // A worker racing an existing domain mutation skips the locked row and retries next tick.
    let mut lock = pool.begin().await?;
    sqlx::query("SELECT id FROM collection_pvp_tournaments WHERE id=$1 FOR UPDATE")
        .bind(orphan)
        .execute(&mut *lock)
        .await?;
    worker.clean().await?;
    assert_eq!(service.battle(right, fixture).await?.status, "active");
    lock.rollback().await?;
    worker.clean().await?;
    // A restarted worker uses fresh connections and replays the schedule against durable state.
    let restarted_pool = pool
        .options()
        .clone()
        .connect_with(pool.connect_options().as_ref().clone())
        .await?;
    expiry::TournamentExpiry::new(restarted_pool.clone(), flags, true)
        .ok_or("restarted expiry worker must be enabled")?
        .clean()
        .await?;
    restarted_pool.close().await;

    let after = service.battle(right, fixture).await?;
    assert_eq!(
        (
            after.status.as_str(),
            after.revision,
            after.state,
            after.winner
        ),
        ("cancelled", 5, json!({}), None)
    );
    assert_eq!(
        post(&app, &entrant_cookie, play).await?,
        StatusCode::FORBIDDEN
    );
    let tournament_statuses: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id,status FROM collection_pvp_tournaments WHERE id=ANY($1)")
            .bind(&[orphan, registration, owned, malformed, unrotated][..])
            .fetch_all(&pool)
            .await?;
    assert_eq!(tournament_statuses.len(), 5);
    for (id, status) in tournament_statuses {
        assert_eq!(
            status,
            if [orphan, registration].contains(&id) {
                "cancelled"
            } else {
                "registration"
            }
        );
    }
    let closed = service
        .tournaments(right)
        .await?
        .into_iter()
        .find(|t| t.id == orphan)
        .ok_or("cancelled tournament missing from the entrant's list")?;
    assert_eq!((closed.status.as_str(), closed.entrants), ("cancelled", 3));
    let result = service.battle(left, completed).await?;
    assert_eq!(
        (result.status.as_str(), result.revision, result.winner),
        ("completed", 9, Some(left))
    );
    assert_eq!(
        serde_json::to_value(service.visible_rankings(left, Some(orphan)).await?)?,
        before_scores
    );
    let event: Vec<(Option<Uuid>, Value, Value)> = sqlx::query_as(
        "SELECT actor,before,after FROM audit_log WHERE target=$1 AND action='collection.tournament.expired'",
    ).bind(orphan.to_string()).fetch_all(&pool).await?;
    assert_eq!(
        event,
        vec![(
            None,
            json!({"status":"active"}),
            json!({"status":"cancelled","reason":"closed_organizer_catalogue_rotated"})
        )]
    );

    for (lang, cancelled) in [("pl", "Anulowano"), ("en", "Cancelled")] {
        let page = app.clone().oneshot(
            Request::get(format!("/{lang}/collection-pvp?standings={orphan}&tournaments_before={}&battles_before={}", Uuid::max(), Uuid::max()))
                .header(header::COOKIE, &entrant_cookie)
                .body(Body::empty())?,
        ).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(page.into_body(), 65536).await?.to_vec())?;
        for panel in [
            format!("data-battle=\"{fixture}\""),
            format!("data-tournament=\"{orphan}\""),
        ] {
            let (_, panel) = html.split_once(&panel).ok_or("missing panel")?;
            let (panel, _) = panel.split_once("</article>").ok_or("unclosed panel")?;
            assert!(panel.contains(cancelled));
            assert!(!panel.contains("<form"));
        }
        assert!(html.contains(&format!("?standings={orphan}#rankings")));
        assert_eq!(
            disabled
                .clone()
                .oneshot(Request::get(format!("/{lang}/collection-pvp")).body(Body::empty())?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    cleanup(pool).await?;
    Ok(())
}
