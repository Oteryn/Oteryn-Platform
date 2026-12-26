use super::*;
use axum::body::to_bytes;
use oteryn_internal_api::guard::{Binding, Identity, VerifiedClient};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!(
            "../../../../../../docs/contracts/fixtures/premium-scroll-grant-v1/",
            $name
        ))
    };
}
const REQUEST: &[u8] = fixture!("request.json");
const GRANTED: &[u8] = fixture!("granted.json");
const REFUSED: &[u8] = fixture!("refused.json");
const GAME: &str = "premium-scroll-grants.game.example.invalid";
const OTHER: &str = "premium-snapshot.game.example.invalid";
const DAY: i64 = 86_400;

fn app(pool: PgPool, enabled: bool) -> TestResult<Router> {
    let bind = |san: &str, group: &str| -> TestResult<Binding> {
        Ok(Binding {
            identity: Identity::dns_san(san)?,
            group: group.into(),
        })
    };
    let identities = IdentityMap::new(vec![
        bind(GAME, GROUP)?,
        bind(OTHER, super::super::http::GROUP)?,
    ])?;
    Ok(router(pool, enabled, Arc::new(identities)))
}

fn lazy_pool() -> TestResult<PgPool> {
    Ok(PgPoolOptions::new().connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")?)
}

async fn send(app: &Router, peer: Option<&str>, body: &[u8]) -> TestResult<(StatusCode, Vec<u8>)> {
    let mut request = Request::builder()
        .method("POST")
        .uri(PATH)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_vec()))?;
    if let Some(san) = peer {
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(
                Identity::dns_san(san)?,
            ));
    }
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL),
        Some(&HeaderValue::from_static("no-store, private"))
    );
    if status == StatusCode::OK {
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE),
            Some(&HeaderValue::from_static("application/json"))
        );
    }
    Ok((status, to_bytes(response.into_body(), 512).await?.to_vec()))
}

/// The published request with other members.
fn request(changes: &[(&str, serde_json::Value)]) -> TestResult<Vec<u8>> {
    let mut body: serde_json::Value = serde_json::from_slice(REQUEST)?;
    for (member, value) in changes {
        body[*member] = value.clone();
    }
    Ok(serde_json::to_vec(&body)?)
}

fn scroll(receipt: Uuid, account: Uuid) -> TestResult<Vec<u8>> {
    request(&[
        ("receipt_id", receipt.to_string().into()),
        ("account_id", account.to_string().into()),
    ])
}

fn answer(receipt: Uuid, decision: Decision) -> TestResult<(StatusCode, Vec<u8>)> {
    Ok((StatusCode::OK, decision.encode(receipt)?))
}

#[test]
fn published_bytes_are_read_and_written() -> TestResult {
    let value = canonical::decode(REQUEST, 1024, 4).map_err(|_| "canonical")?;
    let grant = Grant::decode(&value)?;
    let id = |last: u128| Uuid::from_u128(0x019b0000_0000_7000_8000_000000000000 + last);
    assert_eq!(
        grant,
        Grant {
            receipt_id: id(1),
            account_id: id(2),
            character_id: id(3),
            world_id: id(4),
            item_instance_id: id(5),
            days: i32::from(DAYS),
        }
    );
    assert_eq!(Decision::Granted.encode(id(1))?, GRANTED);
    assert_eq!(Decision::LimitReached.encode(id(1))?, REFUSED);
    for decision in [
        Decision::Granted,
        Decision::LimitReached,
        Decision::AccountNotEligible,
    ] {
        assert_eq!(
            Decision::stored(decision.result(), decision.reason())?,
            decision
        );
        assert!(decision.encode(id(1))?.len() <= 512);
    }
    for (result, reason) in [
        ("GRANTED", Some("LIMIT_REACHED")),
        ("REFUSED", None),
        ("REFUSED", Some("OTHER")),
        ("PENDING", None),
    ] {
        assert_eq!(Decision::stored(result, reason), Err(Error::Unavailable));
    }
    Ok(())
}

