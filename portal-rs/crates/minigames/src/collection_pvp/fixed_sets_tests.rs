use super::*;
use crate::collection;
use oteryn_wallet::{AdjustmentAudit, AuditHook, Ledger, WalletFlags, wire::DatabasePolicy};
use oteryn_world::{WorldOptions, WorldStore};
use serde_json::json;

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Clone, Copy)]
struct CreditAudit;

impl AuditHook for CreditAudit {
    async fn adjustment(&self, _: &mut PgConnection, event: &AdjustmentAudit) -> bool {
        event.amount > 0
    }
}

#[tokio::test]
async fn postgres_fixed_set_purchase_persists_exact_grants_or_rolls_back() -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("PostgreSQL test skipped: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let admin = PgPool::connect(&url).await?;
    let schema = format!("fixed_sets_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let search_path = format!("SET search_path TO {schema}");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .min_connections(4)
        .after_connect(move |conn, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(search_path))
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    let result = exercise(&pool).await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    result
}

async fn exercise(pool: &PgPool) -> TestResult {
    oteryn_db::migrate(pool).await?;
    let buyer = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
         VALUES($1,$1::text||'@example.invalid','test','active',now(),'en')",
    )
    .bind(buyer)
    .execute(pool)
    .await?;
    let world = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO world_versions(id,source_commit,status) VALUES($1,repeat('a',40),'ready')",
    )
    .bind(world)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
        .bind(world)
        .execute(pool)
        .await?;
    let rat = seed_card(pool, world, "rat", "Rat", "Szczur").await?;
    let bat = seed_card(pool, world, "bat", "Bat", "Nietoperz").await?;
    let catalogue = collection::Collection::new(
        pool.clone(),
        WorldStore::new(pool.clone(), WorldOptions { enabled: true }),
        oteryn_playerdata::progress::ProgressStore::new(
            pool.clone(),
            Default::default(),
            Vec::new(),
        ),
        collection::Flags { collection: true },
        None,
    );
    let sets = Service::new(
        pool.clone(),
        Flags {
            sets: true,
            ..Flags::default()
        },
        PlatformCollection::new(catalogue, true),
        platform::payment(pool.clone(), true),
    );
    let wallet = Ledger::new(
        pool.clone(),
        WalletFlags { enabled: true },
        DatabasePolicy,
        DatabasePolicy,
        CreditAudit,
    );
    wallet
        .adjust(Uuid::now_v7(), buyer, 100, buyer, "Test credit")
        .await?;
    let offer = PublishedSet {
        id: Uuid::now_v7(),
        version: 3,
        price: 17,
        cards: json!({ rat.to_string(): 2, bat.to_string(): 4 }),
    };
    assert!(matches!(
        sets.publish_set(buyer, &offer).await,
        Err(Error::Refused)
    ));
    assert!(sets.sets().await?.is_empty());

    let publisher: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
         VALUES(uuidv7(),'publisher@example.invalid','test','active',now(),'en') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('set_publisher') RETURNING id")
            .fetch_one(pool)
            .await?;
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission)
         VALUES($1,'admin.access'),($1,'store.catalog.activate')",
    )
    .bind(role)
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(publisher)
        .bind(role)
        .execute(pool)
        .await?;
    let disabled = Service::new(
        pool.clone(),
        Flags::default(),
        sets.collection.clone(),
        Unavailable,
    );
    assert!(matches!(
        disabled.publish_set(publisher, &offer).await,
        Err(Error::Unavailable)
    ));
    let mut invalid = offer.clone();
    invalid.cards = json!({rat.to_string(): 0});
    assert!(matches!(
        sets.publish_set(publisher, &invalid).await,
        Err(Error::Invalid)
    ));
    let mut unknown = offer.clone();
    unknown.cards = json!({Uuid::now_v7().to_string(): 2});
    assert!(matches!(
        sets.publish_set(publisher, &unknown).await,
        Err(Error::Refused)
    ));
    assert!(sets.sets().await?.is_empty());

    publish_from_browser(
        pool,
        &sets.collection,
        publisher,
        json!({
            "id": offer.id, "version": offer.version, "price": offer.price,
            "cards": [{"card_id": rat, "quantity": 2}, {"card_id": bat, "quantity": 4}],
        }),
    )
    .await?;
    sets.publish_set(publisher, &offer).await?;
    for (version, price) in [
        (offer.version + 1, offer.price),
        (offer.version, offer.price + 1),
    ] {
        let changed = PublishedSet {
            version,
            price,
            ..offer.clone()
        };
        assert!(matches!(
            sets.publish_set(publisher, &changed).await,
            Err(Error::Refused)
        ));
    }
    let publication: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT actor,after FROM audit_log WHERE action='collection.set.published' AND target=$1",
    )
    .bind(offer.id.to_string())
    .fetch_all(pool)
    .await?;
    assert_eq!(
        publication,
        vec![(
            publisher,
            json!({
                "version": offer.version, "price": offer.price, "cards": offer.cards,
            })
        )]
    );
    sqlx::query("ALTER TABLE audit_log ADD CHECK (action <> 'collection.set.published') NOT VALID")
        .execute(pool)
        .await?;
    let unauditable = PublishedSet {
        id: Uuid::now_v7(),
        ..offer.clone()
    };
    assert!(matches!(
        sets.publish_set(publisher, &unauditable).await,
        Err(Error::Database(sqlx::Error::Database(error))) if error.is_check_violation()
    ));
    let previews = sets.sets().await?;
    let [preview] = previews.as_slice() else {
        return Err(Error::Unavailable.into());
    };
    assert_eq!(
        (preview.id, preview.version, preview.price),
        (offer.id, offer.version, offer.price)
    );
    assert_eq!(preview.cards, offer.cards);
    let request = Uuid::now_v7();
    for (version, price) in [
        (offer.version + 1, offer.price),
        (offer.version, offer.price + 1),
    ] {
        assert!(matches!(
            sets.buy_set(buyer, offer.id, version, price, request).await,
            Err(Error::Refused)
        ));
    }
    assert_eq!(wallet.balance(buyer).await?.available, 100);
    let (a, b) = tokio::join!(
        sets.buy_set(buyer, offer.id, offer.version, offer.price, request),
        sets.buy_set(buyer, offer.id, offer.version, offer.price, request)
    );
    a?;
    b?;
    assert_eq!(wallet.balance(buyer).await?.available, 100 - offer.price);
    let mut expected = vec![(rat, 2), (bat, 4)];
    expected.sort_unstable();
    assert_eq!(grants(pool, buyer).await?, expected);
    let reassignment = sqlx::query("UPDATE collection_pvp_purchases SET account_id=$2 WHERE id=$1")
        .bind(request)
        .bind(publisher)
        .execute(pool)
        .await;
    assert!(matches!(
        reassignment,
        Err(sqlx::Error::Database(error)) if error.is_foreign_key_violation()
    ));
    assert!(grants(pool, publisher).await?.is_empty());

    let failing_offer = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO collection_pvp_sets(id,version,price,cards,published)
         VALUES ($1,$2,$3,$4,true)",
    )
    .bind(failing_offer)
    .bind(offer.version)
    .bind(offer.price)
    .bind(json!({ rat.to_string(): 3, bat.to_string(): 5 }))
    .execute(pool)
    .await?;
    // The catalogue accepts this offer. Reject one grant only at persistence.
    sqlx::query("ALTER TABLE collection_pvp_set_grants ADD CHECK (quantity <> 5)")
        .execute(pool)
        .await?;
    let failed = Uuid::now_v7();
    assert!(matches!(
        sets.buy_set(buyer, failing_offer, offer.version, offer.price, failed)
            .await,
        Err(Error::Database(sqlx::Error::Database(error))) if error.is_check_violation()
    ));
    assert_eq!(wallet.balance(buyer).await?.available, 100 - offer.price);
    assert_eq!(grants(pool, buyer).await?, expected);
    let effects: (bool, bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM collection_pvp_purchases WHERE id=$1),
                EXISTS(SELECT 1 FROM wallet_adjustments WHERE id=$1),
                EXISTS(SELECT 1 FROM audit_log WHERE request_id=$1)",
    )
    .bind(failed)
    .fetch_one(pool)
    .await?;
    assert_eq!(effects, (false, false, false));
    Ok(())
}

