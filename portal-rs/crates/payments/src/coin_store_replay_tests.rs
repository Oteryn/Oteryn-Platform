use std::time::Duration;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use tokio::sync::Notify;
use tower::ServiceExt;

use super::{
    cutover_tests::{Fixture, Host},
    *,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const API: &str = "/api/v1/native-account/coin-purchases";

#[derive(Default)]
struct Gate {
    reached: Notify,
    resume: Notify,
}

impl Gate {
    async fn pause(&self) {
        self.reached.notify_one();
        self.resume.notified().await;
    }
}

struct RacingHost {
    host: Host,
    ownership_gate: Option<Arc<Gate>>,
    restriction_gate: Option<Arc<Gate>>,
}

async fn projection(connection: &mut PgConnection, payer: Uuid, character: Uuid) -> Ownership {
    match sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT FROM account_characters WHERE account_id=$1 AND character_id=$2)",
    )
    .bind(payer)
    .bind(character)
    .fetch_one(connection)
    .await
    {
        Ok(true) => Ownership::Owned,
        Ok(false) => Ownership::NotOwned,
        Err(_) => Ownership::Unavailable,
    }
}

impl CoinHost for RacingHost {
    fn payer<'a>(&'a self, bearer: &'a str) -> HostFuture<'a, Result<Uuid, CoinError>> {
        self.host.payer(bearer)
    }

    fn ownership(&self, payer: Uuid, character: Uuid) -> HostFuture<'_, Ownership> {
        Box::pin(async move {
            if let Some(gate) = &self.ownership_gate {
                gate.pause().await;
            }
            let Ok(mut connection) = self.host.0.acquire().await else {
                return Ownership::Unavailable;
            };
            projection(&mut connection, payer, character).await
        })
    }

    fn ownership_in<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        payer: Uuid,
        character: Uuid,
    ) -> HostFuture<'a, Ownership> {
        Box::pin(projection(connection, payer, character))
    }

    fn restriction_in<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        payer: Uuid,
    ) -> HostFuture<'a, Result<Option<String>, CoinError>> {
        Box::pin(async move {
            if let Some(gate) = &self.restriction_gate {
                gate.pause().await;
            }
            self.host.restriction_in(connection, payer).await
        })
    }

    fn credit_in<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        key: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> HostFuture<'a, Result<(), CoinError>> {
        self.host.credit_in(tx, key, payer, coins)
    }

    fn reverse_in<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        key: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> HostFuture<'a, Result<Debit, CoinError>> {
        self.host.reverse_in(tx, key, payer, coins)
    }

    fn wallet(&self, payer: Uuid) -> HostFuture<'_, Result<WalletSnapshot, CoinError>> {
        self.host.wallet(payer)
    }
}

fn router(fixture: &Fixture, character: Option<Uuid>, gate: Option<Arc<Gate>>) -> Router {
    let host = RacingHost {
        host: Host(fixture.pool.clone()),
        ownership_gate: character.and(gate.clone()),
        restriction_gate: if character.is_none() { gate } else { None },
    };
    let service = crate::coin_store::CoinPurchases::with_provider(
        fixture.pool.clone(),
        fixture.service.settings.clone(),
        fixture.service.provider.clone(),
        Arc::new(host),
    );
    crate::coin_http::router(fixture.pool.clone(), Some(Arc::new(service))).layer(axum::Extension(
        oteryn_web::csrf::CsrfConfig {
            trusted_origins: vec![fixture.service.settings.origin.clone()],
            ..Default::default()
        },
    ))
}

async fn json_body(response: Response) -> TestResult<Value> {
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 65536).await?,
    )?)
}

fn native(payer: Uuid, method: &str, suffix: &str, body: Body) -> TestResult<Request<Body>> {
    Ok(Request::builder()
        .method(method)
        .uri(format!("{API}/{suffix}"))
        .header(header::AUTHORIZATION, format!("Bearer fixture-{payer}"))
        .body(body)?)
}

fn native_order(payer: Uuid, order: CoinOrderRequest) -> TestResult<Request<Body>> {
    native(
        payer,
        "POST",
        "orders",
        Body::from(
            json!({
                "version": VERSION, "request_id": order.request_id, "package_id": order.package_id,
                "quote_id": order.quote_id, "character_id": order.character_id,
            })
            .to_string(),
        ),
    )
}