#[test]
fn the_route_needs_its_flag_and_premium() {
    let on = |keys: &'static [&'static str]| {
        enabled(move |key: &str| keys.contains(&key).then(|| "true".to_owned()))
    };
    assert!(on(&[FLAG, "OTERYN_PREMIUM_ENABLED"]));
    assert!(!on(&[FLAG]));
    assert!(!on(&["OTERYN_PREMIUM_ENABLED"]));
    assert!(!enabled(|_| Some("1".into())));
}

#[tokio::test]
async fn only_the_configured_peer_of_the_enabled_route_is_heard() -> TestResult {
    let off = app(lazy_pool()?, false)?;
    assert_eq!(
        send(&off, Some(GAME), REQUEST).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let on = app(lazy_pool()?, true)?;
    for peer in [None, Some(OTHER), Some("unknown.example.invalid")] {
        assert_eq!(
            send(&on, peer, REQUEST).await?.0,
            StatusCode::UNAUTHORIZED,
            "{peer:?}"
        );
    }
    let unconfigured = router(lazy_pool()?, true, Arc::new(IdentityMap::default()));
    assert_eq!(
        send(&unconfigured, Some(GAME), REQUEST).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    Ok(())
}

#[tokio::test]
async fn malformed_requests_are_refused() -> TestResult {
    let app = app(lazy_pool()?, true)?;
    let upper = "019B0000-0000-7000-8000-000000000001";
    let v4 = "7d3c1f0a-52a4-4c8e-9a55-0c1f5a1b2c3d";
    let mut bodies = vec![b"{}".to_vec(), b"[]".to_vec(), b"{".to_vec()];
    for (member, value) in [
        ("schema", "oteryn.premium_scroll_grant_request.v2".into()),
        ("extra", serde_json::Value::Null),
        ("receipt_id", upper.into()),
        ("receipt_id", v4.into()),
        ("receipt_id", 1.into()),
        ("account_id", v4.into()),
        ("character_id", Uuid::nil().to_string().into()),
        ("world_id", serde_json::Value::Null),
        ("item_instance_id", "".into()),
        ("days", "30".into()),
        ("days", serde_json::Value::Null),
        ("days", i64::MAX.into()),
    ] {
        bodies.push(request(&[(member, value)])?);
    }
    let mut missing: serde_json::Value = serde_json::from_slice(REQUEST)?;
    if let Some(members) = missing.as_object_mut() {
        members.remove("world_id");
    }
    bodies.push(serde_json::to_vec(&missing)?);
    for body in bodies {
        assert_eq!(
            send(&app, Some(GAME), &body).await?.0,
            StatusCode::BAD_REQUEST,
            "{}",
            String::from_utf8_lossy(&body)
        );
    }
    Ok(())
}

#[tokio::test]
async fn an_unreachable_database_is_not_a_decision() -> TestResult {
    let pool = PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(200))
        .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")?;
    let app = app(pool, true)?;
    assert_eq!(
        send(&app, Some(GAME), REQUEST).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    Ok(())
}

struct Database {
    _guard: oteryn_db::test_support::GlobalLockGuard,
    root: PgPool,
    pool: PgPool,
    schema: String,
}
impl Database {
    async fn open() -> TestResult<Option<Self>> {
        let (Ok(url), Some(guard)) = (
            std::env::var("PORTAL_TEST_DATABASE_URL"),
            oteryn_db::test_support::global_lock_guard().await?,
        ) else {
            eprintln!("SKIPPED: PORTAL_TEST_DATABASE_URL is not set");
            return Ok(None);
        };
        let root = PgPool::connect(&url).await?;
        let schema = format!("premium_scroll_{}", Uuid::now_v7().simple());
        oteryn_db::test_support::create_fixture_schema(&root, &schema).await?;
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok(Some(Self {
            _guard: guard,
            root,
            pool,
            schema,
        }))
    }

    async fn account(&self) -> TestResult<Uuid> {
        Ok(sqlx::query_scalar(
            "INSERT INTO accounts(email,email_verified_at,password_hash,status,locale)
             VALUES (gen_random_uuid()::text||'@example.test',now(),'fixture','active','en')
             RETURNING id",
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// Premium granted by staff through the same ledger.
    async fn staff_days(&self, account: Uuid, days: u16) -> TestResult {
        Ledger::new(self.pool.clone(), Arc::new(EligibleAccounts), true)
            .mutate(
                &super::super::Operator {
                    actor: account,
                    confirmed_mfa: true,
                    permission: "products.premium.manage".into(),
                },
                &super::super::Mutation {
                    account,
                    request: Uuid::now_v7(),
                    change: super::super::Change::Grant(days),
                    reason: "Premium scroll test".into(),
                },
            )
            .await?;
        Ok(())
    }

    /// Ledger grants of the account and the seconds they add up to.
    async fn ledger(&self, account: Uuid) -> TestResult<(i64, i64)> {
        Ok(sqlx::query_as(
            "SELECT count(*),coalesce(sum(delta_seconds),0)::bigint FROM premium_ledger
              WHERE account_id=$1",
        )
        .bind(account)
        .fetch_one(&self.pool)
        .await?)
    }

    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema).await?;
        Ok(())
    }
}

#[tokio::test]
async fn a_scroll_gives_its_days_once() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let app = app(db.pool.clone(), true)?;
    let account = db.account().await?;
    let receipt = Uuid::now_v7();
    let body = scroll(receipt, account)?;
    for _ in 0..3 {
        assert_eq!(
            send(&app, Some(GAME), &body).await?,
            answer(receipt, Decision::Granted)?
        );
    }
    assert_eq!(db.ledger(account).await?, (1, 30 * DAY));

    // The same receipt with any other content changes nothing.
    for (member, value) in [
        ("account_id", db.account().await?.to_string().into()),
        ("character_id", Uuid::now_v7().to_string().into()),
        ("world_id", Uuid::now_v7().to_string().into()),
        ("item_instance_id", Uuid::now_v7().to_string().into()),
        ("days", serde_json::Value::from(31)),
    ] {
        let mut other: serde_json::Value = serde_json::from_slice(&body)?;
        other[member] = value;
        assert_eq!(
            send(&app, Some(GAME), &serde_json::to_vec(&other)?)
                .await?
                .0,
            StatusCode::CONFLICT,
            "{member}"
        );
    }
    assert_eq!(db.ledger(account).await?, (1, 30 * DAY));
    assert_eq!(
        send(&app, Some(GAME), &body).await?,
        answer(receipt, Decision::Granted)?
    );

    // A second scroll of the same stack is another receipt and extends the time.
    let second = Uuid::now_v7();
    assert_eq!(
        send(&app, Some(GAME), &scroll(second, account)?).await?,
        answer(second, Decision::Granted)?
    );
    assert_eq!(db.ledger(account).await?, (2, 60 * DAY));

    // Days other than 30 are bad input for a new receipt, and nothing is stored.
    let unknown = Uuid::now_v7();
    let bad = request(&[
        ("receipt_id", unknown.to_string().into()),
        ("account_id", account.to_string().into()),
        ("days", 7.into()),
    ])?;
    assert_eq!(
        send(&app, Some(GAME), &bad).await?.0,
        StatusCode::BAD_REQUEST
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM premium_scroll_grants")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(rows, 2);
    assert!(
        sqlx::query("UPDATE premium_scroll_grants SET days=30")
            .execute(&db.pool)
            .await
            .is_err()
    );
    db.close().await
}

#[tokio::test]
async fn more_than_365_days_left_refuse_for_good() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let app = app(db.pool.clone(), true)?;
    // A little less than 366 days are left when the scroll arrives: 365 whole days.
    let below = db.account().await?;
    db.staff_days(below, 366).await?;
    sqlx::query("SELECT pg_sleep(1.1)")
        .execute(&db.pool)
        .await?;
    let receipt = Uuid::now_v7();
    assert_eq!(
        send(&app, Some(GAME), &scroll(receipt, below)?).await?,
        answer(receipt, Decision::Granted)?
    );
    let over = Uuid::now_v7();
    let body = scroll(over, below)?;
    assert_eq!(
        send(&app, Some(GAME), &body).await?,
        answer(over, Decision::LimitReached)?
    );
    assert_eq!(db.ledger(below).await?, (2, 396 * DAY));

    // The refusal stays, even after the time that caused it is gone.
    Ledger::new(db.pool.clone(), Arc::new(EligibleAccounts), true)
        .mutate(
            &super::super::Operator {
                actor: below,
                confirmed_mfa: true,
                permission: "products.premium.manage".into(),
            },
            &super::super::Mutation {
                account: below,
                request: Uuid::now_v7(),
                change: super::super::Change::Revoke,
                reason: "Premium scroll test".into(),
            },
        )
        .await?;
    assert_eq!(
        send(&app, Some(GAME), &body).await?,
        answer(over, Decision::LimitReached)?
    );
    let next = Uuid::now_v7();
    assert_eq!(
        send(&app, Some(GAME), &scroll(next, below)?).await?,
        answer(next, Decision::Granted)?
    );
    db.close().await
}

#[tokio::test]
async fn an_account_that_may_not_take_value_is_refused_for_good() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let app = app(db.pool.clone(), true)?;
    let suspended = db.account().await?;
    let set = |status: &'static str| {
        sqlx::query("UPDATE accounts SET status=$2 WHERE id=$1")
            .bind(suspended)
            .bind(status)
            .execute(&db.pool)
    };
    set("suspended").await?;
    for account in [suspended, Uuid::now_v7()] {
        let receipt = Uuid::now_v7();
        let body = scroll(receipt, account)?;
        assert_eq!(
            send(&app, Some(GAME), &body).await?,
            answer(receipt, Decision::AccountNotEligible)?
        );
        set("active").await?;
        assert_eq!(
            send(&app, Some(GAME), &body).await?,
            answer(receipt, Decision::AccountNotEligible)?
        );
        assert_eq!(db.ledger(account).await?, (0, 0));
    }
    db.close().await
}

