use super::privacy;
use crate::store::*;
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    middleware,
    response::Response,
    routing::get,
};
use oteryn_web::session::{self, BrowserSession, PrivilegeChange, SessionLayer};
use tower::ServiceExt;
use uuid::Uuid;

const PATH: &str = "/en/account/privacy?action=journal-opt-out";
const ORIGIN: &str = "https://portal.example.test";
const FOREIGN: &str = "https://foreign.example.test";
const ACCOUNT: &str = "019a5000-0000-7000-8000-000000000002";
const GENERATION: &str = "019a5000-0000-7000-8000-000000000001";

type TestResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug)]
struct Owner;
impl Authority for Owner {
    fn acquire<'a>(&'a self, _: &'a Scope) -> LeaseFuture<'a> {
        Box::pin(async { Ok(Box::new(Owner) as Box<dyn Lease>) })
    }
}
impl Lease for Owner {
    fn fence<'a>(&'a self, _: &'a mut PgConnection, _: &'a Scope) -> FenceFuture<'a> {
        Box::pin(async { Ok(Admission::Owner) })
    }

    fn validate(&self, _: &Record) -> Result<()> {
        Ok(())
    }
}

async fn provision(pool: &PgPool, id: Uuid) -> TestResult<()> {
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'x','active','en')",
    )
    .bind(id)
    .bind(format!("{id}@example.test"))
    .execute(pool)
    .await?;
    Ok(())
}

async fn login(layer: SessionLayer, account: Option<Uuid>) -> TestResult<(String, String)> {
    let app = Router::new()
        .route(
            "/",
            get(
                move |Extension(session): Extension<BrowserSession>| async move {
                    if let Some(account) = account {
                        session::rotate(&session, PrivilegeChange::AuthorizedLogin(account, 1))
                            .await
                            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                    }
                    session
                        .csrf_token()
                        .await
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
                },
            ),
        )
        .route_layer(middleware::from_fn_with_state(layer, session::middleware));
    let response = app.oneshot(Request::new(Body::empty())).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE].to_str()?;
    let cookie = cookie.split(';').next().ok_or("missing cookie")?.to_owned();
    let csrf = String::from_utf8(to_bytes(response.into_body(), 64).await?.to_vec())?;
    Ok((cookie, csrf))
}

async fn submit(app: &Router, cookie: &str, origin: &str, form: String) -> TestResult<Response> {
    Ok(app
        .clone()
        .oneshot(
            Request::post(PATH)
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, origin)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))?,
        )
        .await?)
}

async fn jobs(pool: &PgPool) -> TestResult<i64> {
    Ok(sqlx::query_scalar("SELECT count(*) FROM pd_erasure_jobs")
        .fetch_one(pool)
        .await?)
}

