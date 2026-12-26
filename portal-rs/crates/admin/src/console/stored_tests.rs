use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use ed25519_dalek::{Signer, SigningKey};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use tower::ServiceExt;

#[path = "stored_deletion_tests.rs"]
mod deletion;

#[path = "stored_analytics_tests.rs"]
mod analytics;

#[derive(Clone)]
struct Browser(Uuid);
impl web::StaffSession for Browser {
    async fn resolve(&self, _: &BrowserSession) -> Option<web::StaffIdentity> {
        Some(web::StaffIdentity {
            account: self.0,
            mfa_satisfied: true,
        })
    }
}
fn missing() -> std::io::Error {
    std::io::Error::other("missing browser evidence")
}
fn agent_request(
    operation: &str,
    body: Value,
) -> Result<Request<Body>, Box<dyn std::error::Error>> {
    let mut request = Request::post(format!("/internal/v1/admin-control/{operation}"))
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body)?))?;
    request.extensions_mut().insert(
        crate::control_http::VerifiedAgent::from_verified_certificate_cn(
            "oteryn-admin-agent/agent-a",
        )
        .map_err(|_| missing())?,
    );
    request.extensions_mut().insert(
        oteryn_internal_api::guard::VerifiedClient::from_verified_tls13_http11(
            oteryn_internal_api::guard::Identity::san("agent-a.internal")?,
        ),
    );
    Ok(request)
}
fn signed_result(
    key: &SigningKey,
    request: &signer::RequestEnvelope,
    value: Value,
) -> Result<signer::ResultEnvelope, Box<dyn std::error::Error>> {
    signed_result_with_status(key, request, value, signer::Status::Succeeded)
}

fn signed_result_with_status(
    key: &SigningKey,
    request: &signer::RequestEnvelope,
    value: Value,
    status: signer::Status,
) -> Result<signer::ResultEnvelope, Box<dyn std::error::Error>> {
    let mut result = signer::ResultEnvelope {
        request_id: request.request_id,
        admin_operation_id: request.admin_operation_id,
        status,
        error: (status == signer::Status::Rejected).then(|| signer::ResultError {
            code: "ADM_FORBIDDEN".into(),
            message: "AdmForbidden".into(),
            retryable: false,
        }),
        result: Json(value),
        dry_run_preview: None,
        game_ledger_id: None,
        audit_event_ids: vec![],
        effective_revision: None,
        progress: (status == signer::Status::InProgress).then(|| signer::Progress {
            step: 1,
            of: 2,
            text: "Reading character".into(),
        }),
        completed_at: if matches!(
            status,
            signer::Status::Accepted | signer::Status::InProgress
        ) {
            None
        } else {
            Some(OffsetDateTime::now_utc().format(&Rfc3339)?)
        },
        agent_id: "agent-a".into(),
        agent_build: "test-build".into(),
        signature: String::new(),
    };
    result.signature =
        URL_SAFE_NO_PAD.encode(key.sign(&signer::adm_x1_signing_bytes(&result)?).to_bytes());
    Ok(result)
}
async fn answer(
    internal: &Router,
    key: &SigningKey,
    request: signer::RequestEnvelope,
    value: Value,
) -> Result<(), Box<dyn std::error::Error>> {
    answer_with_status(internal, key, request, value, signer::Status::Succeeded).await
}

async fn answer_with_status(
    internal: &Router,
    key: &SigningKey,
    request: signer::RequestEnvelope,
    value: Value,
    status: signer::Status,
) -> Result<(), Box<dyn std::error::Error>> {
    let result = signed_result_with_status(key, &request, value, status)?;
    let schema: Value = serde_json::from_str(include_str!(
        "../control/fixtures/admin-control-v1/result.schema.json"
    ))?;
    assert!(jsonschema::validator_for(&schema)?.is_valid(&serde_json::to_value(&result)?));
    let response = internal
        .clone()
        .oneshot(agent_request("results", serde_json::to_value(&result)?)?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}
async fn browser_get(
    app: &Router,
    cookie: &str,
    path: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = browser_response(app, cookie, path).await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 200000).await?.to_vec(),
    )?)
}
async fn browser_response(
    app: &Router,
    cookie: &str,
    path: &str,
) -> Result<axum::response::Response, Box<dyn std::error::Error>> {
    Ok(app
        .clone()
        .oneshot(
            Request::get(path)
                .header("sec-fetch-site", "same-origin")
                .header("host", "staff.test")
                .header("cookie", cookie)
                .body(Body::empty())?,
        )
        .await?)
}
async fn poll(
    internal: &Router,
) -> Result<Vec<signer::RequestEnvelope>, Box<dyn std::error::Error>> {
    poll_epoch(internal, 1).await
}

async fn poll_epoch(
    internal: &Router,
    epoch: i64,
) -> Result<Vec<signer::RequestEnvelope>, Box<dyn std::error::Error>> {
    let response = internal
        .clone()
        .oneshot(agent_request(
            "channel",
            json!({"agent_id":"agent-a","owner_epoch":epoch,"wait_seconds":0,"limit":32}),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let queue: Vec<signer::RequestEnvelope> =
        serde_json::from_slice(&to_bytes(response.into_body(), 100000).await?)?;
    Ok(queue)
}
async fn speculative_gets_leave_queue_empty(
    reads: &Router,
    internal: &Router,
    cookie: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    for path in [
        "/admin/console/players?character=c-1",
        "/admin/console/audit",
        "/admin/console/access",
    ] {
        for (header, value) in [
            ("sec-purpose", "prefetch;prerender"),
            ("purpose", "prerender"),
        ] {
            let response = reads
                .clone()
                .oneshot(
                    Request::get(path)
                        .header("host", "staff.test")
                        .header("cookie", cookie)
                        .header("sec-fetch-site", "same-origin")
                        .header(header, value)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(
                poll(internal).await?.is_empty(),
                "{path} queued a speculative query"
            );
        }
    }
    Ok(())
}
async fn concurrent_identical_searches_share_pending_query(
    reads: &Router,
    internal: &Router,
    cookie: &str,
    pool: &PgPool,
    actor: Uuid,
) -> Result<(), Box<dyn std::error::Error>> {
    let form = browser_get(reads, cookie, "/admin/console/players").await?;
    let csrf = form
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .ok_or_else(missing)?;
    let submit = || -> Result<_, axum::http::Error> {
        Ok(reads.clone().oneshot(
            Request::post("/admin/console/players")
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&q=Knight&lang=en")))?,
        ))
    };
    let mut gate = pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(actor)
        .execute(&mut *gate)
        .await?;
    let first = tokio::spawn(submit()?);
    let second = tokio::spawn(submit()?);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let waiting: i64 = sqlx::query_scalar("WITH RECURSIVE blocked(pid) AS (SELECT pg_backend_pid() UNION SELECT a.pid FROM pg_stat_activity a JOIN blocked b ON b.pid=ANY(pg_blocking_pids(a.pid))) SELECT count(*)-1 FROM blocked")
                .fetch_one(&mut *gate).await?;
            if waiting >= 2 { return Ok::<_,sqlx::Error>(()); }
            sqlx::query("SELECT pg_stat_clear_snapshot()").execute(&mut *gate).await?;
            tokio::task::yield_now().await;
        }
    }).await??;
    gate.commit().await?;
    let (first, second) = (first.await?, second.await?);
    assert_eq!(first?.status(), StatusCode::SEE_OTHER);
    assert_eq!(second?.status(), StatusCode::SEE_OTHER);
    let submitted = poll(internal).await?;
    assert_eq!(
        submitted.len(),
        1,
        "identical searches must share one pending query"
    );
    assert_eq!(submitted[0].operation, "player.search");
    Ok(())
}
async fn retry_refuses_a_second_live_agent(
    reads: &Router,
    internal: &Router,
    pool: &PgPool,
    cookie: &str,
    key: &SigningKey,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = "/admin/console/players?lang=en&character=ambiguous-agent-target";
    browser_get(reads, cookie, path).await?;
    let requests = poll(internal).await?;
    assert_eq!(requests.len(), 1);
    let request = requests.into_iter().next().ok_or_else(missing)?;
    assert_eq!(request.operation, "player.character.get");
    let id = request.request_id;
    answer_with_status(
        internal,
        key,
        request,
        Value::Null,
        signer::Status::Rejected,
    )
    .await?;
    let html = browser_get(reads, cookie, path).await?;
    assert!(html.contains("Query rejected"));
    assert!(html.contains(&id.to_string()));
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .ok_or_else(missing)?;

    let late_path = "/admin/console/players?lang=en&character=late-result-target";
    browser_get(reads, cookie, late_path).await?;
    let pending = poll(internal).await?;
    assert_eq!(pending.len(), 1);
    let pending = pending.into_iter().next().ok_or_else(missing)?;
    assert_eq!(pending.operation, "player.character.get");

    let store = control::Store::new(pool.clone(), control::Config { enabled: true });
    let mut registration = pool.begin().await?;
    store
        .register_agent_in(
            &mut registration,
            &control::AgentHello {
                agent_id: "separate-scope".into(),
                build: "test-build".into(),
                catalog_digest: vec![2; 32],
                advertised_operations: vec![control::AdvertisedOperation {
                    operation: "world.list".into(),
                    operation_version: 1,
                    kind: control::Kind::Query,
                }],
                served_worlds: vec!["world-separate".into()],
                served_nodes: vec![],
                owner_epoch: 1,
            },
        )
        .await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *registration)
        .await?;
    let read = reads.clone().oneshot(
        Request::get(late_path)
            .header("sec-fetch-site", "same-origin")
            .header("host", "staff.test")
            .header("cookie", cookie)
            .body(Body::empty())?,
    );
    tokio::pin!(read);
    tokio::select! {
        response = &mut read => {
            return Err(std::io::Error::other(format!(
                "dossier read must wait for the ownership fence, received {}", response?.status()
            )).into());
        }
        barrier = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                )
                .bind(blocker)
                .fetch_one(pool)
                .await?;
                if waiting {
                    return Ok::<(), sqlx::Error>(());
                }
                tokio::task::yield_now().await;
            }
        }) => barrier??,
    }
    registration.commit().await?;
    assert_eq!(read.await?.status(), StatusCode::SERVICE_UNAVAILABLE);

    answer(
        internal,
        key,
        pending,
        json!({
            "character_id":"late-result-target","world_id":"world-a","name":"Late result knight",
            "level":42,"vocation":"knight","skills":[],"position":{"x":1,"y":2,"z":3},
            "online":true,"premium":true,"guild":null,"house":null,"bank_balance":"123",
            "last_logins":[],"sanctions":[]
        }),
    )
    .await?;
    let hidden = browser_get(reads, cookie, late_path).await?;
    assert!(hidden.contains("Unavailable"));
    assert!(!hidden.contains("Late result knight"));

    let retry = reads.clone().oneshot(
        Request::post("/admin/console/players/retry")
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&lang=en&operation=player.character.get&character=ambiguous-agent-target&request={id}"
            )))?,
    ).await?;
    assert_eq!(retry.status(), StatusCode::SERVICE_UNAVAILABLE);
    let unavailable = browser_get(reads, cookie, path).await?;
    assert!(unavailable.contains("Unavailable"));
    assert!(!unavailable.contains("Retry query"));
    assert!(poll(internal).await?.is_empty());
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM admin_control_requests WHERE target->>'character_id'='ambiguous-agent-target'",
    ).fetch_one(pool).await?;
    assert_eq!(count, 1);
    Ok(())
}

async fn expired_agent_owned_query_stays_pending(
    reads: &Router,
    internal: &Router,
    pool: &PgPool,
    cookie: &str,
    key: &SigningKey,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = "/admin/console/players?lang=en&character=agent-owned";
    browser_get(reads, cookie, path).await?;
    let requests = poll(internal).await?;
    assert_eq!(requests.len(), 1);
    let request = requests.into_iter().next().ok_or_else(missing)?;
    assert_eq!(request.operation, "player.character.get");
    answer_with_status(
        internal,
        key,
        request.clone(),
        Value::Null,
        signer::Status::Accepted,
    )
    .await?;
    sqlx::query(
        "UPDATE admin_control_requests SET issued_at=clock_timestamp()-interval '2 minutes',
             expires_at=clock_timestamp()-interval '1 second' WHERE request_id=$1",
    )
    .bind(request.request_id)
    .execute(pool)
    .await?;
    for status in [signer::Status::Accepted, signer::Status::InProgress] {
        if status == signer::Status::InProgress {
            answer_with_status(internal, key, request.clone(), Value::Null, status).await?;
        }
        let html = browser_get(reads, cookie, path).await?;
        assert!(!html.contains("Query expired"));
        assert!(!html.contains("Retry query"));
        let csrf = html
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .ok_or_else(missing)?;
        let retry = reads.clone().oneshot(
            Request::post("/admin/console/players/retry")
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&operation=player.character.get&character=agent-owned&request={}&lang=en",
                    request.request_id,
                )))?,
        ).await?;
        assert_eq!(retry.status(), StatusCode::CONFLICT);
        assert!(poll(internal).await?.is_empty());
    }
    answer_with_status(
        internal,
        key,
        request,
        Value::Null,
        signer::Status::Cancelled,
    )
    .await?;
    assert!(
        browser_get(reads, cookie, path)
            .await?
            .contains("Query cancelled")
    );
    Ok(())
}