async fn publish_from_browser(
    pool: &PgPool,
    collection: &PlatformCollection,
    publisher: Uuid,
    body: Value,
) -> TestResult {
    use axum::{
        Extension,
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
        middleware,
        routing::get,
    };
    use oteryn_identity::mfa::{Mfa, SESSION_GRANT_KEY};
    use oteryn_web::session::{self, BrowserSession, PrivilegeChange, SessionKey, SessionLayer};
    use tower::ServiceExt;

    let grant = "7b".repeat(32);
    sqlx::query(
        "WITH enrollment AS (
             INSERT INTO account_mfa_totp(account_id,secret,confirmed)
             VALUES($1,decode('00','hex'),true) RETURNING generation
         )
         INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
         SELECT sha256(convert_to($2,'UTF8')),$1,enrollment.generation,
             sha256(convert_to(a.password_hash,'UTF8')),'grant',now()+interval '1 hour'
         FROM enrollment JOIN accounts a ON a.id=$1",
    )
    .bind(publisher)
    .bind(&grant)
    .execute(pool)
    .await?;
    let generation: i64 =
        sqlx::query_scalar("SELECT native_security_generation FROM accounts WHERE id=$1")
            .bind(publisher)
            .fetch_one(pool)
            .await?;
    let sets = Service::new(
        pool.clone(),
        Flags {
            sets: true,
            ..Flags::default()
        },
        collection.clone(),
        Unavailable,
    );
    let app = fixed_sets::operator_routes(sets, Mfa::new(pool.clone(), [7; 32]))
        .route(
            "/test-login",
            get(move |Extension(session): Extension<BrowserSession>| {
                let grant = grant.clone();
                async move {
                    let result = async {
                        session::rotate(
                            &session,
                            PrivilegeChange::AuthorizedLogin(publisher, generation),
                        )
                        .await?;
                        session
                            .set(SessionKey::new(SESSION_GRANT_KEY), &grant)
                            .await?;
                        session.csrf_token().await
                    }
                    .await;
                    result.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
                }
            }),
        )
        .layer(middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            session::middleware,
        ));
    let login = app
        .clone()
        .oneshot(Request::get("/test-login").body(Body::empty())?)
        .await?;
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = login.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("expected a session cookie")?
        .to_owned();
    let csrf = String::from_utf8(to_bytes(login.into_body(), 4096).await?.to_vec())?;
    let post = || {
        Request::post("/admin/collection/fixed-sets")
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/json")
    };
    let response = app
        .clone()
        .oneshot(post().body(Body::from(body.to_string()))?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app
        .oneshot(
            post()
                .header("x-csrf-token", csrf)
                .body(Body::from(body.to_string()))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    Ok(())
}

async fn grants(pool: &PgPool, buyer: Uuid) -> TestResult<Vec<(Uuid, i32)>> {
    Ok(sqlx::query_as(
        "SELECT grant_row.card_id,grant_row.quantity FROM collection_pvp_set_grants grant_row
         JOIN collection_pvp_purchases purchase ON purchase.id=grant_row.purchase_id
         WHERE purchase.account_id=$1 ORDER BY grant_row.card_id",
    )
    .bind(buyer)
    .fetch_all(pool)
    .await?)
}

pub(super) async fn seed_card(
    pool: &PgPool,
    world: Uuid,
    key: &str,
    en: &str,
    pl: &str,
) -> TestResult<Uuid> {
    let card = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO world_entities(version_id,kind,key,data,publishable)
         VALUES($1,'Creature',$2,$3,true)",
    )
    .bind(world)
    .bind(key)
    .bind(json!({
        "definition":{"identity":{"family":"Creature","key":key},"client_projection":"ClientSafe"},
        "authoring":{"profile":{"details":{"display_name":en,"bestiary":{}}}}
    }))
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES('Creature',$1,true)")
        .bind(key)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO collection_cards(id,definition,sprite) VALUES($1,$2,decode('01','hex'))",
    )
    .bind(card)
    .bind(json!({
        "id":card,"world_version":world,"kind":"Creature","key":key,"race_key":key,
        "race_revision":"1","final_kill_threshold":1,"name":{"en":en,"pl":pl},"appearance_id":1
    }))
    .execute(pool)
    .await?;
    Ok(card)
}