async fn fresh_request(
    app: Router,
    payer: Uuid,
    character: Option<Uuid>,
) -> TestResult<CoinOrderRequest> {
    let query = character.map_or_else(String::new, |id| format!("?character_id={id}"));
    let response = app
        .oneshot(native(
            payer,
            "GET",
            &format!("catalogue{query}"),
            Body::empty(),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await?;
    Ok(CoinOrderRequest {
        request_id: Uuid::now_v7(),
        package_id: serde_json::from_value(body["packages"][0]["id"].clone())?,
        quote_id: serde_json::from_value(body["packages"][0]["quote_id"].clone())?,
        character_id: character,
    })
}

/// Hold the quote lock until the original order transaction is waiting for it.
/// The retry reaches its eligibility read after missing the uncommitted order.
async fn place_during_retry(
    fixture: &Fixture,
    original: Request<Body>,
    duplicate: Request<Body>,
    quote: Uuid,
    character: Option<Uuid>,
) -> TestResult<(
    Response,
    tokio::task::JoinHandle<Result<Response, std::convert::Infallible>>,
    Arc<Gate>,
)> {
    let mut blocker = fixture.pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    sqlx::query("SELECT id FROM coin_purchase_quotes WHERE id=$1 FOR UPDATE")
        .bind(quote)
        .execute(&mut *blocker)
        .await?;
    let original = tokio::spawn(router(fixture, character, None).oneshot(original));
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(&fixture.pool)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;

    let gate = Arc::new(Gate::default());
    let duplicate = tokio::spawn(router(fixture, character, Some(gate.clone())).oneshot(duplicate));
    tokio::time::timeout(Duration::from_secs(2), gate.reached.notified()).await?;
    blocker.rollback().await?;
    Ok((original.await??, duplicate, gate))
}

async fn hold(fixture: &Fixture, order: Uuid) -> TestResult {
    sqlx::query(
        "INSERT INTO coin_purchase_holds(account_id,order_id,reason)
         VALUES($1,$2,'reversal_insufficient_balance')",
    )
    .bind(fixture.payer)
    .bind(order)
    .execute(&fixture.pool)
    .await?;
    Ok(())
}

async fn assert_order_count(fixture: &Fixture, count: i64) -> TestResult {
    let actual: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM coin_purchase_orders),
                (SELECT count(*) FROM coin_purchase_quotes WHERE consumed_at IS NOT NULL)",
    )
    .fetch_one(&fixture.pool)
    .await?;
    assert_eq!(actual, (count, count));
    Ok(())
}

#[tokio::test]
async fn postgres_native_retry_replays_when_purchase_hold_lands() -> TestResult {
    let fixture = Fixture::open().await?;
    let payer = fixture.payer;
    let app = router(&fixture, None, None);
    let order = fresh_request(app.clone(), payer, None).await?;
    let fresh = fresh_request(app.clone(), payer, None).await?;
    let (original, retry, gate) = place_during_retry(
        &fixture,
        native_order(payer, order)?,
        native_order(payer, order)?,
        order.quote_id,
        None,
    )
    .await?;
    assert_eq!(original.status(), StatusCode::OK);
    let original = json_body(original).await?;
    hold(
        &fixture,
        serde_json::from_value(original["order_id"].clone())?,
    )
    .await?;
    gate.resume.notify_one();

    let replay = retry.await??;
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(json_body(replay).await?, original);
    let fresh_response = app.clone().oneshot(native_order(payer, fresh)?).await?;
    assert_eq!(fresh_response.status(), StatusCode::CONFLICT);
    let changed = CoinOrderRequest {
        quote_id: fresh.quote_id,
        ..order
    };
    assert_eq!(
        app.clone()
            .oneshot(native_order(payer, changed)?)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    let audits: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_log WHERE request_id IN ($1,$2) ORDER BY action",
    )
    .bind(order.request_id)
    .bind(fresh.request_id)
    .fetch_all(&fixture.pool)
    .await?;
    assert_eq!(
        audits,
        [
            "coin_purchase.payment_refused",
            "coin_purchase.request_replay_refused"
        ]
    );
    assert_order_count(&fixture, 1).await?;
    sqlx::query("DELETE FROM coin_purchase_holds WHERE account_id=$1")
        .bind(payer)
        .execute(&fixture.pool)
        .await?;
    assert_eq!(
        app.oneshot(native_order(payer, fresh)?).await?.status(),
        StatusCode::OK
    );
    assert_order_count(&fixture, 2).await?;
    fixture.close().await
}