async fn admission_reuses_reconciled_dossier(
    reads: &Router,
    internal: &Router,
    channel: &StoredChannel,
    actor: Uuid,
    cookie: &str,
    key: &SigningKey,
) -> Result<(), Box<dyn std::error::Error>> {
    use axum::{Extension, extract::State, routing::get};
    let path = "/admin/console/players?lang=en&character=completed-during-admission";
    browser_get(reads, cookie, path).await?;
    let requests = poll(internal).await?;
    assert_eq!(requests.len(), 1);
    let request = requests.into_iter().next().ok_or_else(missing)?;
    assert_eq!(request.operation, "player.character.get");
    let expected = request.request_id;
    let operation = "player.character.get";
    let routes = Router::new()
        .route(
            "/admit",
            get(
                async move |State(channel): State<StoredChannel>,
                            Extension(actor): Extension<CheckContext>,
                            Extension(session): Extension<BrowserSession>| {
                    let agent = {
                        let mut connection = channel.pool.acquire().await?;
                        channel
                            .store
                            .sole_live_query_agent(&mut connection, operation)
                            .await
                            .map_err(|_| Error::Unavailable)?
                            .ok_or(Error::Unavailable)?
                    };
                    let target =
                        StoredChannel::target(&agent, None, Some("completed-during-admission"))?;
                    channel
                        .submit_query(
                            actor,
                            &session,
                            &agent,
                            QuerySpec {
                                operation,
                                permission: "game.player.read",
                                grants: &[],
                                target,
                                params: json!({}),
                                risk: control::RiskClass::R1,
                                admission: QueryAdmission::Snapshot,
                            },
                        )
                        .await
                        .map(Extension)
                },
            ),
        )
        .with_state(channel.clone());
    let app = web::guarded(
        routes,
        channel.pool.clone(),
        web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Browser(actor),
        web::PortalIdentity::configured(channel.pool.clone()),
        Permission::Access,
    );
    // The dossier was selected while delivered. Admission runs after the
    // signed result has committed, as when a GET races reconciliation.
    answer(internal, key, request, json!({
        "character_id":"completed-during-admission","world_id":"world-a","name":"Reconciled Knight",
        "level":42,"vocation":"knight","skills":[],"position":{"x":1,"y":2,"z":3},
        "online":true,"premium":true,"guild":null,"house":null,"bank_balance":"0",
        "last_logins":[],"sanctions":[]
    })).await?;
    let reply = app
        .oneshot(
            Request::get("/admit")
                .header("host", "staff.test")
                .header("cookie", cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.extensions().get::<Uuid>().copied(), Some(expected),);
    assert!(poll(internal).await?.is_empty());
    Ok(())
}

fn reads_router(pool: &PgPool, actor: Uuid, channel: &StoredChannel) -> Router {
    let backend = super::super::access::StoredMetadata::new(
        pool.clone(),
        super::super::access::Flags { console: true },
        web::PortalIdentity::configured(pool.clone()),
        control::Config { enabled: true },
    )
    .with_channel(channel.clone());
    super::super::access::router(
        pool.clone(),
        super::super::access::Flags { console: true },
        web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Browser(actor),
        web::PortalIdentity::configured(pool.clone()),
        backend,
    )
}

async fn exercise_reads(
    internal: &Router,
    channel: StoredChannel,
    pool: PgPool,
    actor: Uuid,
    cookie: &str,
    agent_key: &SigningKey,
    check_correlation: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let reads = reads_router(&pool, actor, &channel);
    for path in ["/admin/console/audit", "/admin/console/access"] {
        reads
            .clone()
            .oneshot(
                Request::get(path)
                    .header("host", "staff.test")
                    .header("cookie", cookie)
                    .header("sec-fetch-site", "cross-site")
                    .body(Body::empty())?,
            )
            .await?;
        assert!(
            poll(internal).await?.is_empty(),
            "{path} queued a cross-site query"
        );
    }
    for method in [axum::http::Method::GET, axum::http::Method::HEAD] {
        let response = reads
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/admin/console/players?q=Knight")
                    .header("host", "staff.test")
                    .header("cookie", cookie)
                    .header("sec-fetch-site", "same-origin")
                    .header("sec-purpose", "prefetch")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            poll(internal).await?.is_empty(),
            "speculative player search queued a request"
        );
    }
    speculative_gets_leave_queue_empty(&reads, internal, cookie).await?;
    concurrent_identical_searches_share_pending_query(&reads, internal, cookie, &pool, actor)
        .await?;
    let path = "/admin/console/players?lang=en&character=c-1";
    browser_get(&reads, cookie, path).await?;
    let requests = poll(internal).await?;
    assert_eq!(requests.len(), 1);
    for request in requests {
        assert_eq!(request.operation, "player.character.get");
        answer(internal,agent_key,request,json!({"character_id":"c-1","world_id":"world-a","name":"Verified Knight","level":42,"vocation":"knight","skills":[],"position":{"x":1,"y":2,"z":3},"online":true,"premium":true,"guild":null,"house":null,"bank_balance":"123","last_logins":[],"sanctions":[]})).await?;
    }
    assert!(
        browser_get(&reads, cookie, path)
            .await?
            .contains("Verified Knight")
    );
    let requests = poll(internal).await?;
    assert_eq!(requests.len(), 2);
    let mut page_sources = Vec::new();
    for request in requests {
        let value = match request.operation.as_str() {
            "player.inventory.get" => {
                page_sources.push(("inventory_after", request.request_id, "inventory-cursor"));
                json!({"items":[{"instance_id":"verified-item","type_id":42,"parent_id":null,"location":"bag","count":"2"}],"stash_balances":[{"type_id":99,"count":"9007199254740993"}],"next_cursor":"inventory-cursor"})
            }
            "sanction.list" => {
                page_sources.push(("sanctions_after", request.request_id, "sanctions-cursor"));
                json!({"sanctions":[{"sanction_id":"verified-sanction","account_ref":null,"character_id":"c-1","kind":"warning","active":true,"starts_at":"2026-11-15T00:00:00Z","expires_at":null}],"next_cursor":"sanctions-cursor"})
            }
            _ => return Err(missing().into()),
        };
        answer(internal, agent_key, request, value).await?;
    }
    let html = browser_get(&reads, cookie, path).await?;
    assert!(html.contains("verified-item") && html.contains("verified-sanction"));
    assert!(html.contains("Stash · 99 · 9007199254740993"));
    if check_correlation {
        let path = "/admin/console/players?lang=en&character=c-4";
        browser_get(&reads, cookie, path).await?;
        let mut requests = poll(internal).await?;
        assert_eq!(requests.len(), 1);
        let request = requests.pop().ok_or_else(missing)?;
        assert_eq!(request.operation, "player.character.get");
        answer(internal,agent_key,request,json!({"character_id":"c-4","world_id":"world-a","name":"Inventory Refusal Knight","level":42,"vocation":"knight","skills":[],"position":{"x":1,"y":2,"z":3},"online":false,"premium":true,"guild":null,"house":null,"bank_balance":"123","last_logins":[],"sanctions":[]})).await?;
        browser_get(&reads, cookie, path).await?;
        let requests = poll(internal).await?;
        assert_eq!(requests.len(), 2);
        for request in requests {
            if request.operation == "player.inventory.get" {
                let mut result = signed_result(agent_key, &request, Value::Null)?;
                result.status = signer::Status::Rejected;
                result.error = Some(signer::ResultError {
                    code: "ADM_PRECONDITION_FAILED".into(),
                    message: "private inventory refusal detail".into(),
                    retryable: false,
                });
                result.signature = URL_SAFE_NO_PAD.encode(
                    agent_key
                        .sign(&signer::adm_x1_signing_bytes(&result)?)
                        .to_bytes(),
                );
                let response = internal
                    .clone()
                    .oneshot(agent_request("results", serde_json::to_value(result)?)?)
                    .await?;
                assert_eq!(response.status(), StatusCode::OK);
            } else {
                assert_eq!(request.operation, "sanction.list");
                answer(internal,agent_key,request,json!({"sanctions":[{"sanction_id":"sanction-after-refusal","character_id":"c-4","kind":"warning","active":true,"starts_at":"2026-11-15T00:00:00Z"}]})).await?;
            }
        }
        let body = browser_get(&reads, cookie, path).await?;
        assert!(body.contains("Inventory Refusal Knight"));
        assert!(body.contains("sanction-after-refusal"));
        assert!(body.contains("The character must be offline."));
        assert!(!body.contains("private inventory refusal detail"));
        let audits: Vec<String> = sqlx::query_scalar("SELECT operation FROM audit_log WHERE actor=$1 AND admin_control_target->>'character_id'='c-4' AND risk_class='R1' AND action=operation AND outcome='succeeded' ORDER BY operation")
            .bind(actor).fetch_all(&pool).await?;
        assert_eq!(
            audits,
            [
                "player.character.get",
                "player.character.get",
                "sanction.list"
            ]
        );

        for (character, code, status, message) in [
            (
                "c-2",
                "ADM_PRECONDITION_FAILED",
                StatusCode::CONFLICT,
                "The character must be offline.",
            ),
            (
                "c-3",
                "ADM_INVALID_PARAMS",
                StatusCode::BAD_REQUEST,
                "The selected target or filters are incompatible",
            ),
        ] {
            let path = format!("/admin/console/players?lang=en&character={character}");
            browser_get(&reads, cookie, &path).await?;
            let requests = poll(internal).await?;
            assert_eq!(requests.len(), 1);
            let request = requests.first().ok_or_else(missing)?;
            assert_eq!(request.operation, "player.character.get");
            let mut result = signed_result(agent_key, request, Value::Null)?;
            result.status = signer::Status::Rejected;
            result.error = Some(signer::ResultError {
                code: code.into(),
                message: "agent detail".into(),
                retryable: false,
            });
            result.signature = URL_SAFE_NO_PAD.encode(
                agent_key
                    .sign(&signer::adm_x1_signing_bytes(&result)?)
                    .to_bytes(),
            );
            let response = internal
                .clone()
                .oneshot(agent_request("results", serde_json::to_value(result)?)?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let response = browser_response(&reads, cookie, &path).await?;
            assert_eq!(response.status(), status);
            let body = String::from_utf8(to_bytes(response.into_body(), 200000).await?.to_vec())?;
            assert!(body.contains(message));
            assert!(!body.contains("agent detail"));
        }
    }
    for (field, source, cursor) in page_sources {
        let continuation = format!("/admin/console/players?lang=en&character=c-1&{field}={source}");
        assert!(
            html.replace("&#38;", "&")
                .contains(&format!("href=\"{continuation}\"")),
            "missing next page link for {field}"
        );
        assert!(
            !html.contains(cursor),
            "the opaque Game cursor must stay server-side"
        );
        let other_field = if field == "inventory_after" {
            "sanctions_after"
        } else {
            "inventory_after"
        };
        for bad in [
            format!("lang=en&character=c-1&{other_field}={source}"),
            format!("lang=en&character=c-1&{field}={}", Uuid::now_v7()),
            format!("lang=en&character=c-1&world=world-b&{field}={source}"),
        ] {
            assert_eq!(
                browser_response(&reads, cookie, &format!("/admin/console/players?{bad}"))
                    .await?
                    .status(),
                StatusCode::BAD_REQUEST
            );
            assert!(poll(internal).await?.is_empty());
        }
        browser_get(&reads, cookie, &continuation).await?;
        let mut requests = poll(internal).await?;
        assert_eq!(requests.len(), 1);
        let request = requests.pop().ok_or_else(missing)?;
        assert_eq!(request.target.character_id.as_deref(), Some("c-1"));
        assert_eq!(request.target.world_id.as_deref(), Some("world-a"));
        assert_eq!(request.params.0, json!({"cursor":cursor,"limit":100}));
        let id = request.request_id;
        let operation = request.operation.clone();
        answer_with_status(
            internal,
            agent_key,
            request,
            Value::Null,
            signer::Status::Rejected,
        )
        .await?;
        let html = browser_get(&reads, cookie, &continuation).await?;
        let form = html
            .split(&format!("data-operation=\"{operation}\""))
            .nth(1)
            .and_then(|s| s.split("</form>").next())
            .ok_or_else(missing)?;
        let retry = form
            .split("name=\"request\" value=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .ok_or_else(missing)?;
        assert!(retry.contains(&id.to_string()));
        let csrf = form
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .ok_or_else(missing)?;
        let response = reads.clone().oneshot(
            Request::post("/admin/console/players/retry")
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&operation={operation}&character=c-1&world=world-a&request={retry}&lang=en"
                )))?,
        ).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let request = poll(internal).await?.pop().ok_or_else(missing)?;
        assert_eq!(request.params.0, json!({"cursor":cursor,"limit":100}));
        let (value, row) = if field == "inventory_after" {
            assert_eq!(request.operation, "player.inventory.get");
            (
                json!({"items":[{"instance_id":"page-two-item","type_id":42,"location":"bag","count":"1"}],"stash_balances":[],"next_cursor":null}),
                "page-two-item",
            )
        } else {
            assert_eq!(request.operation, "sanction.list");
            (
                json!({"sanctions":[{"sanction_id":"page-two-sanction","character_id":"c-1","kind":"warning","active":true,"starts_at":"2026-11-15T00:00:00Z"}],"next_cursor":null}),
                "page-two-sanction",
            )
        };
        answer(internal, agent_key, request, value).await?;
        assert!(
            browser_get(&reads, cookie, &continuation)
                .await?
                .contains(row)
        );
        assert!(poll(internal).await?.is_empty());
    }
    browser_get(&reads, cookie, "/admin/console/access?lang=en").await?;
    browser_get(&reads, cookie, "/admin/console/audit?lang=en").await?;
    let mut requests = poll(internal).await?;
    assert_eq!(requests.len(), 2);
    if check_correlation {
        for request in &requests {
            let value = match request.operation.as_str() {
                "admin.policy.get" => json!({"operations":[{
                    "operation":"legacy-policy","min_risk_class":"R9",
                    "allowed_permissions":["game.world.read"],"worlds":["world-a"]
                }]}),
                "admin.ledger.query" => json!({"entries":[{
                    "request_id":request.request_id,"admin_operation_id":request.admin_operation_id,
                    "admin_id":actor,"ledger_id":"legacy-ledger","operation":"world.list",
                    "risk_class":"R9","status":"succeeded",
                    "target":{"world_id":"world-a","node_id":null,"character_id":null,"account_ref":null},
                    "started_at":"2026-11-15T00:00:00Z","finished_at":"2026-11-15T00:00:01Z","error_code":null
                }],"next_cursor":null}),
                _ => return Err(missing().into()),
            };
            let result = signed_result(agent_key, request, value)?;
            channel
                .store
                .record_result(
                    &control::NewResult {
                        request_id: request.request_id,
                        agent_id: result.agent_id.clone(),
                        status: control::Status::Succeeded,
                        game_ledger_id: None,
                        error_code: None,
                        payload: serde_json::to_value(result)?,
                    },
                    1,
                )
                .await?;
        }
        for (path, marker) in [
            ("/admin/console/access?lang=en", "legacy-policy"),
            ("/admin/console/audit?lang=en", "legacy-ledger"),
        ] {
            let html = browser_get(&reads, cookie, path).await?;
            assert!(html.contains("Waiting for data from the game"));
            assert!(!html.contains(marker));
        }
        let replacement = poll(internal).await?;
        assert_eq!(replacement.len(), 2);
        for fresh in &replacement {
            let old = requests
                .iter()
                .find(|r| r.operation == fresh.operation)
                .ok_or_else(missing)?;
            assert_ne!(fresh.request_id, old.request_id);
        }
        requests = replacement;
    }
    let query_id = requests
        .iter()
        .find(|r| r.operation == "admin.ledger.query")
        .ok_or_else(missing)?
        .request_id;
    for request in requests {
        let value = match request.operation.as_str() {
            "admin.policy.get" => {
                json!({"operations":[{"operation":"world.list","min_risk_class":"R0","allowed_permissions":["game.world.read"],"worlds":["world-a"]}]})
            }
            "admin.ledger.query" => {
                let ledger_request_id = Uuid::now_v7();
                json!({"entries":[{"request_id":ledger_request_id,"admin_operation_id":ledger_request_id,"admin_id":actor,"ledger_id":"verified-ledger","operation":"world.list","risk_class":"R0","status":"succeeded","target":{"world_id":"world-a","node_id":null,"character_id":null,"account_ref":null},"started_at":"2026-11-15T00:00:00Z","finished_at":"2026-11-15T00:00:01Z","error_code":null}],"next_cursor":null})
            }
            _ => return Err(missing().into()),
        };
        answer(internal, agent_key, request, value).await?;
    }
    assert!(
        browser_get(&reads, cookie, "/admin/console/access?lang=en")
            .await?
            .contains("game.world.read")
    );
    assert!(
        browser_get(&reads, cookie, "/admin/console/audit?lang=en")
            .await?
            .contains("verified-ledger")
    );
    if check_correlation {
        let audited: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM audit_log WHERE request_id=$1 AND action='admin.ledger.query' AND operation='admin.ledger.query' AND correlation_id=$1)").bind(query_id).fetch_one(&pool).await?;
        assert!(audited, "ledger read must reference its verified query");
        game_audit_continues_after_filtered_page(
            &reads, internal, &channel, actor, cookie, agent_key,
        )
        .await?;
    }
    browser_get(&reads, cookie, "/admin/console/approvals?lang=en").await?;
    multi_world_player_search(&reads, internal, cookie, &pool, agent_key).await?;
    expired_agent_owned_query_stays_pending(&reads, internal, &pool, cookie, agent_key).await?;
    admission_reuses_reconciled_dossier(&reads, internal, &channel, actor, cookie, agent_key)
        .await?;
    retry_refuses_a_second_live_agent(&reads, internal, &pool, cookie, agent_key).await?;
    Ok(())
}
async fn game_audit_continues_after_filtered_page(
    reads: &Router,
    internal: &Router,
    channel: &StoredChannel,
    actor: Uuid,
    cookie: &str,
    agent_key: &SigningKey,
) -> Result<(), Box<dyn std::error::Error>> {
    let pool = &channel.pool;
    let matched = Uuid::now_v7();
    let target = "archive & world";
    sqlx::query(
        "INSERT INTO audit_log(actor, action, target, before, after, request_id, created_at)
         SELECT $1, 'world.list', $2, '{}', '{}', $3, '2026-01-01'::timestamptz
         FROM generate_series(1, 101)",
    )
    .bind(actor)
    .bind(target)
    .bind(matched)
    .execute(pool)
    .await?;

    let path = |lang, filter: &str| {
        format!("/admin/console/audit?lang={lang}&admin={actor}&operation=world.list&{filter}")
    };
    let by_request = format!("request_id={matched}");
    let by_target = "target=archive+%26+world";
    let en = path("en", &by_request);
    let pl = path("pl", by_target);
    browser_get(reads, cookie, &en).await?;
    let mut queued = poll(internal).await?;
    assert_eq!(queued.len(), 1);
    let first = queued.pop().ok_or_else(missing)?;
    assert_eq!(first.operation, "admin.ledger.query");
    assert!(first.params.0.get("cursor").is_none());
    let from = OffsetDateTime::parse(
        first.params.0["from"].as_str().ok_or_else(missing)?,
        &time::format_description::well_known::Rfc3339,
    )?;
    let archived =
        (from + time::Duration::days(1)).format(&time::format_description::well_known::Rfc3339)?;
    let recent =
        (from + time::Duration::days(29)).format(&time::format_description::well_known::Rfc3339)?;
    let entry = |id, ledger, world, date| {
        json!({"request_id":id,"admin_operation_id":id,"admin_id":actor,
            "ledger_id":ledger,"operation":"world.list","risk_class":"R0","status":"succeeded",
            "target":{"world_id":world},"started_at":date,"finished_at":date})
    };
    let entries: Vec<_> = (0..100)
        .map(|_| entry(Uuid::now_v7(), "newer-game-row", "world-a", recent.as_str()))
        .collect();
    let cursor = "opaque+ledger&cursor=";
    let first_id = first.request_id;
    let first_params = first.params.0.clone();
    answer(
        internal,
        agent_key,
        first,
        json!({"entries":entries,"next_cursor":cursor}),
    )
    .await?;

    let links = |html: &str| {
        html.split("rel=\"next\" href=\"")
            .skip(1)
            .filter_map(|part| part.split_once('"'))
            .map(|(link, _)| link.replace("&#38;", "&").replace("&amp;", "&"))
            .collect::<Vec<_>>()
    };
    let mut continuations = Vec::new();
    for (search, filter, partial, label) in [
        (
            &en,
            by_request.as_str(),
            "No matching Game records on this page.",
            "Next page",
        ),
        (
            &pl,
            by_target,
            "Brak pasujących wpisów gry na tej stronie.",
            "Następna strona",
        ),
    ] {
        let html = browser_get(reads, cookie, search).await?;
        let available = links(&html);
        assert_eq!(available.len(), 2, "both audit sources have another page");
        assert!(html.contains(partial) && html.contains(label));
        assert!(!html.contains("No matching records."));
        assert!(!html.contains("Brak pasujących wpisów."));
        assert!(!html.contains("newer-game-row"));
        assert!(!html.contains(cursor));
        let platform = available
            .iter()
            .find(|link| link.contains("before="))
            .ok_or_else(missing)?;
        let game = available
            .iter()
            .find(|link| link.contains("game_after="))
            .ok_or_else(missing)?;
        assert!(!platform.contains("game_after="));
        assert!(game.contains(filter) && game.contains(&format!("game_after={first_id}")));
        assert!(!game.contains("before="));
        let html = browser_get(reads, cookie, platform).await?;
        let available = links(&html);
        assert_eq!(available.len(), 1);
        assert!(available[0].contains("before=") && available[0].contains("game_after="));
        assert!(
            poll(internal).await?.is_empty(),
            "Platform paging reuses the Game page"
        );
        continuations.push(game.clone());
    }

    let configured_reads = |control_enabled| {
        use super::super::access::{Flags, StoredMetadata, router};
        let flags = Flags { console: true };
        let accounts = web::PortalIdentity::configured(pool.clone());
        let config = control::Config {
            enabled: control_enabled,
        };
        let mut channel = channel.clone();
        channel.store = control::Store::new(pool.clone(), config);
        router(
            pool.clone(),
            flags,
            web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Browser(actor),
            accounts.clone(),
            StoredMetadata::new(pool.clone(), flags, accounts, config).with_channel(channel),
        )
    };
    let disabled = configured_reads(false);
    for next in &continuations {
        let html = browser_get(&disabled, cookie, next).await?;
        let available = links(&html);
        assert_eq!(available.len(), 1, "Platform paging stays available");
        assert!(available[0].contains("before=") && !available[0].contains("game_after="));
        assert!(!html.contains(first_id.to_string().as_str()));
        assert!(!html.contains("older-game-match") && !html.contains("newer-game-row"));
    }
    assert!(
        poll(internal).await?.is_empty(),
        "disabled Game control must not enqueue"
    );

    // Rebuild the browser router using the same database and follow the original links.
    let restarted = configured_reads(true);
    let reads = &restarted;
    for bad in [
        format!("{en}&game_after=bad"),
        format!("{en}&game_after={}", Uuid::now_v7()),
        format!(
            "{}&game_after={first_id}",
            en.replace("world.list", "world.get")
        ),
    ] {
        assert_eq!(
            browser_response(reads, cookie, &bad).await?.status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert!(
        poll(internal).await?.is_empty(),
        "bad continuations must not enqueue"
    );
    for next in &continuations {
        browser_get(reads, cookie, next).await?;
    }
    let mut queued = poll(internal).await?;
    assert_eq!(
        queued.len(),
        1,
        "pending continuation is reused across retries"
    );
    let next = queued.pop().ok_or_else(missing)?;
    let mut expected = first_params;
    expected["cursor"] = json!(cursor);
    assert_eq!(next.params.0, expected);
    let next_id = next.request_id;
    answer(
        internal,
        agent_key,
        next,
        json!({"entries":[entry(matched,"older-game-match",target,archived.as_str())]}),
    )
    .await?;
    for next in continuations {
        let html = browser_get(reads, cookie, &next).await?;
        assert!(html.contains("older-game-match"));
        assert!(!html.contains("newer-game-row"));
        let available = links(&html);
        assert_eq!(available.len(), 1);
        assert!(available[0].contains("before=") && available[0].contains("game_after="));
        assert!(
            browser_get(reads, cookie, &available[0])
                .await?
                .contains("older-game-match")
        );
    }
    for (lang, empty) in [
        ("en", "No matching records."),
        ("pl", "Brak pasujących wpisów."),
    ] {
        let exhausted = format!("{}&game_after={first_id}", path(lang, "target=missing"));
        let html = browser_get(reads, cookie, &exhausted).await?;
        assert!(html.contains(empty));
        assert!(links(&html).is_empty());
    }
    assert!(poll(internal).await?.is_empty());
    let audited: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT correlation_id FROM audit_log
         WHERE actor=$1 AND operation='admin.ledger.query' AND correlation_id=ANY($2)",
    )
    .bind(actor)
    .bind([first_id, next_id].as_slice())
    .fetch_all(pool)
    .await?;
    assert_eq!(audited.len(), 2);
    Ok(())
}
async fn multi_world_player_search(
    reads: &Router,
    internal: &Router,
    cookie: &str,
    pool: &PgPool,
    agent_key: &SigningKey,
) -> Result<(), Box<dyn std::error::Error>> {
    sqlx::query("UPDATE admin_control_agents SET served_worlds=ARRAY['world-a','world-b'],last_seen_at=now() WHERE agent_id='agent-a'")
        .execute(pool).await?;
    let form = browser_get(reads, cookie, "/admin/console/players?lang=en").await?;
    let csrf = form
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|value| value.split('"').next())
        .ok_or_else(missing)?;
    let response = reads
        .clone()
        .oneshot(
            Request::post("/admin/console/players")
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&q=Ranger&lang=en")))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let search_path = response.headers()["location"].to_str()?;
    let queued = poll(internal).await?;
    let [request] = queued.as_slice() else {
        return Err(missing().into());
    };
    assert_eq!(request.operation, "player.search");
    assert!(request.target.world_id.is_none());
    answer(internal, agent_key, request.clone(), json!({
        "players":[{"character_id":"c-2","name":"Verified Ranger","world_id":"world-b","level":10,"online":false}],
        "next_cursor":null
    })).await?;
    let html = browser_get(reads, cookie, search_path).await?;
    let path = "/admin/console/players?lang=en&character=c-2&world=world-b";
    assert!(html.replace("&#38;", "&").contains(path));
    assert!(html.contains("Verified Ranger"));
    let wrong = browser_response(
        reads,
        cookie,
        "/admin/console/players?character=c-2&world=unknown",
    )
    .await?;
    assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
    let malformed = browser_response(
        reads,
        cookie,
        "/admin/console/players?q=Ranger&world=world-b",
    )
    .await?;
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    assert!(poll(internal).await?.is_empty());
    // The dossier and the reads that follow it all wait for Game.
    let waiting = browser_get(reads, cookie, path).await?;
    assert_eq!(waiting.matches("Waiting for data from the game").count(), 3);
    assert!(!waiting.contains("<p>Unavailable</p>"));
    let dossier = poll(internal).await?;
    let [request] = dossier.as_slice() else {
        return Err(missing().into());
    };
    assert_eq!(request.operation, "player.character.get");
    assert_eq!(request.target.world_id.as_deref(), Some("world-b"));
    answer(internal, agent_key, request.clone(), json!({
        "character_id":"c-2","world_id":"world-b","name":"Verified Ranger","level":10,
        "vocation":"ranger","skills":[],"position":{"x":1,"y":2,"z":3},"online":false,
        "premium":false,"guild":null,"house":null,"bank_balance":"0","last_logins":[],"sanctions":[]
    })).await?;
    assert!(
        browser_get(reads, cookie, path)
            .await?
            .contains("Verified Ranger")
    );
    let related = poll(internal).await?;
    assert_eq!(related.len(), 2);
    assert!(
        related
            .iter()
            .all(|request| request.target.world_id.as_deref() == Some("world-b"))
    );
    for request in related {
        let value = match request.operation.as_str() {
            "player.inventory.get" => json!({"items":[],"stash_balances":[],"next_cursor":null}),
            "sanction.list" => json!({"sanctions":[],"next_cursor":null}),
            _ => return Err(missing().into()),
        };
        answer(internal, agent_key, request, value).await?;
    }
    sqlx::query(
        "UPDATE admin_control_agents SET served_worlds=ARRAY['world-a'] WHERE agent_id='agent-a'",
    )
    .execute(pool)
    .await?;
    Ok(())
}

const STORED_CONSOLE_AGENT_SEED: [u8; 32] = [23; 32];

struct StoredConsoleFixture {
    root: PgPool,
    schema: String,
    pool: PgPool,
    actor: Uuid,
    agent_key: SigningKey,
    channel: StoredChannel,
    internal: Router,
    app: Router,
    cookie: String,
    csrf: String,
    advertised: Vec<Value>,
}

async fn stored_console_fixture() -> Result<StoredConsoleFixture, Box<dyn std::error::Error>> {
    stored_console_fixture_for_world("world-a", vec![]).await
}

async fn stored_console_fixture_for_world(
    world: &str,
    allowed_nodes: Vec<String>,
) -> Result<StoredConsoleFixture, Box<dyn std::error::Error>> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("a2_console_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let path = format!("SET search_path TO {schema}");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query(AssertSqlSafe(path)).execute(c).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let actor = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,'console@example.test','test-only','active',now(),'en')").bind(actor).execute(&pool).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(actor).execute(&pool).await?;
    sqlx::query("INSERT INTO role_permissions(role_id,permission) SELECT id,unnest(ARRAY['game.world.read','game.player.read','game.sanction.read','game.audit.read','game.ops.read','game.node.read','game.db.read']) FROM roles WHERE key='platform_admin' ON CONFLICT DO NOTHING").execute(&pool).await?;
    let agent_key = SigningKey::from_bytes(&STORED_CONSOLE_AGENT_SEED);
    let validity = signer::Validity {
        not_before: 0,
        not_after: i64::MAX,
    };
    let binding = crate::control_http::AgentBinding {
        allowed_worlds: vec![world.into(), "world-b".into()],
        allowed_nodes,
        agent_id: "agent-a".into(),
        identity: oteryn_internal_api::guard::Identity::san("agent-a.internal")?,
        result_key: Some((agent_key.verifying_key(), validity)),
    };
    let mut ring = signer::KeyRing::new(true);
    ring.add(signer::AdminKey::new(
        "platform-admin-signer-1".into(),
        SigningKey::from_bytes(&[17; 32]),
        validity,
    )?)?;
    let channel = StoredChannel {
        pool: pool.clone(),
        store: control::Store::new(pool.clone(), control::Config { enabled: true }),
        signer: Some((Arc::new(ring), "platform-admin-signer-1".into())),
        bindings: vec![
            binding.clone(),
            crate::control_http::AgentBinding {
                agent_id: "agent-b".into(),
                ..binding.clone()
            },
        ],
    };
    let advertised: Vec<_> = [
        "world.list",
        "world.get",
        "ops.overview.get",
        "node.list",
        "db.status",
        "db.migrations.list",
        "player.search",
        "player.character.get",
        "player.inventory.get",
        "sanction.list",
        "admin.ledger.query",
        "admin.policy.get",
    ]
    .into_iter()
    .map(|operation| json!({"operation":operation,"version":1}))
    .collect();
    let internal = crate::control_http::router(pool.clone(), true, vec![binding])?;
    let response = internal.clone().oneshot(agent_request("hello", json!({"agent_id":"agent-a","build_revision":"test-build","catalog_digest":URL_SAFE_NO_PAD.encode([1;32]),
        "operations":advertised,"worlds":[world],"nodes":[],"owner_epoch":1,
        "clock":OffsetDateTime::now_utc().format(&Rfc3339)?}))?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let app = web::guarded(
        super::super::configured_routes(pool.clone(), true, channel.clone()),
        pool.clone(),
        web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Browser(actor),
        web::PortalIdentity::configured(pool.clone()),
        Permission::Access,
    );
    let response = app
        .clone()
        .oneshot(
            Request::get("/console/worlds?agent=agent-a&lang=en")
                .header("host", "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get("set-cookie")
        .ok_or_else(missing)?
        .to_str()?
        .split(';')
        .next()
        .ok_or_else(missing)?
        .to_owned();
    let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .ok_or_else(missing)?
        .to_owned();
    let token_hash = Sha256::digest(b"test-mfa-grant").to_vec();
    sqlx::query("UPDATE web_sessions SET account_id=$1,data=jsonb_build_object('mfa_grant','test-mfa-grant')").bind(actor).execute(&pool).await?;
    sqlx::query("INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at) VALUES($1,$2,$3,$4,'grant',now()+interval '1 hour')")
        .bind(token_hash).bind(actor).bind(Uuid::now_v7()).bind(vec![0_u8;32]).execute(&pool).await?;
    crate::test_staff::browser(&pool, actor, &cookie).await?;
    Ok(StoredConsoleFixture {
        root,
        schema,
        pool,
        actor,
        agent_key,
        channel,
        internal,
        app,
        cookie,
        csrf,
        advertised,
    })
}

fn ledger_entry(actor: Uuid, request: Uuid, ledger_id: &str, target: Value) -> Value {
    json!({
        "request_id": request, "admin_operation_id": request,
        "admin_id": actor, "ledger_id": ledger_id, "operation": "world.list",
        "risk_class": "R0", "status": "succeeded", "target": target,
        "started_at": "2026-11-15T00:00:00Z", "finished_at": "2026-11-15T00:00:01Z"
    })
}

async fn next_ledger_query(
    internal: &Router,
) -> Result<signer::RequestEnvelope, Box<dyn std::error::Error>> {
    let mut requests = poll(internal).await?;
    assert_eq!(requests.len(), 1);
    let request = requests.pop().ok_or_else(missing)?;
    assert_eq!(request.operation, "admin.ledger.query");
    Ok(request)
}

async fn game_audit_pagination(
    reads: &Router,
    internal: &Router,
    cookie: &str,
    agent_key: &SigningKey,
    pool: &PgPool,
    actor: Uuid,
) -> Result<(), Box<dyn std::error::Error>> {
    let requested = Uuid::now_v7();
    // Both sources have an older page. The Game peer has no request-ID predicate.
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 SELECT $1,'world.list','world-a','{}','{}',$2 FROM generate_series(1,101)",
    )
    .bind(actor)
    .bind(requested)
    .execute(pool)
    .await?;
    let path = format!(
        "/admin/console/audit?lang=pl&request_id={requested}&target=world-a&target_kind=world&operation=world.list&admin={actor}"
    );
    for invalid in [
        format!("{path}&game_before=bad"),
        "/admin/console/audit?target_kind=unsupported&target=world-a".into(),
    ] {
        let response = browser_response(reads, cookie, &invalid).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert!(poll(internal).await?.is_empty());
    browser_get(reads, cookie, &path).await?;
    let first = next_ledger_query(internal).await?;
    assert_eq!(first.params.0["world_id"], "world-a");
    assert_eq!(first.params.0["admin_id"], actor.to_string());
    assert_eq!(first.params.0["operation"], "world.list");
    assert!(first.params.0.get("request_id").is_none());
    let dates = (first.params.0["from"].clone(), first.params.0["to"].clone());
    let entries: Vec<_> = (0..100)
        .map(|_| {
            ledger_entry(
                actor,
                Uuid::now_v7(),
                "off-request",
                json!({"world_id":"world-a"}),
            )
        })
        .collect();
    let first_id = first.request_id;
    let peer = "page+/=&~2";
    answer(
        internal,
        agent_key,
        first,
        json!({"entries":entries,"next_cursor":peer}),
    )
    .await?;
    let first_html = browser_get(reads, cookie, &path).await?;
    assert!(first_html.contains("Częściowe wyniki gry"));
    assert!(!first_html.contains("off-request"));
    let hrefs = |html: &str| -> Vec<String> {
        html.split(r#"rel="next" href=""#)
            .skip(1)
            .filter_map(|tail| tail.split_once('"'))
            .map(|(href, _)| href.replace("&amp;", "&").replace("&#38;", "&"))
            .collect()
    };
    let links = hrefs(&first_html);
    assert_eq!(links.len(), 2);
    assert!(links[0].contains("&before=") && !links[0].contains("&game_after="));
    assert!(links[1].contains(&format!("game_after={first_id}")) && !links[1].contains("&before="));
    assert!(!first_html.contains(peer));
    let changed_target = links[1].replace("target=world-a", "target=world-b");
    assert_ne!(changed_target, links[1]);
    assert_eq!(
        browser_response(reads, cookie, &changed_target)
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(poll(internal).await?.is_empty());
    browser_get(reads, cookie, &links[1]).await?;
    let older = next_ledger_query(internal).await?;
    assert_eq!(older.params.0["cursor"], peer);
    assert_eq!(older.params.0["from"], dates.0);
    assert_eq!(older.params.0["to"], dates.1);
    assert_eq!(older.params.0["world_id"], "world-a");
    let matched = ledger_entry(
        actor,
        requested,
        "older-match",
        json!({"world_id":"world-a","character_id":"c-1"}),
    );
    let wrong_target = ledger_entry(
        actor,
        requested,
        "wrong-target",
        json!({"world_id":"world-b"}),
    );
    answer(
        internal,
        agent_key,
        older,
        json!({"entries":[matched, wrong_target]}),
    )
    .await?;
    let older_html = browser_get(reads, cookie, &links[1]).await?;
    assert!(older_html.contains("older-match") && !older_html.contains("wrong-target"));
    let links = hrefs(&older_html);
    assert_eq!(links.len(), 1);
    assert!(links[0].contains("&before=") && links[0].contains(&format!("game_after={first_id}")));
    let after_platform_move = browser_get(reads, cookie, &links[0]).await?;
    assert!(after_platform_move.contains("older-match"));
    assert!(poll(internal).await?.is_empty());

    for (query, key, target, partial) in [
        (
            "target=c-1&target_kind=character",
            "character_id",
            json!("c-1"),
            false,
        ),
        ("target=c-1", "character_id", Value::Null, true),
    ] {
        let path = format!("/admin/console/audit?lang=en&{query}");
        browser_get(reads, cookie, &path).await?;
        let request = next_ledger_query(internal).await?;
        assert_eq!(request.params.0[key], target);
        let mut request = request;
        let mut path = path;
        if partial {
            let first_page: Vec<_> = (0..100)
                .map(|_| {
                    ledger_entry(
                        actor,
                        requested,
                        "off-target",
                        json!({"character_id":"c-2"}),
                    )
                })
                .collect();
            answer(
                internal,
                agent_key,
                request,
                json!({"entries":first_page,"next_cursor":"other-page"}),
            )
            .await?;
            let html = browser_get(reads, cookie, &path).await?;
            assert!(html.contains("Partial Game results") && !html.contains("off-target"));
            path = hrefs(&html).pop().ok_or_else(missing)?;
            browser_get(reads, cookie, &path).await?;
            request = next_ledger_query(internal).await?;
            assert_eq!(request.params.0["cursor"], "other-page");
        }
        let row = ledger_entry(
            actor,
            requested,
            "character-match",
            json!({"character_id":"c-1"}),
        );
        answer(internal, agent_key, request, json!({"entries":[row]})).await?;
        let html = browser_get(reads, cookie, &path).await?;
        assert!(html.contains("character-match"));
        assert_eq!(html.contains("Partial Game results"), partial);
    }
    Ok(())
}

async fn game_audit_scope_free_and_failure(
    reads: &Router,
    internal: &Router,
    cookie: &str,
    agent_key: &SigningKey,
    pool: &PgPool,
    actor: Uuid,
) -> Result<(), Box<dyn std::error::Error>> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 VALUES ($1,'world.list','platform-visible-marker','{}','{}',$2)",
    )
    .bind(actor)
    .bind(id)
    .execute(pool)
    .await?;
    let path = "/admin/console/audit?lang=en&operation=world.list";
    browser_get(reads, cookie, path).await?;
    let request = next_ledger_query(internal).await?;
    let query_id = request.request_id;
    let entries = [
        ledger_entry(actor, id, "empty-target", json!({})),
        ledger_entry(
            actor,
            id,
            "null-target",
            json!({"account_ref":null,"world_id":null,"node_id":null,"character_id":null}),
        ),
    ];
    answer(internal, agent_key, request, json!({"entries":entries})).await?;
    for (lang, no_target) in [("en", "No target"), ("pl", "Bez celu")] {
        let html = browser_get(
            reads,
            cookie,
            &format!("/admin/console/audit?lang={lang}&operation=world.list"),
        )
        .await?;
        assert!(html.contains("platform-visible-marker"));
        assert!(html.contains("empty-target") && html.contains("null-target"));
        assert_eq!(html.matches(no_target).count(), 2);
    }
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='admin.ledger.query' AND request_id=$1 AND correlation_id=$1")
        .bind(query_id).fetch_one(pool).await?;
    assert_eq!(audited, 2);

    // A verified row still needs its local audit event before disclosure.
    sqlx::query(
        "ALTER TABLE audit_log ADD CONSTRAINT fixture_block_game_read
         CHECK (action <> 'admin.ledger.query') NOT VALID",
    )
    .execute(pool)
    .await?;
    let html = browser_get(reads, cookie, path).await?;
    assert!(html.contains("platform-visible-marker") && html.contains("Unavailable"));
    assert!(!html.contains("empty-target") && !html.contains("null-target"));
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT fixture_block_game_read")
        .execute(pool)
        .await?;

    let path = "/admin/console/audit?lang=en&admin=".to_owned() + &actor.to_string();
    browser_get(reads, cookie, &path).await?;
    let request = next_ledger_query(internal).await?;
    let mut entry = ledger_entry(actor, id, "unrenderable-row", json!({}));
    // The pinned receipt schema accepts a string here; the console needs a UUID.
    entry["request_id"] = json!("invalid-uuid");
    answer(internal, agent_key, request, json!({"entries":[entry]})).await?;
    let html = browser_get(reads, cookie, &path).await?;
    assert!(html.contains("platform-visible-marker") && html.contains("Unavailable"));
    assert!(!html.contains("unrenderable-row"));

    sqlx::query("DELETE FROM role_permissions WHERE permission='audit.view'")
        .execute(pool)
        .await?;
    assert_eq!(
        browser_response(reads, cookie, &path).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    sqlx::query("DELETE FROM role_permissions WHERE permission='game.audit.read'")
        .execute(pool)
        .await?;
    assert_eq!(
        browser_response(reads, cookie, &path).await?.status(),
        StatusCode::FORBIDDEN
    );
    assert!(poll(internal).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn postgres_game_audit_paginates_filtered_verified_receipts()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let fixture = stored_console_fixture().await?;
    let reads = reads_router(&fixture.pool, fixture.actor, &fixture.channel);
    let result = game_audit_pagination(
        &reads,
        &fixture.internal,
        &fixture.cookie,
        &fixture.agent_key,
        &fixture.pool,
        fixture.actor,
    )
    .await;
    fixture.pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&fixture.root, &fixture.schema).await?;
    result
}

#[tokio::test]
async fn postgres_game_audit_renders_scope_free_and_isolates_source_failure()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let fixture = stored_console_fixture().await?;
    let reads = reads_router(&fixture.pool, fixture.actor, &fixture.channel);
    let result = game_audit_scope_free_and_failure(
        &reads,
        &fixture.internal,
        &fixture.cookie,
        &fixture.agent_key,
        &fixture.pool,
        fixture.actor,
    )
    .await;
    fixture.pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&fixture.root, &fixture.schema).await?;
    result
}

async fn stored_console_browser_query_verified_result_and_ownership(
    check_lifecycle: bool,
    check_correlation: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let StoredConsoleFixture {
        root,
        schema,
        pool,
        actor,
        agent_key,
        channel,
        internal,
        app,
        cookie,
        csrf,
        ..
    } = stored_console_fixture().await?;
    let response = crate::test_staff::race_account_before_fence(
        &pool,
        actor,
        app.clone().oneshot(
            Request::post("/console/worlds")
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&agent=agent-a&operation=world.list&lang=en"
                )))?,
        ),
    )
    .await
    .map_err(|e| e as Box<dyn std::error::Error>)??;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response
        .headers()
        .get("location")
        .ok_or_else(missing)?
        .to_str()?
        .to_owned();
    let response = internal
        .clone()
        .oneshot(agent_request(
            "channel",
            json!({"agent_id":"agent-a","owner_epoch":1,"wait_seconds":0,"limit":32}),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let queued: Value = serde_json::from_slice(&to_bytes(response.into_body(), 100000).await?)?;
    let request: signer::RequestEnvelope = serde_json::from_value(queued[0].clone())?;
    channel
        .signer
        .as_ref()
        .ok_or_else(missing)?
        .0
        .verify(&request, OffsetDateTime::now_utc().unix_timestamp())?;
    let mut result = signer::ResultEnvelope {
        request_id: request.request_id,
        admin_operation_id: request.admin_operation_id,
        status: signer::Status::Succeeded,
        error: None,
        result: Json(
            json!({"worlds":[{"world_id":"world-a","name":"World A","state":"online","map_revision":"42","content_revision":"1","ruleset_revision":"1","policy_revision":"1","channels":[]}],"next_cursor":null}),
        ),
        dry_run_preview: None,
        game_ledger_id: None,
        audit_event_ids: vec![],
        effective_revision: Some("revision-1".into()),
        progress: None,
        completed_at: Some(
            if check_lifecycle {
                OffsetDateTime::parse(&request.issued_at, &Rfc3339)?.replace_nanosecond(0)?
            } else {
                OffsetDateTime::now_utc()
            }
            .format(&Rfc3339)?,
        ),
        agent_id: "agent-a".into(),
        agent_build: "test-build".into(),
        signature: String::new(),
    };
    result.signature = URL_SAFE_NO_PAD.encode(
        agent_key
            .sign(&signer::adm_x1_signing_bytes(&result)?)
            .to_bytes(),
    );
    let response = internal
        .clone()
        .oneshot(agent_request("results", serde_json::to_value(&result)?)?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let response = app
        .clone()
        .oneshot(
            Request::get(&location)
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains("World A") && html.contains("42") && html.contains("revision-1"));
    assert!(
        channel
            .read(
                Uuid::now_v7(),
                "agent-a",
                Operation::Worlds,
                None,
                Some(request.request_id)
            )
            .await?
            .result
            .is_none()
    );
    exercise_reads(
        &internal,
        channel.clone(),
        pool.clone(),
        actor,
        &cookie,
        &agent_key,
        check_correlation,
    )
    .await?;
    if check_correlation {
        let detail = app
            .clone()
            .oneshot(
                Request::post("/console/worlds")
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={csrf}&agent=agent-a&operation=world.get&target=world-a&lang=en"
                    )))?,
            )
            .await?;
        assert_eq!(detail.status(), StatusCode::SEE_OTHER);
        let path = detail.headers()["location"].to_str()?.to_owned();
        let response = internal
            .clone()
            .oneshot(agent_request(
                "channel",
                json!({
                    "agent_id":"agent-a","owner_epoch":1,"wait_seconds":0,"limit":32
                }),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let detail = serde_json::from_slice::<Vec<signer::RequestEnvelope>>(
            &to_bytes(response.into_body(), 100_000).await?,
        )?
        .into_iter()
        .find(|request| request.operation == "world.get")
        .ok_or_else(missing)?;
        let result = signed_result(
            &agent_key,
            &detail,
            json!({
                "world_id":"world-b","name":"Wrong world", "state":"ready","channels":[],
                "ruleset_revision":"1", "content_revision":"1","map_revision":"1","policy_revision":"1"
            }),
        )?;
        // Simulate a correctly signed receipt persisted before target matching.
        channel
            .store
            .record_result(
                &control::NewResult {
                    request_id: detail.request_id,
                    agent_id: result.agent_id.clone(),
                    status: control::Status::Succeeded,
                    game_ledger_id: None,
                    error_code: None,
                    payload: serde_json::to_value(result)?,
                },
                1,
            )
            .await?;
        let html = browser_get(&app, &cookie, &path).await?;
        assert!(!html.contains("Wrong world"));
        assert!(html.contains("Unavailable"));
        assert!(html.contains("Request fresh data"));
    }
    if check_lifecycle {
        let world_target = serde_json::to_value(&request.target)?;
        let mut scoped = channel.clone();
        scoped.bindings[0].allowed_worlds.clear();
        assert!(matches!(
            scoped
                .read(
                    actor,
                    "agent-a",
                    Operation::Worlds,
                    None,
                    Some(request.request_id)
                )
                .await,
            Err(Error::Unavailable)
        ));
        for (operation, page) in [
            (Operation::Overview, "dashboard"),
            (Operation::Worlds, "worlds"),
            (Operation::Nodes, "nodes"),
            (Operation::Database, "database"),
        ] {
            let target = if matches!(operation, Operation::Database) {
                serde_json::to_value(control::Target::default())?
            } else {
                world_target.clone()
            };
            sqlx::query("UPDATE admin_control_requests SET operation=$1, target=$3, params=$4 WHERE request_id=$2")
                .bind(operation.name())
                .bind(request.request_id)
                .bind(target)
                .bind(StoredChannel::ops_params(operation))
                .execute(&pool)
                .await?;
            for (status, label) in [
                ("queued", "Awaiting a stored result"),
                ("delivered", "Awaiting a stored result"),
                ("accepted", "Unavailable"),
                ("in_progress", "Unavailable"),
                ("failed", "Unavailable"),
                ("rejected", "Unavailable"),
                ("cancelled", "Unavailable"),
                ("expired", "Query expired"),
            ] {
                sqlx::query("UPDATE admin_control_requests SET status=$1,issued_at=clock_timestamp()-interval '120 seconds',expires_at=CASE WHEN $1='expired' THEN clock_timestamp()-interval '1 second' ELSE clock_timestamp()+interval '60 seconds' END WHERE request_id=$2")
            .bind(status).bind(request.request_id).execute(&pool).await?;
                let path = format!(
                    "/console/{page}?agent=agent-a&lang=en&request={}",
                    request.request_id
                );
                let html = browser_get(&app, &cookie, &path).await?;
                assert!(html.contains(label), "{status} must display {label}");
                let expected = match status {
                    "queued" | "delivered" => "pending",
                    "expired" => "expired",
                    _ => "unavailable",
                };
                let view = channel
                    .read(actor, "agent-a", operation, None, Some(request.request_id))
                    .await?;
                assert_eq!(view.status.key(), expected);
                let foreign = channel
                    .read(
                        Uuid::now_v7(),
                        "agent-a",
                        operation,
                        None,
                        Some(request.request_id),
                    )
                    .await?;
                assert!(matches!(foreign.status, QueryStatus::Unavailable));
                assert!(foreign.result.is_none());
            }
            for (status, label) in [
                ("queued", "Query expired"),
                ("delivered", "Query expired"),
                ("accepted", "Awaiting a stored result"),
                ("in_progress", "In progress"),
            ] {
                sqlx::query("UPDATE admin_control_requests SET status=$1,expires_at=clock_timestamp()-interval '1 second' WHERE request_id=$2").bind(status).bind(request.request_id).execute(&pool).await?;
                let path = format!(
                    "/console/{page}?agent=agent-a&lang=en&request={}",
                    request.request_id
                );
                assert!(
                    browser_get(&app, &cookie, &path).await?.contains(label),
                    "overdue {status} must display {label}"
                );
            }
        }
        sqlx::query("UPDATE admin_control_requests SET operation='world.list',status='queued',expires_at=clock_timestamp()+interval '60 seconds',target=$2,params='{}' WHERE request_id=$1")
            .bind(request.request_id)
            .bind(&world_target)
            .execute(&pool)
            .await?;
        let prior = channel
            .read(
                actor,
                "agent-a",
                Operation::Worlds,
                None,
                Some(request.request_id),
            )
            .await?;
        assert!(matches!(prior.status, QueryStatus::Pending));
        let foreign = channel
            .read(
                Uuid::now_v7(),
                "agent-a",
                Operation::Worlds,
                None,
                Some(request.request_id),
            )
            .await?;
        assert!(matches!(foreign.status, QueryStatus::Unavailable));
        sqlx::query("UPDATE admin_control_requests SET operation='world.list',status='succeeded',expires_at=clock_timestamp()+interval '60 seconds',target=$2,params=$3 WHERE request_id=$1").bind(request.request_id).bind(&world_target).bind(StoredChannel::ops_params(Operation::Worlds)).execute(&pool).await?;
    }
    let response = app
        .clone()
        .oneshot(
            Request::post("/console/worlds")
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&agent=agent-a&operation=world.list&lang=en"
                )))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    sqlx::query("UPDATE admin_control_agents SET owner_epoch=2 WHERE agent_id='agent-a'")
        .execute(&pool)
        .await?;
    let old_epoch = channel
        .read(
            actor,
            "agent-a",
            Operation::Worlds,
            None,
            Some(request.request_id),
        )
        .await?;
    assert!(old_epoch.result.is_none());
    assert!(matches!(old_epoch.status, QueryStatus::Unavailable));
    sqlx::query("INSERT INTO admin_control_agents(agent_id, build, catalog_digest, advertised_operations, served_worlds, served_nodes, owner_epoch) SELECT 'agent-b',build,catalog_digest,advertised_operations,served_worlds,served_nodes,3 FROM admin_control_agents WHERE agent_id='agent-a'").execute(&pool).await?;
    sqlx::query("UPDATE admin_control_requests SET status='expired',issued_at=LEAST(issued_at,clock_timestamp()-interval '2 seconds'),expires_at=clock_timestamp()-interval '1 second' WHERE request_id=$1")
        .bind(request.request_id)
        .execute(&pool)
        .await?;
    let moved = channel
        .read(
            actor,
            "agent-b",
            Operation::Worlds,
            None,
            Some(request.request_id),
        )
        .await?;
    assert_eq!(moved.status.key(), "expired");
    let claimed = channel.store.claim_pending("agent-b", 3, 32).await?;
    let handoff = claimed
        .iter()
        .find(|r| r.operation == "world.list")
        .ok_or_else(missing)?;
    result.request_id = handoff.request_id;
    result.admin_operation_id = handoff.admin_operation_id;
    result.agent_id = "agent-b".into();
    result.completed_at = Some(OffsetDateTime::now_utc().format(&Rfc3339)?);
    result.signature = URL_SAFE_NO_PAD.encode(
        agent_key
            .sign(&signer::adm_x1_signing_bytes(&result)?)
            .to_bytes(),
    );
    channel
        .store
        .record_result(
            &control::NewResult {
                request_id: handoff.request_id,
                agent_id: result.agent_id.clone(),
                status: control::Status::Succeeded,
                game_ledger_id: None,
                error_code: None,
                payload: serde_json::to_value(result)?,
            },
            3,
        )
        .await?;
    let moved = channel
        .read(
            actor,
            "agent-b",
            Operation::Worlds,
            None,
            Some(handoff.request_id),
        )
        .await?;
    assert_eq!(
        moved.result.ok_or_else(missing)?.request_id,
        handoff.request_id
    );
    let post_worlds = || {
        Request::post("/console/worlds")
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&agent=agent-b&operation=world.list&lang=en"
            )))
    };
    let before = app.clone().oneshot(post_worlds()?).await?;
    assert_eq!(before.status(), StatusCode::SEE_OTHER);
    let in_flight = channel.store.claim_pending("agent-b", 3, 32).await?;
    assert_eq!(in_flight.len(), 1);
    let still_current = app.clone().oneshot(post_worlds()?).await?;
    assert_eq!(
        before.headers()["location"],
        still_current.headers()["location"]
    );
    sqlx::query("UPDATE admin_control_agents SET owner_epoch=4 WHERE agent_id='agent-b'")
        .execute(&pool)
        .await?;
    let replacement = app.clone().oneshot(post_worlds()?).await?;
    assert_eq!(replacement.status(), StatusCode::SEE_OTHER);
    assert_ne!(
        replacement.headers()["location"],
        before.headers()["location"]
    );
    assert_eq!(
        channel.store.claim_pending("agent-b", 4, 32).await?.len(),
        1
    );
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    root.close().await;
    Ok(())
}