#[tokio::test]
async fn parallel_requests_decide_once_and_share_the_limit() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let app = app(db.pool.clone(), true)?;
    let account = db.account().await?;
    let receipt = Uuid::now_v7();
    let body = scroll(receipt, account)?;
    let (a, b, c) = tokio::join!(
        send(&app, Some(GAME), &body),
        send(&app, Some(GAME), &body),
        send(&app, Some(GAME), &body)
    );
    for sent in [a?, b?, c?] {
        assert_eq!(sent, answer(receipt, Decision::Granted)?);
    }
    assert_eq!(db.ledger(account).await?, (1, 30 * DAY));

    // 360 days are left: of two scrolls used at one moment only the first fits.
    db.staff_days(account, 330).await?;
    let (first, second) = (Uuid::now_v7(), Uuid::now_v7());
    let (one, two) = (scroll(first, account)?, scroll(second, account)?);
    let (a, b) = tokio::join!(send(&app, Some(GAME), &one), send(&app, Some(GAME), &two));
    let (a, b) = (a?, b?);
    let either = [
        (
            answer(first, Decision::Granted)?,
            answer(second, Decision::LimitReached)?,
        ),
        (
            answer(first, Decision::LimitReached)?,
            answer(second, Decision::Granted)?,
        ),
    ];
    assert!(either.contains(&(a, b)));
    assert_eq!(db.ledger(account).await?, (3, 390 * DAY));
    db.close().await
}