#[tokio::test]
async fn postgres_native_retry_replays_after_character_transfer_and_quote_expiry() -> TestResult {
    let fixture = Fixture::open().await?;
    let payer = fixture.payer;
    let character = Uuid::now_v7();
    let buyer = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
         VALUES($1,$2,$3,'Synthetic','AVAILABLE')",
    )
    .bind(payer)
    .bind(character)
    .bind(Uuid::now_v7())
    .execute(&fixture.pool)
    .await?;
    let app = router(&fixture, Some(character), None);
    let order = fresh_request(app.clone(), payer, Some(character)).await?;
    let fresh = fresh_request(app.clone(), payer, Some(character)).await?;
    let (original, retry, gate) = place_during_retry(
        &fixture,
        native_order(payer, order)?,
        native_order(payer, order)?,
        order.quote_id,
        Some(character),
    )
    .await?;
    assert_eq!(original.status(), StatusCode::OK);
    let original = json_body(original).await?;
    let mut transfer = fixture.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
        .execute(&mut *transfer)
        .await?;
    sqlx::query("UPDATE account_characters SET account_id=$1 WHERE character_id=$2")
        .bind(buyer)
        .bind(character)
        .execute(&mut *transfer)
        .await?;
    sqlx::query("UPDATE coin_purchase_quotes SET expires_at=clock_timestamp() WHERE id=$1")
        .bind(order.quote_id)
        .execute(&mut *transfer)
        .await?;
    transfer.commit().await?;
    gate.resume.notify_one();

    let replay = retry.await??;
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(json_body(replay).await?, original);
    assert_eq!(
        app.clone()
            .oneshot(native_order(payer, fresh)?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let detail = format!("requests/{}", order.request_id);
    let owner = app
        .clone()
        .oneshot(native(payer, "GET", &detail, Body::empty())?)
        .await?;
    assert_eq!(json_body(owner).await?, original);
    let other = app
        .oneshot(native(buyer, "GET", &detail, Body::empty())?)
        .await?;
    assert_eq!(other.status(), StatusCode::NOT_FOUND);
    assert_order_count(&fixture, 1).await?;
    fixture.close().await
}

#[tokio::test]
async fn postgres_browser_retry_replays_under_hold_in_both_locales() -> TestResult {
    let fixture = Fixture::open().await?;
    let payer = fixture.payer;
    let app = router(&fixture, None, None);
    let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    let csrf = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation)
         SELECT sha256(convert_to($1,'UTF8')),$2,id,'test',now()+interval '30 minutes',now()+interval '1 day',native_security_generation
         FROM accounts WHERE id=$3",
    ).bind(&token).bind(&csrf).bind(payer).execute(&fixture.pool).await?;
    let cookie = format!("{}={token}", oteryn_web::session::COOKIE_NAME);

    for (count, lang) in [(1, "pl"), (2, "en")] {
        let path = format!("/{lang}/panel/payments/coin-checkout");
        let order = fresh_request(app.clone(), payer, None).await?;
        let fresh = fresh_request(app.clone(), payer, None).await?;
        let post = |order: CoinOrderRequest, csrf: &str| {
            Request::post(&path)
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, &fixture.service.settings.origin)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "action=order&package={}&quote={}&request={}&_csrf={csrf}",
                    order.package_id, order.quote_id, order.request_id
                )))
        };
        let (original, retry, gate) = place_during_retry(
            &fixture,
            post(order, &csrf)?,
            post(order, &csrf)?,
            order.quote_id,
            None,
        )
        .await?;
        assert_eq!(original.status(), StatusCode::SEE_OTHER);
        let order_id: Uuid =
            sqlx::query_scalar("SELECT id FROM coin_purchase_orders WHERE request_id=$1")
                .bind(order.request_id)
                .fetch_one(&fixture.pool)
                .await?;
        let link = format!("{}?lang={lang}", crate::coin::checkout_path(order_id));
        assert_eq!(original.headers()[header::LOCATION], link);
        hold(&fixture, order_id).await?;
        gate.resume.notify_one();

        let replay = retry.await??;
        assert_eq!(replay.status(), StatusCode::SEE_OTHER, "{lang}");
        assert_eq!(replay.headers()[header::LOCATION], link);
        for (token, expected) in [
            ("invalid", StatusCode::FORBIDDEN),
            (csrf.as_str(), StatusCode::CONFLICT),
        ] {
            let response = app.clone().oneshot(post(fresh, token)?).await?;
            assert_eq!(response.status(), expected, "{lang}");
        }
        let history = app
            .clone()
            .oneshot(
                Request::get(&path)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(history.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(history.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(&format!("href=\"{link}\"")), "{lang}");
        assert_order_count(&fixture, count).await?;
        sqlx::query("DELETE FROM coin_purchase_holds WHERE account_id=$1")
            .bind(payer)
            .execute(&fixture.pool)
            .await?;
    }
    fixture.close().await
}