#[tokio::test]
async fn dossier_retry_replaces_superseded_delivery() -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let StoredConsoleFixture {
        root,
        schema,
        pool,
        actor,
        agent_key,
        channel,
        internal,
        cookie,
        csrf,
        advertised,
        ..
    } = stored_console_fixture().await?;
    let reads = reads_router(&pool, actor, &channel);
    let path = "/admin/console/players?lang=en&character=epoch-target";
    browser_get(&reads, &cookie, path).await?;
    let mut requests = poll(&internal).await?;
    assert_eq!(requests.len(), 1);
    let old = requests.pop().ok_or_else(missing)?;
    assert_eq!(old.operation, "player.character.get");

    let post_retry = |fields: &str| {
        Request::post("/admin/console/players/retry")
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&lang=en&operation=player.character.get&character=epoch-target&request={}{fields}",
                old.request_id,
            )))
    };
    for status in [signer::Status::Accepted, signer::Status::InProgress] {
        answer_with_status(&internal, &agent_key, old.clone(), Value::Null, status).await?;
        let html = browser_get(&reads, &cookie, path).await?;
        assert!(!html.contains("/admin/console/players/retry"));
        assert!(html.contains(&access::tr("en", "waiting")));
        assert_eq!(
            reads.clone().oneshot(post_retry("")?).await?.status(),
            StatusCode::CONFLICT
        );
        assert!(poll(&internal).await?.is_empty());
    }
    // Work accepted but never finished stops promising an answer after its window.
    let window = "UPDATE admin_control_requests SET issued_at=issued_at+$2*interval '1 hour',expires_at=expires_at+$2*interval '1 hour' WHERE request_id=$1";
    sqlx::query(window)
        .bind(old.request_id)
        .bind(-1)
        .execute(&pool)
        .await?;
    let html = browser_get(&reads, &cookie, path).await?;
    assert!(!html.contains(&access::tr("en", "waiting")));
    assert!(html.contains("Unavailable"));
    assert!(poll(&internal).await?.is_empty());
    sqlx::query(window)
        .bind(old.request_id)
        .bind(1)
        .execute(&pool)
        .await?;

    let response = internal.clone().oneshot(agent_request("hello", json!({
        "agent_id":"agent-a","build_revision":"test-build","catalog_digest":URL_SAFE_NO_PAD.encode([1;32]),
        "operations":advertised,"worlds":["world-a"],"nodes":[],"owner_epoch":2,
        "clock":OffsetDateTime::now_utc().format(&Rfc3339)?
    }))?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let dossier = json!({
        "character_id":"epoch-target","world_id":"world-a","name":"Fresh Epoch Knight",
        "level":42,"vocation":"knight","skills":[],"position":{"x":1,"y":2,"z":3},
        "online":true,"premium":true,"guild":null,"house":null,"bank_balance":"123",
        "last_logins":[],"sanctions":[]
    });
    let stale = signed_result(&agent_key, &old, dossier.clone())?;
    let response = internal
        .clone()
        .oneshot(agent_request("results", serde_json::to_value(stale)?)?)
        .await?;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    assert_eq!(body["error"]["code"], "ADM_AGENT_SUPERSEDED");

    let html = browser_get(&reads, &cookie, path).await?;
    assert!(html.contains("Query delivery was superseded"));
    assert!(html.contains(&format!("name=\"request\" value=\"{}\"", old.request_id)));
    assert!(html.contains("name=\"world\" value=\"world-a\""));
    assert!(poll_epoch(&internal, 2).await?.is_empty());

    for fields in ["&world=", "&world=world-b"] {
        assert_eq!(
            reads.clone().oneshot(post_retry(fields)?).await?.status(),
            StatusCode::BAD_REQUEST
        );
    }
    let (first, second) = tokio::join!(
        reads.clone().oneshot(post_retry("&world=world-a")?),
        reads.clone().oneshot(post_retry("&world=world-a")?),
    );
    let (mut first, mut second) = (first?, second?);
    if first.status() == StatusCode::CONFLICT {
        std::mem::swap(&mut first, &mut second);
    }
    assert_eq!(first.status(), StatusCode::SEE_OTHER);
    assert_eq!(second.status(), StatusCode::CONFLICT);
    let redirect = first.headers()["location"].to_str()?;
    assert!(redirect.contains("world=world-a"));
    assert!(redirect.contains("character=epoch-target"));
    browser_get(&reads, &cookie, redirect).await?;
    let mut requests = poll_epoch(&internal, 2).await?;
    assert_eq!(requests.len(), 1);
    let fresh = requests.pop().ok_or_else(missing)?;
    assert_ne!(fresh.request_id, old.request_id);
    assert_eq!(fresh.target.world_id.as_deref(), Some("world-a"));
    assert_eq!(fresh.target.character_id.as_deref(), Some("epoch-target"));
    let epoch_two = fresh.request_id;
    answer(&internal, &agent_key, fresh, dossier.clone()).await?;
    assert!(
        browser_get(&reads, &cookie, redirect)
            .await?
            .contains("Fresh Epoch Knight")
    );
    // Finish the other dossier sections before the worker restarts again.
    for request in poll_epoch(&internal, 2).await? {
        let result = match request.operation.as_str() {
            "player.inventory.get" => json!({"items":[],"stash_balances":[],"next_cursor":null}),
            "sanction.list" => json!({"sanctions":[],"next_cursor":null}),
            _ => return Err(missing().into()),
        };
        answer(&internal, &agent_key, request, result).await?;
    }

    // At the next epoch the dossier offers the original request again. Retry
    // admission must accept exactly the request the dossier offers.
    let response = internal.clone().oneshot(agent_request("hello", json!({
        "agent_id":"agent-a","build_revision":"test-build","catalog_digest":URL_SAFE_NO_PAD.encode([1;32]),
        "operations":advertised,"worlds":["world-a"],"nodes":[],"owner_epoch":3,
        "clock":OffsetDateTime::now_utc().format(&Rfc3339)?
    }))?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = browser_get(&reads, &cookie, path).await?;
    assert!(!html.contains("Fresh Epoch Knight"));
    assert!(html.contains("Query delivery was superseded"));
    assert!(html.contains(&format!("name=\"request\" value=\"{}\"", old.request_id)));
    let retry_request = |request: Uuid| {
        Request::post("/admin/console/players/retry")
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&lang=en&operation=player.character.get&character=epoch-target&request={request}&world=world-a",
            )))
    };
    assert_eq!(
        reads
            .clone()
            .oneshot(retry_request(epoch_two)?)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert!(poll_epoch(&internal, 3).await?.is_empty());
    let response = reads
        .clone()
        .oneshot(retry_request(old.request_id)?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let mut requests = poll_epoch(&internal, 3).await?;
    assert_eq!(requests.len(), 1);
    let fresh = requests.pop().ok_or_else(missing)?;
    assert_ne!(fresh.request_id, old.request_id);
    assert_ne!(fresh.request_id, epoch_two);
    assert_eq!(fresh.operation, "player.character.get");

    let admissions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM admin_control_requests
         WHERE actor=$1 AND operation='player.character.get' AND target->>'character_id'='epoch-target'",
    )
    .bind(actor)
    .fetch_one(&pool)
    .await?;
    assert_eq!(admissions, 3);
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn negotiated_player_search_selects_a_world() -> Result<(), Box<dyn std::error::Error>> {
    const CHILD: &str = "PORTAL_NEGOTIATED_PLAYER_SEARCH_TEST_CHILD";
    const DISPATCH: &str = "oteryn.admin-dispatch.v1";
    const REGISTRY_ENV: &str = "PORTAL_ADMIN_CONTROL_KEY_REGISTRY_JSON";
    if std::env::var_os(CHILD).is_none() {
        let key = SigningKey::from_bytes(&STORED_CONSOLE_AGENT_SEED);
        let public_key = URL_SAFE_NO_PAD.encode(key.verifying_key().as_bytes());
        let registry = json!([{
            "environment":"staging","key_id":"result-agent-a","purpose":"result",
            "agent_id":"agent-a","epochs":[2],"public_key":public_key,
            "not_before":0,"not_after":4102444800_i64,"retired_at":null,"revoked_at":null
        }]);
        let module = module_path!().split_once("::").ok_or_else(missing)?.1;
        let test = format!("{module}::negotiated_player_search_selects_a_world");
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .env("PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED", "true")
            .env("PORTAL_ADMIN_CONTROL_ENABLED", "true")
            .env(REGISTRY_ENV, registry.to_string())
            .output()?;
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}",
            String::from_utf8_lossy(&[output.stdout, output.stderr].concat())
        );
        return Ok(());
    }

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let StoredConsoleFixture {
        root,
        schema,
        pool,
        actor,
        agent_key,
        mut channel,
        cookie,
        ..
    } = stored_console_fixture().await?;
    let worlds = [Uuid::now_v7().to_string(), Uuid::now_v7().to_string()];
    channel.bindings[0].allowed_worlds = worlds.to_vec();
    let internal = crate::control_http::router_with_dispatch(
        pool.clone(),
        true,
        vec![channel.bindings[0].clone()],
        control::Phase2Allowlist::default(),
        Some(Arc::new(control::dispatch::Registry::parse(
            &std::env::var(REGISTRY_ENV)?,
        )?)),
    )?;
    sqlx::query("INSERT INTO admin_control_admission VALUES ('staging',7,false,true)")
        .execute(&pool)
        .await?;
    for world in &worlds {
        sqlx::query("INSERT INTO admin_control_route_owners VALUES ('staging',$1,'agent-a',2)")
            .bind(format!("world/{world}"))
            .execute(&pool)
            .await?;
    }
    let mut hello = agent_request(
        "hello",
        json!({
            "agent_id":"agent-a","build_revision":"test-build",
            "catalog_digest":URL_SAFE_NO_PAD.encode([1;32]),
            "operations":[{"operation":"player.search","version":1}],
            "worlds":worlds,"nodes":[],"owner_epoch":2,
            "clock":OffsetDateTime::now_utc().format(&Rfc3339)?
        }),
    )?;
    hello
        .headers_mut()
        .insert("oteryn-admin-dispatch", DISPATCH.parse()?);
    let response = internal.clone().oneshot(hello).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["oteryn-admin-dispatch"], DISPATCH);

    let reads = reads_router(&pool, actor, &channel);
    let form = browser_get(&reads, &cookie, "/admin/console/players?lang=en").await?;
    let csrf = form
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|value| value.split('"').next())
        .ok_or_else(missing)?;
    let search = |world: &str| {
        Request::post("/admin/console/players")
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf={csrf}&q=Ranger&lang=en{world}")))
    };
    let response = reads.clone().oneshot(search("")?).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    for world in &worlds {
        assert!(form.contains(&format!("<option value=\"{world}\">")));
        let response = reads
            .clone()
            .oneshot(search(&format!("&world={world}"))?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let search_path = response.headers()["location"].to_str()?;
        let mut poll = agent_request(
            "channel",
            json!({
                "agent_id":"agent-a","owner_epoch":2,"wait_seconds":0,"limit":32
            }),
        )?;
        poll.headers_mut()
            .insert("oteryn-admin-dispatch", DISPATCH.parse()?);
        let response = internal.clone().oneshot(poll).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let items: Vec<Value> =
            serde_json::from_slice(&to_bytes(response.into_body(), 100000).await?)?;
        assert_eq!(
            items.len(),
            1,
            "search should dispatch on the selected World"
        );
        let assignment = &items[0]["assignment"];
        let route = format!("world/{world}");
        assert_eq!(assignment["route"], route);
        let request: signer::RequestEnvelope = serde_json::from_value(items[0]["request"].clone())?;
        assert_eq!(request.operation, "player.search");
        assert_eq!(request.target.world_id.as_deref(), Some(world.as_str()));
        let receipt = signed_result(
            &agent_key,
            &request,
            json!({
                "players":[{"character_id":Uuid::now_v7(),"name":"Verified Ranger","world_id":world,"level":10,"online":false}],
                "next_cursor":null
            }),
        )?;
        let receipt = serde_json::to_value(receipt)?;
        let mut proof = json!({
            "body_sha256":URL_SAFE_NO_PAD.encode(Sha256::digest(control::canonical::encode_wire(&receipt)?)),
            "signature":"",
            "contract":"oteryn.admin-publication.v1","dispatch_ref":assignment["dispatch_ref"],
            "publisher_agent_id":"agent-a","publishing_epoch":2,"purpose":"result",
            "request_fingerprint":assignment["request_fingerprint"],"route":route
        });
        let signature = agent_key.sign(&signer::adm_x1_signing_bytes(&proof)?);
        proof["signature"] = json!(URL_SAFE_NO_PAD.encode(signature.to_bytes()));
        let mut result = agent_request("results", receipt)?;
        result.headers_mut().insert(
            "oteryn-admin-publication",
            URL_SAFE_NO_PAD
                .encode(control::canonical::encode_wire(&proof)?)
                .parse()?,
        );
        let response = internal.clone().oneshot(result).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            browser_get(&reads, &cookie, search_path)
                .await?
                .contains("Verified Ranger")
        );
    }
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn a2_stored_console_browser_query_verified_result_and_ownership()
-> Result<(), Box<dyn std::error::Error>> {
    let started = std::time::Instant::now();
    let result = stored_console_browser_query_verified_result_and_ownership(false, false).await;
    eprintln!(
        "a2_stored_console_browser_query_verified_result_and_ownership duration: {:?}",
        started.elapsed()
    );
    result
}