#[tokio::test]
async fn owner_opt_out_fences_before_purge_and_survives_retry() -> TestResult<()> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping PostgreSQL journal opt-out test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let admin = PgPool::connect(&url).await?;
    let schema = format!("pd_opt_out_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let search_path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;

    let account = Uuid::parse_str(ACCOUNT)?;
    let generation = Uuid::parse_str(GENERATION)?;
    let other = Uuid::now_v7();
    provision(&pool, account).await?;
    provision(&pool, other).await?;
    let mut layer = SessionLayer::new(pool.clone());
    layer.csrf.trusted_origins.push(ORIGIN.to_owned());
    let (cookie, csrf) = login(layer.clone(), Some(account)).await?;
    let (anon_cookie, anon_csrf) = login(layer.clone(), None).await?;
    let (foreign_cookie, foreign_csrf) = login(layer.clone(), Some(other)).await?;
    let disabled = Router::new();
    assert_eq!(
        submit(&disabled, &cookie, ORIGIN, format!("_csrf={csrf}"))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(jobs(&pool).await?, 0);
    let app = Router::new()
        .route(
            "/{lang}/account/privacy",
            get(|| async { StatusCode::NO_CONTENT }).post(|| async { StatusCode::NO_CONTENT }),
        )
        .route_layer(privacy(pool.clone()))
        .route_layer(middleware::from_fn_with_state(layer, session::middleware));

    let contract = include_str!(
        "../../../../../docs/contracts/OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md"
    );
    let intent = contract
        .lines()
        .find(|line| {
            line.starts_with('{') && line.contains("\"command\":\"ReplayGameJournalRecords\"")
        })
        .ok_or("missing replay golden")?
        .as_bytes();
    sqlx::query(
        "INSERT INTO pd_g9_streams(source_authority,account_id,stream_generation,admitted)
         VALUES('game.test',$1,$2,true)",
    )
    .bind(account)
    .bind(generation)
    .execute(&pool)
    .await?;
    assert_eq!(
        crate::sessions::enqueue(&pool, "game.test", intent).await,
        Ok(())
    );

    let time = TrustedTime {
        unix_ms: 1793923200000,
        uncertainty_ms: 0,
    };
    let record = playerdata::progress(
        format!(
            r#"{{"contract_version":1,"operation":"PublishGameJournalProgressV1","source_authority":"game.test","account_id":"{account}","character_id":"019a5000-0000-7000-8000-000000000005","world_id":"019a5000-0000-7000-8000-000000000006","projection_revision":"1","projection_epoch":"1","recovery_generation":"1","family":"stamina","source_revision":"1","record_id":"{}","entity_key":"stamina","character_revision":"1","occurred_at_unix_ms":"{}","record_kind":"UPSERT","payload":{{"stamina_minutes":2400,"content_revision":"1","build_occurrence_id":"{}"}}}}"#,
            Uuid::now_v7(),
            time.unix_ms,
            Uuid::now_v7()
        )
        .as_bytes(),
    )?;
    let scope = record.scope.clone();
    let journal = Store::new(
        pool.clone(),
        Arc::new(Owner),
        Flags {
            progress_ingest: true,
            progress_read: true,
            families: ["stamina".to_owned()].into_iter().collect(),
            ..Flags::default()
        },
    );
    journal.ingest(record.clone(), time).await?;
    sqlx::query(
        "UPDATE pd_streams SET published_through=stored_through, baseline_complete=true, observed_ms=$1",
    )
    .bind(time.unix_ms as i64)
    .execute(&pool)
    .await?;
    let actor = Actor::Owner(account.to_string());
    assert_eq!(journal.read(&actor, &scope, time).await?.through, 1);

    let page = app
        .clone()
        .oneshot(
            Request::get(PATH)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    assert_eq!(page.headers()[header::CACHE_CONTROL], "private, no-store");
    let html = String::from_utf8(to_bytes(page.into_body(), 4096).await?.to_vec())?;
    assert!(html.contains(&format!("name=\"_csrf\" value=\"{csrf}\"")));
    for (session, origin, body, expected) in [
        (&cookie, ORIGIN, String::new(), StatusCode::FORBIDDEN),
        (
            &cookie,
            FOREIGN,
            format!("_csrf={csrf}"),
            StatusCode::FORBIDDEN,
        ),
        (
            &anon_cookie,
            ORIGIN,
            format!("_csrf={anon_csrf}"),
            StatusCode::FORBIDDEN,
        ),
        (
            &foreign_cookie,
            ORIGIN,
            format!("_csrf={foreign_csrf}&account_id={account}"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            submit(&app, session, origin, body).await?.status(),
            expected
        );
        assert_eq!(jobs(&pool).await?, 0);
    }

    let (first, retry) = tokio::join!(
        submit(&app, &cookie, ORIGIN, format!("_csrf={csrf}")),
        submit(&app, &cookie, ORIGIN, format!("_csrf={csrf}")),
    );
    assert_eq!(first?.status(), StatusCode::SEE_OTHER);
    assert_eq!(retry?.status(), StatusCode::SEE_OTHER);
    assert_eq!(jobs(&pool).await?, 1);
    assert!(journal.read(&actor, &scope, time).await.is_err());
    assert!(matches!(
        journal.ingest(record.clone(), time).await,
        Err(Error::Conflict)
    ));
    assert_eq!(
        crate::sessions::enqueue(&pool, "game.test", intent).await,
        Err(StatusCode::CONFLICT)
    );
    let mut tx = pool.begin().await?;
    assert!(matches!(
        crate::authority::session_fence(&mut tx, account).await,
        Err(Error::Conflict)
    ));
    tx.rollback().await?;

    crate::retention::Retention(pool.clone())
        .expire_batch()
        .await?;
    assert_eq!(jobs(&pool).await?, 0);
    let payloads: i64 = sqlx::query_scalar("SELECT count(payload) FROM pd_records")
        .fetch_one(&pool)
        .await?;
    assert_eq!(payloads, 0);
    // Exercise the persistent preference independently of the temporary tombstone.
    sqlx::query("DELETE FROM pd_deleted_scopes")
        .execute(&pool)
        .await?;
    assert!(matches!(
        journal.ingest(record, time).await,
        Err(Error::Conflict)
    ));
    assert_eq!(
        crate::sessions::enqueue(&pool, "game.test", intent).await,
        Err(StatusCode::CONFLICT)
    );
    let mut tx = pool.begin().await?;
    assert!(matches!(
        crate::authority::session_fence(&mut tx, account).await,
        Err(Error::Conflict)
    ));
    tx.rollback().await?;
    assert_eq!(
        submit(&app, &cookie, ORIGIN, format!("_csrf={csrf}"))
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(jobs(&pool).await?, 0);

    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}