#[tokio::test]
async fn a3_configured_console_displays_every_lifecycle_outcome()
-> Result<(), Box<dyn std::error::Error>> {
    let started = std::time::Instant::now();
    let result = stored_console_browser_query_verified_result_and_ownership(true, false).await;
    eprintln!(
        "a3_configured_console_displays_every_lifecycle_outcome duration: {:?}",
        started.elapsed()
    );
    result
}

#[tokio::test]
async fn a3_stored_ledger_read_audit_references_source_query()
-> Result<(), Box<dyn std::error::Error>> {
    let started = std::time::Instant::now();
    let result = stored_console_browser_query_verified_result_and_ownership(false, true).await;
    eprintln!(
        "a3_stored_ledger_read_audit_references_source_query duration: {:?}",
        started.elapsed()
    );
    result
}

#[tokio::test]
async fn game_staff_access_respects_console_and_platform_permissions()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("game_staff_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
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

    let flags = access::Flags { console: true };
    let control = control::Config { enabled: true };
    control::Store::new(pool.clone(), control)
        .register_agent(&control::AgentHello {
            agent_id: "approval-agent".into(),
            build: "test-build".into(),
            catalog_digest: vec![1; 32],
            advertised_operations: vec![control::AdvertisedOperation {
                operation: "staff.ban".into(),
                operation_version: 1,
                kind: control::Kind::Command,
            }],
            served_worlds: vec![],
            served_nodes: vec![],
            owner_epoch: 1,
        })
        .await?;
    let requester = Uuid::now_v7();
    let normal = Uuid::now_v7();
    let oversized = Uuid::now_v7();
    let oversized_digest = "b".repeat(64);
    // These rows represent successful dry runs whose preview evidence is already stored.
    for (id, count, digest) in [
        (normal, 1, "a".repeat(64)),
        (oversized, 101, oversized_digest.clone()),
    ] {
        let effects: Vec<_> = (0..count)
            .map(|index| json!({"aggregate":"sanction", "id":format!("{id}-{index}")}))
            .collect();
        sqlx::query(
            "INSERT INTO admin_control_requests(request_id,admin_operation_id,operation,operation_version,kind,target,params,params_digest,dry_run,risk_class,actor,reason,approvals,issued_at,expires_at,nonce,signer_key_id,canonical_envelope,signature,status,agent_id,delivered_at)
             VALUES($1,$2,'staff.ban',1,'command',$3,$4,$5,true,'R4',$6,'{}','[]',clock_timestamp(),clock_timestamp()+interval '1 minute',$7,'test',$8,$9,'succeeded','approval-agent',clock_timestamp())",
        )
        .bind(id)
        .bind(Uuid::now_v7())
        .bind(json!({"account_ref": Uuid::now_v7()}))
        .bind(json!({"sanction_id":id, "sanction_revision":1, "evidence_refs":[], "expires_at":null}))
        .bind(vec![1u8; 32])
        .bind(requester)
        .bind(vec![1u8; 16])
        .bind(vec![1u8])
        .bind(vec![1u8; 64])
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO admin_control_previews(id,requester,operation,permission,intent_digest,preview_digest,preview,reason)
             VALUES($1,$2,'staff.ban','game.sanction.ban',$3,$4,$5,'{}')",
        )
        .bind(id)
        .bind(requester)
        .bind("c".repeat(64))
        .bind(&digest)
        .bind(json!({"digest":digest, "effects":effects}))
        .execute(&pool)
        .await?;
    }
    for (role, expected_console, expected_platform) in [
        ("game_master_senior", StatusCode::OK, StatusCode::FORBIDDEN),
        ("platform_admin", StatusCode::OK, StatusCode::OK),
    ] {
        let actor: Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,email_verified_at,locale) VALUES($1,'test-only','active',now(),'en') RETURNING id")
            .bind(format!("{role}@example.test"))
            .fetch_one(&pool)
            .await?;
        assert_eq!(
            sqlx::query(
                "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2"
            )
            .bind(actor)
            .bind(role)
            .execute(&pool)
            .await?
            .rows_affected(),
            1
        );
        let panel = web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        };
        let accounts = web::PortalIdentity::configured(pool.clone());
        let channel = StoredChannel {
            pool: pool.clone(),
            store: control::Store::new(pool.clone(), control),
            signer: None,
            bindings: vec![],
        };
        let backend = access::StoredMetadata::new(pool.clone(), flags, accounts.clone(), control)
            .with_channel(channel.clone());
        let app = web::guarded(
            super::super::configured_routes(pool.clone(), true, channel),
            pool.clone(),
            panel.clone(),
            Browser(actor),
            accounts.clone(),
            Permission::Access,
        )
        .merge(access::router(
            pool.clone(),
            flags,
            panel.clone(),
            Browser(actor),
            accounts.clone(),
            backend,
        ))
        .merge(web::router(pool.clone(), panel, Browser(actor), accounts));

        for (path, expected) in [
            (
                "/console/dashboard",
                if role == "platform_admin" {
                    StatusCode::FORBIDDEN
                } else {
                    expected_console
                },
            ),
            ("/admin/console/players", expected_console),
            ("/admin/console/audit", expected_console),
            ("/admin/roles", expected_platform),
            ("/admin/console/access", expected_console),
            ("/admin/console/approvals", expected_platform),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(path)
                        .header("host", "staff.test")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), expected, "{role} GET {path}");
        }

        // Game staff read the Game policy only, never Platform roles or agents.
        for lang in ["en", "pl"] {
            let path = format!("/admin/console/access?lang={lang}");
            let html = browser_get(&app, "", &path).await?;
            let platform = expected_platform == StatusCode::OK;
            assert!(html.contains(&access::tr(lang, "policy")), "{role}");
            for title in [
                "roles",
                "signers",
                "result-authority",
                "agents",
                "agent-contact",
            ] {
                let heading = format!("<h2>{}</h2>", access::tr(lang, title));
                assert_eq!(html.contains(&heading), platform, "{role} {title}");
            }
            for private in ["security_admin: ", "/admin/staff-invites", "approval-agent"] {
                assert!(platform || !html.contains(private), "{role} {private}");
            }
        }

        let approvals = || {
            Request::get("/admin/console/approvals?lang=en")
                .header("host", "staff.test")
                .body(Body::empty())
        };
        let response = app.clone().oneshot(approvals()?).await?;
        assert_eq!(response.status(), expected_platform, "{role} GET approvals");
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(!html.contains(&oversized.to_string()));
        assert!(!html.contains(&oversized_digest));

        if role != "platform_admin" {
            continue;
        }

        let requester: Uuid = sqlx::query_scalar(
            "SELECT id FROM accounts WHERE email='game_master_senior@example.test'",
        )
        .fetch_one(&pool)
        .await?;
        let request_id = Uuid::now_v7();
        let preview_digest = "ab".repeat(32);
        let store = control::Store::new(pool.clone(), control);
        let owner = control::AgentHello {
            agent_id: "agent-a".into(),
            build: "test-build".into(),
            catalog_digest: vec![1; 32],
            advertised_operations: vec![control::AdvertisedOperation {
                operation: "staff.ban".into(),
                operation_version: 1,
                kind: control::Kind::Command,
            }],
            served_worlds: vec!["world-a".into()],
            served_nodes: vec![],
            owner_epoch: 1,
        };
        store.register_agent(&owner).await?;
        // Seed the evidence left after a successful R4 dry run.
        sqlx::query(
            "INSERT INTO admin_control_requests
                (request_id,admin_operation_id,operation,operation_version,kind,target,
                 params,params_digest,dry_run,risk_class,actor,reason,approvals,issued_at,
                 expires_at,nonce,signer_key_id,canonical_envelope,signature,status,agent_id,delivered_at)
             VALUES ($1,$2,'staff.ban',1,'command',$3,'{}',$4,true,'R4',$5,$6,'[]',now(),
                     now()+interval '5 minutes',$7,'test-key',$8,$9,'succeeded',$10,now())",
        )
        .bind(request_id)
        .bind(Uuid::now_v7())
        // The agent names no nodes, so its World answers for this one.
        .bind(json!({
            "world_id": "world-a", "node_id": "node-a", "account_ref": Uuid::now_v7()
        }))
        .bind(vec![0_u8; 32])
        .bind(requester)
        .bind(json!({"code": "SUPPORT", "text": "Reviewed report", "ticket_ref": "T-1"}))
        .bind(vec![0_u8; 16])
        .bind(vec![0_u8])
        .bind(vec![0_u8; 64])
        .bind(&owner.agent_id)
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO admin_control_previews
                (id,requester,operation,permission,intent_digest,preview_digest,preview,reason)
             SELECT request_id,actor,operation,'game.sanction.ban',$2,$3,$4,reason
             FROM admin_control_requests WHERE request_id=$1",
        )
        .bind(request_id)
        .bind("cd".repeat(32))
        .bind(&preview_digest)
        .bind(json!({
            "digest": "game-preview-digest",
            "effects": [{
                "aggregate": "sanction", "id": "test-permanent-ban",
                "before_revision": "1", "after_revision": "2"
            }]
        }))
        .execute(&pool)
        .await?;

        let path = "/admin/console/approvals?lang=en";
        let request_label = request_id.to_string();
        let effect = "sanction · test-permanent-ban · 1 → 2";
        let denied = browser_get(&app, "", path).await?;
        assert!(
            !denied.contains(&request_label),
            "reviewer lacks ban permission"
        );
        assert!(!denied.contains(&preview_digest));
        assert!(!denied.contains(effect));

        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'")
            .bind(actor)
            .execute(&pool)
            .await?;
        let response = app.clone().oneshot(approvals()?).await?;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "authorized GET approvals"
        );
        let qualified = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(
            qualified.contains(&request_label),
            "qualified preview row missing"
        );
        assert!(
            qualified.contains(&format!("{preview_digest} · {effect}")),
            "qualified preview lacks its stored digest and effect"
        );

        assert!(qualified.contains(&format!("R4 · {normal} ·")));
        assert!(qualified.contains(&format!("R4 · {oversized} ·")));
        assert!(qualified.contains(&format!("{oversized_digest} · Effects unavailable")));
        assert!(!qualified.contains(&format!("{oversized}-0")));

        let disabled = access::StoredMetadata::new(
            pool.clone(),
            flags,
            web::PortalIdentity::configured(pool.clone()),
            control::Config::default(),
        );
        let reviewer = CheckContext {
            mfa_verified: true,
            ..CheckContext::new(actor)
        };
        assert!(
            matches!(
                access::Backend::approvals(&disabled, reviewer).await,
                Ok(None)
            ),
            "disabled control must hide the preview"
        );

        store
            .register_agent(&control::AgentHello {
                agent_id: "agent-b".into(),
                owner_epoch: 2,
                ..owner
            })
            .await?;
        let superseded = browser_get(&app, "", path).await?;
        assert!(
            !superseded.contains(&request_label),
            "preview owner lost the target"
        );
        assert!(!superseded.contains(&preview_digest));
        assert!(!superseded.contains(effect));
    }
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn game_staff_navigation_and_approval_evidence_respect_permissions()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("game_staff_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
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

    let flags = access::Flags { console: true };
    let control = control::Config { enabled: true };
    let store = control::Store::new(pool.clone(), control);
    store
        .register_agent(&control::AgentHello {
            agent_id: "review-agent".into(),
            build: "test-build".into(),
            catalog_digest: vec![1; 32],
            advertised_operations: vec![control::AdvertisedOperation {
                operation: "staff.ban".into(),
                operation_version: 1,
                kind: control::Kind::Command,
            }],
            served_worlds: vec!["review-world".into()],
            served_nodes: vec![],
            owner_epoch: 1,
        })
        .await?;
    let requester = Uuid::now_v7();
    let digest = "a".repeat(64);
    let oversized_digest = "b".repeat(64);
    for (preview_digest, count, marker) in [
        (&digest, 1, "visible-effect"),
        (&oversized_digest, 101, "oversized-effect"),
    ] {
        let request = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO admin_control_requests
             (request_id,admin_operation_id,operation,operation_version,kind,target,params,params_digest,
              dry_run,risk_class,actor,reason,approvals,issued_at,expires_at,nonce,signer_key_id,
              canonical_envelope,signature,status,agent_id,delivered_at)
             VALUES ($1,$1,'staff.ban',1,'command',$2,'{}',$3,true,'R4',$4,'{}','[]',
                     now(),now()+interval '5 minutes',$5,'test-key',$6,$7,'succeeded','review-agent',now())",
        )
        .bind(request)
        .bind(json!({"world_id":"review-world", "account_ref":Uuid::now_v7()}))
        .bind(vec![0_u8; 32])
        .bind(requester)
        .bind(vec![0_u8; 16])
        .bind(vec![0_u8])
        .bind(vec![0_u8; 64])
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO admin_control_previews
             (id,requester,operation,permission,intent_digest,preview_digest,preview,reason)
             VALUES ($1,$2,'staff.ban',$3,$4,$4,$5,'{}')",
        )
        .bind(request)
        .bind(requester)
        .bind(Permission::for_staff_operation(control::catalog::StaffOperation::Ban).as_str())
        .bind(preview_digest)
        .bind(json!({
            "digest": preview_digest,
            "effects": vec![json!({"aggregate":"sanction","id":marker}); count],
        }))
        .execute(&pool)
        .await?;
    }
    for (role, expected_console, expected_platform) in [
        ("game_support", StatusCode::OK, StatusCode::FORBIDDEN),
        ("game_master_senior", StatusCode::OK, StatusCode::FORBIDDEN),
        ("platform_admin", StatusCode::OK, StatusCode::OK),
    ] {
        let actor: Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,email_verified_at,locale) VALUES($1,'test-only','active',now(),'en') RETURNING id")
            .bind(format!("{role}@example.test"))
            .fetch_one(&pool)
            .await?;
        assert_eq!(
            sqlx::query(
                "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2"
            )
            .bind(actor)
            .bind(role)
            .execute(&pool)
            .await?
            .rows_affected(),
            1
        );
        let panel = web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        };
        let accounts = web::PortalIdentity::configured(pool.clone());
        let channel = StoredChannel {
            pool: pool.clone(),
            store: control::Store::new(pool.clone(), control),
            signer: None,
            bindings: vec![],
        };
        let backend = access::StoredMetadata::new(pool.clone(), flags, accounts.clone(), control)
            .with_channel(channel.clone());
        let app = web::guarded(
            super::super::configured_routes(pool.clone(), true, channel),
            pool.clone(),
            panel.clone(),
            Browser(actor),
            accounts.clone(),
            Permission::Access,
        )
        .merge(access::router(
            pool.clone(),
            flags,
            panel.clone(),
            Browser(actor),
            accounts.clone(),
            backend,
        ))
        .merge(web::router(pool.clone(), panel, Browser(actor), accounts));

        for (path, expected) in [
            (
                "/console/dashboard",
                if role == "platform_admin" {
                    StatusCode::FORBIDDEN
                } else {
                    expected_console
                },
            ),
            ("/admin/console/players", expected_console),
            ("/admin/console/audit", expected_console),
            ("/admin/roles", expected_platform),
            ("/admin/console/access", expected_console),
            ("/admin/console/approvals", expected_platform),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(path)
                        .header("host", "staff.test")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), expected, "{role} GET {path}");
        }
        for lang in ["en", "pl"] {
            for area in ["players", "audit"] {
                let html =
                    browser_get(&app, "", &format!("/admin/console/{area}?lang={lang}")).await?;
                assert_eq!(
                    html.contains(&format!("/admin/console/approvals?lang={lang}")),
                    expected_platform == StatusCode::OK,
                    "{role} GET {area} ({lang})",
                );
            }
        }
        if role == "platform_admin" {
            let path = "/admin/console/approvals?lang=en";
            assert!(!browser_get(&app, "", path).await?.contains(&digest));
            sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'")
                .bind(actor).execute(&pool).await?;
            let html = browser_get(&app, "", path).await?;
            assert!(html.contains(&digest) && html.contains("visible-effect"));
            assert!(html.contains(&format!("{oversized_digest} · Effects unavailable")));
            assert!(!html.contains("oversized-effect"));

            sqlx::query(
                "UPDATE admin_control_agents SET served_worlds='{}' WHERE agent_id='review-agent'",
            )
            .execute(&pool)
            .await?;
            let html = browser_get(&app, "", path).await?;
            assert!(!html.contains(&digest) && !html.contains(&oversized_digest));
        }
    }
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn adm2_ops_history_requires_both_flags() -> Result<(), Box<dyn std::error::Error>> {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    for (console, transport) in [(false, false), (false, true), (true, false)] {
        let channel = StoredChannel {
            pool: pool.clone(),
            signer: None,
            store: control::Store::new(pool.clone(), control::Config { enabled: transport }),
            bindings: Vec::new(),
        };
        let router = super::super::configured_routes(pool.clone(), console, channel);
        let response = router
            .oneshot(Request::get(super::super::commands::HISTORY).body(Body::empty())?)
            .await?;
        assert!(matches!(
            response.status(),
            StatusCode::NOT_FOUND | StatusCode::FORBIDDEN
        ));
    }
    Ok(())
}

#[tokio::test]
async fn postgres_world_and_command_history_audit_each_view()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let StoredConsoleFixture {
        root,
        schema,
        pool,
        actor,
        agent_key,
        internal,
        app,
        cookie,
        csrf,
        ..
    } = stored_console_fixture().await?;
    let result = async {
        sqlx::query("INSERT INTO role_permissions(role_id,permission)
            SELECT id,'game.world.ops' FROM roles WHERE key='platform_admin' ON CONFLICT DO NOTHING")
            .execute(&pool).await?;
        let query = app.clone().oneshot(
            Request::post("/console/worlds")
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&agent=agent-a&operation=world.get&target=world-a&lang=en")))?,
        ).await?;
        assert_eq!(query.status(), StatusCode::SEE_OTHER);
        let detail_path = query.headers()["location"].to_str()?.to_string();
        let request = poll(&internal).await?.into_iter()
            .find(|request| request.operation == "world.get").ok_or_else(missing)?;
        answer(&internal, &agent_key, request, json!({
            "world_id":"world-a","name":"World A","state":"maintenance","channels":[],
            "ruleset_revision":"1","content_revision":"1","map_revision":"1","policy_revision":"1"
        })).await?;
        for _ in 0..2 {
            assert!(browser_get(&app, &cookie, &detail_path).await?.contains("maintenance"));
            assert!(browser_get(&app, &cookie, "/en/admin/console/worlds/world-a/ops")
                .await?.contains("maintenance"));
            browser_get(&app, &cookie, "/console/commands/history?lang=en").await?;
        }
        for action in ["console.world.detail_viewed", "console.world.ops_viewed", "console.command.history_viewed"] {
            let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE actor=$1 AND action=$2")
                .bind(actor).bind(action).fetch_one(&pool).await?;
            assert_eq!(seen, 2, "{action}");
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    }.await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    root.close().await;
    result
}

#[tokio::test]
async fn postgres_adm3_node_post_rechecks_grant_after_route_authorization()
-> Result<(), Box<dyn std::error::Error>> {
    struct RevokedAfterRouteCheck(PgPermissions<web::PortalIdentity>);
    impl Permissions for RevokedAfterRouteCheck {
        async fn check(&self, actor: CheckContext, op: Operation) -> Result<(), Error> {
            self.0.check(actor, op).await
        }

        async fn check_report(
            &self,
            actor: CheckContext,
            permission: Permission,
        ) -> Result<(), Error> {
            self.0.check_report(actor, permission).await?;
            if permission == Permission::GameOpsRead {
                sqlx::query(
                    "DELETE FROM role_permissions
                     WHERE role_id=(SELECT id FROM roles WHERE key='platform_admin')
                       AND permission='game.node.read'",
                )
                .execute(&self.0.pool)
                .await?;
            }
            Ok(())
        }
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let StoredConsoleFixture {
        root,
        schema,
        pool,
        actor,
        mut channel,
        cookie,
        csrf,
        ..
    } = stored_console_fixture().await?;
    let outcome = async {
        let operation = super::super::node_telemetry::SERIES;
        channel.store = channel
            .store
            .with_phase2_allowlist(control::Phase2Allowlist::new(vec![operation.into()])?);
        channel.bindings[0].allowed_nodes.push("node-a".into());
        channel
            .store
            .register_agent(&control::AgentHello {
                agent_id: "agent-a".into(),
                build: "test-build".into(),
                catalog_digest: vec![1; 32],
                owner_epoch: 2,
                served_worlds: vec!["world-a".into()],
                served_nodes: vec!["node-a".into()],
                advertised_operations: vec![control::AdvertisedOperation {
                    operation: operation.into(),
                    operation_version: 1,
                    kind: control::Kind::Query,
                }],
            })
            .await?;
        let accounts = web::PortalIdentity::configured(pool.clone());
        let app = web::guarded(
            super::super::node_telemetry::routes(Console {
                enabled: true,
                pool: pool.clone(),
                channel,
                permissions: RevokedAfterRouteCheck(PgPermissions {
                    pool: pool.clone(),
                    accounts: web::PortalIdentity::configured(pool.clone()),
                }),
            }),
            pool.clone(),
            web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Browser(actor),
            accounts,
            Permission::Access,
        );
        let response = app
            .oneshot(
                Request::post("/console/monitoring/nodes?lang=en")
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={csrf}&lang=en&node=node-a&metric=cpu_percent"
                    )))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM admin_control_requests WHERE actor=$1 AND operation=$2",
        )
        .bind(actor)
        .bind(operation)
        .fetch_one(&pool)
        .await?;
        assert_eq!(count, 0);
        Ok::<_, Box<dyn std::error::Error>>(())
    }
    .await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    outcome
}

#[tokio::test]
async fn negotiated_node_query_is_visible_in_staff_and_live_worlds()
-> Result<(), Box<dyn std::error::Error>> {
    negotiated_console_query(
        true,
        "negotiated_node_query_is_visible_in_staff_and_live_worlds",
    )
    .await
}

#[tokio::test]
async fn negotiated_world_query_uses_registry_result_key() -> Result<(), Box<dyn std::error::Error>>
{
    negotiated_console_query(false, "negotiated_world_query_uses_registry_result_key").await
}

async fn negotiated_console_query(
    node: bool,
    test: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use sha2::Digest;
    let legacy_key = SigningKey::from_bytes(&STORED_CONSOLE_AGENT_SEED);
    let result_key = if node {
        legacy_key.clone()
    } else {
        SigningKey::from_bytes(&[9; 32])
    };
    let child = "OTERYN_NEGOTIATED_CONSOLE_TEST_CHILD";
    if std::env::var(child).as_deref() != Ok(test) {
        let world = Uuid::now_v7();
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", &format!("console::stored::tests::{test}"), "--nocapture"])
            .env(child, test)
            .env("OTERYN_NEGOTIATED_CONSOLE_TEST_WORLD", world.to_string())
            .env("PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED", "true")
            .env("PORTAL_ADMIN_CONTROL_ENABLED", "true")
            .env("PORTAL_ADMIN_CONTROL_EVIDENCE_PEERS_JSON", r#"[{"environment":"staging","san":"evidence.test"}]"#)
            .env("PORTAL_ADMIN_CONTROL_AGENTS_JSON", json!([{
                "cn":"oteryn-admin-agent/agent-a", "identity":{"san":"agent-a.internal"},
                "allowed_worlds":[world], "allowed_nodes":["node-a"],
                "result_key":{"public_key":URL_SAFE_NO_PAD.encode(legacy_key.verifying_key().as_bytes()),
                    "not_before":0, "not_after":i64::MAX}
            }]).to_string())
            .env("PORTAL_ADMIN_CONTROL_KEY_REGISTRY_JSON", json!([{
                "environment":"staging", "key_id":"result-key", "purpose":"result", "agent_id":"agent-a",
                "epochs":[2], "public_key":URL_SAFE_NO_PAD.encode(result_key.verifying_key().as_bytes()),
                "not_before":0, "not_after":i64::MAX, "retired_at":null, "revoked_at":null
            }]).to_string())
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let world: Uuid = std::env::var("OTERYN_NEGOTIATED_CONSOLE_TEST_WORLD")?.parse()?;
    let world_id = world.to_string();
    let StoredConsoleFixture {
        root,
        schema,
        pool,
        app,
        cookie,
        csrf,
        ..
    } = stored_console_fixture_for_world(&world_id, vec!["node-a".into()]).await?;
    let internal = crate::control_http::configured_router(pool.clone())?;
    let route = format!("world/{world}");
    sqlx::query("INSERT INTO admin_control_admission VALUES ('staging', 7, false, true)")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO admin_control_route_owners VALUES ('staging', $1, 'agent-a', 2)")
        .bind(&route)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO admin_control_node_worlds VALUES ('staging', 'node-a', $1)")
        .bind(world)
        .execute(&pool)
        .await?;

    let (operation, page, target, payload) = if node {
        (
            "node.get",
            "nodes",
            "node-a",
            json!({
                "node_id":"node-a", "ready":true, "build":"observed-test-build",
                "host":"node-a.internal", "uptime_seconds":10,
                "cpu_percent":17, "memory_bytes":"1024", "worlds":[world]
            }),
        )
    } else {
        (
            "world.get",
            "worlds",
            world_id.as_str(),
            json!({
                "world_id":world, "name":"Negotiated Test World", "state":"online",
                "map_revision":"42", "content_revision":"1", "ruleset_revision":"1",
                "policy_revision":"1", "channels":[]
            }),
        )
    };
    let send = |mut req: Request<Body>| {
        req.headers_mut().insert(
            "oteryn-admin-dispatch",
            axum::http::HeaderValue::from_static("oteryn.admin-dispatch.v1"),
        );
        internal.clone().oneshot(req)
    };
    let response = send(agent_request("hello", json!({
        "agent_id":"agent-a", "build_revision":"test-build", "catalog_digest":URL_SAFE_NO_PAD.encode([1;32]),
        "operations":[{"operation":operation,"version":1}], "worlds":[world],
        "nodes":if node { vec!["node-a"] } else { vec![] },
        "owner_epoch":2, "clock":OffsetDateTime::now_utc().format(&Rfc3339)?
    }))?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("/console/{page}"))
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&agent=agent-a&operation={operation}&target={target}&lang=en"
                )))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()["location"].to_str()?.to_owned();

    let response = send(agent_request(
        "channel",
        json!({
            "agent_id":"agent-a", "owner_epoch":2, "wait_seconds":0, "limit":32
        }),
    )?)
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let batch: Value = serde_json::from_slice(&to_bytes(response.into_body(), 100000).await?)?;
    let request: signer::RequestEnvelope = serde_json::from_value(batch[0]["request"].clone())?;
    assert_eq!(request.target.world_id.as_deref(), Some(world_id.as_str()));
    if node {
        assert_eq!(request.target.node_id.as_deref(), Some("node-a"));
    }
    let result = serde_json::to_value(signed_result(&result_key, &request, payload)?)?;
    let assignment = &batch[0]["assignment"];
    let mut proof = json!({
        "contract":"oteryn.admin-publication.v1", "purpose":"result",
        "dispatch_ref":assignment["dispatch_ref"], "route":route,
        "request_fingerprint":assignment["request_fingerprint"],
        "body_sha256":URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(control::canonical::encode_wire(&result)?)),
        "publisher_agent_id":"agent-a", "publishing_epoch":2, "signature":"",
    });
    proof["signature"] = json!(
        URL_SAFE_NO_PAD.encode(
            result_key
                .sign(&signer::adm_x1_signing_bytes(&proof)?)
                .to_bytes()
        )
    );
    let mut post = agent_request("results", result)?;
    post.headers_mut().insert(
        "oteryn-admin-publication",
        URL_SAFE_NO_PAD
            .encode(control::canonical::encode_wire(&proof)?)
            .parse()?,
    );
    let response = send(post).await?;
    assert_eq!(response.status(), StatusCode::OK);

    let mut pages = vec![location];
    if node {
        pages.push(format!(
            "/en/admin/console/worlds?agent=agent-a&node=node-a&nodes_request={}",
            request.request_id
        ));
    }
    let mut missing = Vec::new();
    for path in pages {
        let response = app
            .clone()
            .oneshot(
                Request::get(&path)
                    .header("host", "staff.test")
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
        if !html.contains(if node {
            "observed-test-build"
        } else {
            "Negotiated Test World"
        }) {
            missing.push(path);
        }
    }
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    assert!(
        missing.is_empty(),
        "completed query missing from {missing:?}"
    );
    Ok(())
}

#[tokio::test]
async fn catalog_read_forms_dispatch_and_render_signed_results()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let StoredConsoleFixture {
        root,
        schema,
        pool,
        actor,
        agent_key,
        mut channel,
        cookie,
        csrf,
        mut advertised,
        ..
    } = stored_console_fixture().await?;
    channel.store = channel.store.with_catalog_reads(true);
    let internal = crate::control_http::router_with_catalog_reads(
        pool.clone(),
        true,
        vec![channel.bindings[0].clone()],
        Default::default(),
        None,
        true,
    )?;
    let app = web::guarded(
        super::super::configured_routes(pool.clone(), true, channel),
        pool.clone(),
        web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Browser(actor),
        web::PortalIdentity::configured(pool.clone()),
        Permission::Access,
    );
    advertised.extend(
        control::catalog::AGENT_CATALOG_READS
            .map(|operation| json!({"operation":operation,"version":1})),
    );
    let registered = internal.clone().oneshot(agent_request("hello", json!({
        "agent_id":"agent-a","build_revision":"test-build","catalog_digest":URL_SAFE_NO_PAD.encode([1;32]),
        "operations":advertised,"worlds":["world-a"],"nodes":[],"owner_epoch":1,
        "clock":OffsetDateTime::now_utc().format(&Rfc3339)?
    }))?).await?;
    assert_eq!(registered.status(), StatusCode::OK);

    let analytics_route = "/console/analytics-catalog";
    sqlx::query("DELETE FROM role_permissions WHERE permission='game.analytics.read' AND role_id=(SELECT id FROM roles WHERE key='platform_admin')").execute(&pool).await?;
    assert_eq!(
        browser_response(&app, &cookie, analytics_route)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO role_permissions(role_id, permission) SELECT id,'game.analytics.read' FROM roles WHERE key='platform_admin' ON CONFLICT DO NOTHING")
        .execute(&pool).await?;

    for (route, operation, permission, params, result, projected) in [
        (
            "/console/agents",
            "admin.agent.list",
            "game.ops.read",
            json!({"limit":100}),
            json!({"agents":[{"agent_id":"game-reported-agent","build":"fixture-build","catalog_digest":"fixture-digest","last_heartbeat":"2026-11-15T00:00:00Z","connected":true}],"next_cursor":null}),
            ["game-reported-agent", "fixture-digest"],
        ),
        (
            analytics_route,
            "analytics.catalog",
            "game.analytics.read",
            json!({}),
            json!({"metrics":[{"query_id":"fixture-query","metric_revision":"fixture-metric-revision","watermark":null}]}),
            ["fixture-query", "fixture-metric-revision"],
        ),
    ] {
        let selected = format!("{route}?agent=agent-a&lang=en");
        assert!(
            browser_get(&app, &cookie, &selected)
                .await?
                .contains(&format!("name=\"operation\" value=\"{operation}\""))
        );
        let submit = |token, target| {
            Request::post(route)
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={token}&agent=agent-a&operation={operation}&lang=en&target={target}"
                )))
        };
        assert_eq!(
            app.clone()
                .oneshot(submit("incorrect", "")?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(submit(&csrf, "world-a")?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert!(poll(&internal).await?.is_empty());
        let queued = app.clone().oneshot(submit(&csrf, "")?).await?;
        assert_eq!(queued.status(), StatusCode::SEE_OTHER);
        let location = queued
            .headers()
            .get("location")
            .ok_or_else(missing)?
            .to_str()?;
        let [request]: [signer::RequestEnvelope; 1] =
            poll(&internal).await?.try_into().map_err(|_| missing())?;
        assert_eq!(request.operation, operation);
        assert_eq!(request.actor.permission, permission);
        assert_eq!(
            serde_json::to_value(&request.target)?,
            serde_json::to_value(control::Target::default())?
        );
        assert_eq!(request.params.0, params);
        assert!(location.contains(&request.request_id.to_string()));
        let invalid = signed_result(&agent_key, &request, json!({}))?;
        let refused = internal
            .clone()
            .oneshot(agent_request("results", serde_json::to_value(invalid)?)?)
            .await?;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        answer(&internal, &agent_key, request, result).await?;
        let html = browser_get(&app, &cookie, location).await?;
        for value in projected {
            assert!(html.contains(value), "{value}");
        }
    }
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn postgres_policy_completed_during_admission_is_rendered()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let fixture = stored_console_fixture().await?;
    let reads = reads_router(&fixture.pool, fixture.actor, &fixture.channel);
    let path = "/admin/console/access?lang=en";
    browser_get(&reads, &fixture.cookie, path).await?;
    let request = poll(&fixture.internal).await?.pop().ok_or_else(missing)?;
    assert_eq!(request.operation, "admin.policy.get");
    let mut holder = fixture.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
        .bind(fixture.actor)
        .execute(&mut *holder)
        .await?;
    let reconcile = async {
        // Wait for admission to reach its account lock after the first lookup.
        loop {
            sqlx::query("SELECT pg_stat_clear_snapshot()")
                .execute(&mut *holder)
                .await?;
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM pg_stat_activity
                 WHERE pg_backend_pid()=ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *holder)
            .await?;
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
        let policy = json!({"operations":[{
            "operation":"world.list",
            "min_risk_class":"R0",
            "allowed_permissions":["game.world.read"],
            "worlds":["world-a"]
        }]});
        answer(&fixture.internal, &fixture.agent_key, request, policy).await?;
        holder.commit().await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (html, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::try_join!(browser_get(&reads, &fixture.cookie, path), reconcile)
    })
    .await??;
    assert!(html.contains("world.list · R0"));
    assert!(poll(&fixture.internal).await?.is_empty());
    fixture.pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&fixture.root, &fixture.schema).await?;
    Ok(())
}

#[tokio::test]
async fn postgres_access_keeps_roles_when_policy_is_unavailable()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let mut fixture = stored_console_fixture().await?;
    // The live agent advertises policy but admission has no signer.
    fixture.channel.signer = None;
    let reads = reads_router(&fixture.pool, fixture.actor, &fixture.channel);
    for lang in ["en", "pl"] {
        let path = format!("/admin/console/access?lang={lang}");
        let html = browser_get(&reads, &fixture.cookie, &path).await?;
        assert!(html.contains(&format!("<h2>{}</h2>", access::tr(lang, "roles"))));
        assert!(html.contains(&access::tr(lang, "unavailable")));
    }
    let views: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='console.viewed'
        AND target='access' AND after @> jsonb_build_object('platform',true,'policy',false)",
    )
    .bind(fixture.actor)
    .fetch_one(&fixture.pool)
    .await?;
    assert_eq!(views, 2);
    sqlx::query(
        "DELETE FROM role_permissions WHERE permission='admin.roles.manage' AND role_id IN
        (SELECT role_id FROM account_roles WHERE account_id=$1)",
    )
    .bind(fixture.actor)
    .execute(&fixture.pool)
    .await?;
    let response =
        browser_response(&reads, &fixture.cookie, "/admin/console/access?lang=pl").await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    fixture.pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&fixture.root, &fixture.schema).await?;
    Ok(())
}
