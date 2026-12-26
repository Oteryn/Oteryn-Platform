#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use store::*;
use time::{Duration, OffsetDateTime};
use tower::ServiceExt;

#[tokio::test]
async fn configured_router_preserves_legacy_admin_control_without_delivery_configuration() {
    const CASE: &str = "PORTAL_ADMIN_CONTROL_STARTUP_TEST_CASE";
    const FLAG: &str = "PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED";
    const KEYS: &str = "PORTAL_ADMIN_CONTROL_KEY_REGISTRY_JSON";
    const PEERS: &str = "PORTAL_ADMIN_CONTROL_EVIDENCE_PEERS_JSON";
    const TEST: &str = "control::control_http::tests::configured_router_preserves_legacy_admin_control_without_delivery_configuration";
    if let Ok(case) = std::env::var(CASE) {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .unwrap();
        let app = configured_router(pool);
        if case == "invalid" {
            assert!(app.unwrap_err().is::<guard::ConfigError>());
            return;
        }
        let app = app.unwrap();
        let hello = post(app.clone(), "hello", json!({}), true).await;
        assert_eq!(hello.status(), StatusCode::BAD_REQUEST);
        for endpoint in ["delivery-dispositions", "delivery-evidence"] {
            let response = post(app.clone(), endpoint, json!({}), true).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(
                to_bytes(response.into_body(), 1024).await.unwrap(),
                r#"{"error":{"code":"ADM_CONTROL_MISSING","retryable":false}}"#
            );
        }
        return;
    }

    let (key, _) = result_key();
    let agents = json!([{
        "cn": "oteryn-admin-agent/agent-a",
        "identity": {"san": "urn:test:agent-a"},
        "allowed_worlds": [],
        "allowed_nodes": [],
        "result_key": {
            "public_key": URL_SAFE_NO_PAD.encode(key.to_bytes()),
            "not_before": 0,
            "not_after": i64::MAX,
        },
    }]);
    for (flag, keys, peers, case) in [
        (None, None, None, "legacy"),
        (Some("true"), None, None, "legacy"),
        (Some("false"), Some("bad"), Some("bad"), "legacy"),
        (Some("true"), Some("[]"), None, "invalid"),
        (Some("true"), None, Some("[]"), "invalid"),
        (Some("true"), Some("bad"), Some("bad"), "invalid"),
    ] {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", TEST])
            .env_clear()
            .env(CASE, case)
            .env("PORTAL_ADMIN_CONTROL_ENABLED", "true")
            .env("PORTAL_ADMIN_CONTROL_AGENTS_JSON", agents.to_string());
        for (name, value) in [(FLAG, flag), (KEYS, keys), (PEERS, peers)] {
            if let Some(value) = value {
                child.env(name, value);
            }
        }
        let output = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "flag={flag:?}, keys={keys:?}, peers={peers:?}\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

pub(in crate::control) struct Database {
    pub(in crate::control) pool: PgPool,
    root: PgPool,
    schema: String,
}
impl Database {
    pub(in crate::control) async fn open() -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("skipping admin-control PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let root = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        let schema = format!("adm_p1a_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await
            .unwrap();
        let search_path = format!("SET search_path TO {schema}");
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .after_connect(move |connection, _| {
                let query = search_path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(query))
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        oteryn_db::migrate(&pool).await.unwrap();
        Some(Self { pool, root, schema })
    }
    fn store(&self) -> Store {
        Store::new(self.pool.clone(), Config { enabled: true })
    }
    pub(in crate::control) async fn close(self) {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema)
            .await
            .unwrap();
        self.root.close().await;
    }
}
fn request() -> NewRequest {
    request_for("admin.policy.get", Kind::Query)
}
/// A signed request for a catalogued operation; queries reuse the request id.
fn request_for(operation: &str, kind: Kind) -> NewRequest {
    request_for_target(operation, kind, None)
}

fn request_for_target(operation: &str, kind: Kind, world: Option<String>) -> NewRequest {
    let now = OffsetDateTime::now_utc();
    let request_id = Uuid::now_v7();
    let mut input = NewRequest {
        request_id,
        admin_operation_id: if kind == Kind::Query {
            request_id
        } else {
            Uuid::now_v7()
        },
        operation: operation.into(),
        operation_version: 1,
        kind,
        target: match operation {
            "node.get" => Target {
                node_id: Some("node-a".into()),
                ..Target::default()
            },
            _ if catalog::GLOBAL_READS.contains(&operation) => Target::default(),
            _ => Target {
                world_id: world.or_else(|| Some("world-a".into())),
                ..Target::default()
            },
        },
        params: json!({}),
        params_digest: vec![2; 32],
        dry_run: false,
        risk_class: RiskClass::R2,
        actor: Uuid::now_v7(),
        reason: json!({"code":"TEST","text":"Test save","ticket_ref":null}),
        approvals: vec![],
        issued_at: now - Duration::seconds(1),
        expires_at: now + Duration::minutes(4),
        nonce: vec![3; 16],
        signer_key_id: "platform-admin-signer-1".into(),
        canonical_envelope: b"{}".to_vec(),
        signature: vec![4; 64],
    };
    let mut envelope: signer::RequestEnvelope = serde_json::from_value(json!({
        "contract":"oteryn.admin-control.v1", "request_id":input.request_id,
        "admin_operation_id":input.admin_operation_id,"operation":input.operation,
        "operation_version":1,"kind":input.kind.as_str(),"target":input.target,
        "params":{},"dry_run":false,"actor":{"admin_id":input.actor.to_string(),
        "roles":["game_operator"],"permission":"game.world.ops","mfa_at":"2026-11-05T18:00:00Z",
        "step_up_at":null,"ip_hash":"test","session_ref":"test"},"reason":input.reason,
        "approvals":[],"risk_class":"R2","issued_at":input.issued_at.format(&time::format_description::well_known::Rfc3339).unwrap(),
        "expires_at":input.expires_at.format(&time::format_description::well_known::Rfc3339).unwrap(),
        "nonce":URL_SAFE_NO_PAD.encode(&input.nonce),"signer_key_id":"platform-admin-signer-1","signature":""
    })).unwrap();
    let mut keys = signer::KeyRing::new(true);
    keys.add(
        signer::AdminKey::new(
            "platform-admin-signer-1".into(),
            ed25519_dalek::SigningKey::from_bytes(&[7; 32]),
            signer::Validity {
                not_before: 0,
                not_after: i64::MAX,
            },
        )
        .unwrap(),
    )
    .unwrap();
    keys.sign(
        &mut envelope,
        "platform-admin-signer-1",
        now.unix_timestamp(),
    )
    .unwrap();
    input.canonical_envelope = signer::adm_x1_signing_bytes(&envelope).unwrap();
    input.signature = URL_SAFE_NO_PAD.decode(&envelope.signature).unwrap();
    input.params_digest = signer::params_digest(&envelope.params).unwrap().to_vec();
    input
}

fn app(pool: PgPool, enabled: bool) -> Router {
    app_with_scope(pool, enabled, vec!["world-a".into()], vec![])
}

fn app_with_scope(
    pool: PgPool,
    enabled: bool,
    allowed_worlds: Vec<String>,
    allowed_nodes: Vec<String>,
) -> Router {
    app_with_scope_and_key(
        pool,
        enabled,
        allowed_worlds,
        allowed_nodes,
        Some(result_key()),
    )
}

pub(in crate::control) fn result_key() -> (ed25519_dalek::VerifyingKey, signer::Validity) {
    (
        ed25519_dalek::SigningKey::from_bytes(&[9; 32]).verifying_key(),
        signer::Validity {
            not_before: 0,
            not_after: i64::MAX,
        },
    )
}
fn app_with_key(
    pool: PgPool,
    enabled: bool,
    result_key: Option<(ed25519_dalek::VerifyingKey, signer::Validity)>,
) -> Router {
    app_with_scope_and_key(pool, enabled, vec!["world-a".into()], vec![], result_key)
}

fn app_with_scope_and_key(
    pool: PgPool,
    enabled: bool,
    allowed_worlds: Vec<String>,
    allowed_nodes: Vec<String>,
    result_key: Option<(ed25519_dalek::VerifyingKey, signer::Validity)>,
) -> Router {
    router(
        pool,
        enabled,
        vec![AgentBinding {
            allowed_worlds,
            allowed_nodes,
            agent_id: "agent-a".into(),
            identity: Identity::san("urn:test:agent-a").unwrap(),
            result_key,
        }],
    )
    .unwrap()
}
pub(in crate::control) async fn post(
    app: Router,
    path: &str,
    value: Value,
    identity: bool,
) -> Response {
    post_dispatch(app, path, value, identity, None).await
}

pub(in crate::control) async fn post_dispatch(
    app: Router,
    path: &str,
    value: Value,
    identity: bool,
    extra_header: Option<(&str, &str)>,
) -> Response {
    let mut request = Request::post(format!("/internal/v1/admin-control/{path}"))
        .header("content-type", "application/json")
        .body(Body::from(value.to_string()))
        .unwrap();
    if let Some((name, value)) = extra_header {
        request.headers_mut().insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    request
        .extensions_mut()
        .insert(VerifiedAgent::from_verified_certificate_cn("oteryn-admin-agent/agent-a").unwrap());
    request
        .extensions_mut()
        .insert(guard::VerifiedClient::from_verified_tls13_http11(
            Identity::san(if identity {
                "urn:test:agent-a"
            } else {
                "urn:test:unlisted"
            })
            .unwrap(),
        ));
    app.oneshot(request).await.unwrap()
}
/// Game agent hello framing, transcribed from Oteryn-Game
/// `crates/admin/agent/src/channel.rs` L120-129 at
/// 3d4ea6ed913359c2e5aafb7ab6b890a894ff32fa (framing ratified 2026-11-19).
pub(in crate::control) fn game_hello(epoch: i64, operations: Value) -> Value {
    json!({"agent_id":"agent-a","build_revision":"test-build","catalog_digest":URL_SAFE_NO_PAD.encode([1;32]),"operations":operations,"worlds":["world-a"],"nodes":[],"owner_epoch":epoch,"clock":"2026-11-05T23:00:00Z"})
}
fn hello_body(epoch: i64) -> Value {
    game_hello(
        epoch,
        json!([{"operation":"staff.warning","version":1},{"operation":"admin.policy.get","version":1}]),
    )
}
/// Game poll framing (`channel.rs` L329 at the same commit).
pub(in crate::control) fn game_poll(epoch: i64, wait_seconds: u8) -> Value {
    json!({"agent_id":"agent-a","owner_epoch":epoch,"wait_seconds":wait_seconds,"limit":32})
}
/// Game heartbeat framing (`channel.rs` L131 and L322 at the same commit).
fn game_heartbeat(epoch: i64) -> Value {
    json!({"agent_id":"agent-a","owner_epoch":epoch,"clock":"2026-11-05T23:00:10Z"})
}
/// A bare result envelope in Game's `Response` shape, signed by the configured agent key.
fn signed_result(r: &NewRequest, status: &str, result: Value, error: Value) -> Value {
    signed_result_for(r.request_id, r.admin_operation_id, status, result, error)
}

fn signed_result_for(
    request_id: Uuid,
    admin_operation_id: Uuid,
    status: &str,
    result: Value,
    error: Value,
) -> Value {
    let active = matches!(status, "accepted" | "in_progress");
    let completed_at = (!active).then(|| {
        OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    });
    let progress = (status == "in_progress").then(|| json!({"step":1,"of":2,"text":"Working"}));
    sign_envelope(
        json!({"request_id":request_id,"admin_operation_id":admin_operation_id,"status":status,"error":error,"result":result,"dry_run_preview":null,"game_ledger_id":"ledger-a","audit_event_ids":[],"effective_revision":null,"progress":progress,"completed_at":completed_at,"agent_id":"agent-a","agent_build":"test-build","signature":""}),
    )
}

pub(in crate::control) fn sign_envelope(mut envelope: Value) -> Value {
    use ed25519_dalek::Signer;
    let parsed: signer::ResultEnvelope = serde_json::from_value(envelope.clone()).unwrap();
    envelope["signature"] = json!(
        URL_SAFE_NO_PAD.encode(
            ed25519_dalek::SigningKey::from_bytes(&[9; 32])
                .sign(&signer::adm_x1_signing_bytes(&parsed).unwrap())
                .to_bytes()
        )
    );
    envelope
}
async fn json_body(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 2 * MIB).await.unwrap()).unwrap()
}
#[tokio::test]
async fn transport_refusals_and_closed_input() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .unwrap();
    assert_eq!(
        post(app(pool.clone(), false), "hello", hello_body(1), true)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(app(pool.clone(), true), "hello", hello_body(1), false)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let mut unknown = hello_body(1);
    unknown["unexpected"] = json!(true);
    assert_eq!(
        post(app(pool.clone(), true), "hello", unknown, true)
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post(
            app(pool.clone(), true),
            "channel",
            json!({"agent_id":"agent-a","owner_epoch":1,"wait_seconds":26}),
            true
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    let mut wrong_agent = hello_body(1);
    wrong_agent["agent_id"] = json!("agent-b");
    assert_eq!(
        post(app(pool.clone(), true), "hello", wrong_agent, true)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(post(app(pool.clone(),true),"stream",json!({"agent_id":"agent-a","owner_epoch":1,"request_id":Uuid::now_v7(),"chunks":vec![json!({"index":0,"data":""});65]}),true).await.status(),StatusCode::PAYLOAD_TOO_LARGE);
    let chunk = json!({"agent_id":"agent-a","owner_epoch":1,"request_id":Uuid::now_v7(),"chunks":[{"index":0,"data":URL_SAFE_NO_PAD.encode(vec![0;MIB+1])}]});
    assert_eq!(
        post(app(pool, true), "stream", chunk, true).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
}
#[test]
fn binding_requires_both_scope_arrays() {
    let mut binding =
        json!({"cn":"oteryn-admin-agent/agent-a","identity":{"san":"agent-a.internal"}});
    assert!(serde_json::from_value::<ConfiguredAgent>(binding.clone()).is_err());
    binding["allowed_worlds"] = json!(["world-a"]);
    assert!(serde_json::from_value::<ConfiguredAgent>(binding.clone()).is_err());
    binding["allowed_nodes"] = json!([]);
    assert!(serde_json::from_value::<ConfiguredAgent>(binding).is_ok());
}

#[tokio::test]
async fn hello_refuses_out_of_scope_claims() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.unwrap();
    let app = app(db.pool.clone(), true);
    for field in ["worlds", "nodes"] {
        let mut body = hello_body(9);
        body[field] = json!(["outside"]);
        assert_eq!(
            post(app.clone(), "hello", body, true).await.status(),
            StatusCode::FORBIDDEN
        );
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_control_agents")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    db.close().await;
}

#[tokio::test]
async fn postgres_hello_channel_results_and_snapshots() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let app = app(db.pool.clone(), true);
    assert_eq!(
        post(app.clone(), "hello", hello_body(2), true)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        post(app.clone(), "hello", hello_body(1), true)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let r = request();
    db.store().enqueue(&r).await.unwrap();
    let response = post(app.clone(), "channel", game_poll(2, 0), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let value = json_body(response).await;
    assert_eq!(value.as_array().unwrap().len(), 1);
    let signed: signer::RequestEnvelope = serde_json::from_value(value[0].clone()).unwrap();
    assert_eq!(
        signer::adm_x1_signing_bytes(&signed).unwrap(),
        r.canonical_envelope
    );
    assert_eq!(value[0]["signature"], URL_SAFE_NO_PAD.encode(&r.signature));
    for status in ["accepted", "in_progress", "succeeded"] {
        let payload = if status == "succeeded" {
            json!({"operations":[]})
        } else {
            Value::Null
        };
        let result = signed_result(&r, status, payload, Value::Null);
        for _ in 0..2 {
            assert_eq!(
                post(app.clone(), "results", result.clone(), true)
                    .await
                    .status(),
                StatusCode::OK
            );
        }
    }
    assert_eq!(db.store().results(r.request_id, 32).await.unwrap().len(), 3);
    assert_eq!(
        db.store().get(r.request_id).await.unwrap().unwrap().status,
        Status::Succeeded
    );
    let mut snapshot = game_heartbeat(2);
    snapshot["health"] = json!({"healthy":true});
    assert_eq!(
        post(app.clone(), "heartbeat", snapshot, true)
            .await
            .status(),
        StatusCode::OK
    );
    let rollup =
        json!({"agent_id":"agent-a","owner_epoch":2,"key":"online","payload":{"healthy":true}});
    assert_eq!(
        post(app.clone(), "rollups", rollup, true).await.status(),
        StatusCode::OK
    );
    let chunk = json!({"agent_id":"agent-a","owner_epoch":2,"request_id":r.request_id,"chunks":[{"index":0,"data":URL_SAFE_NO_PAD.encode(b"test")}]});
    for _ in 0..2 {
        assert_eq!(
            post(app.clone(), "stream", chunk.clone(), true)
                .await
                .status(),
            StatusCode::OK
        );
    }
    let mut conflict = chunk;
    conflict["chunks"][0]["data"] = json!(URL_SAFE_NO_PAD.encode(b"other"));
    assert_eq!(
        post(app.clone(), "stream", conflict, true).await.status(),
        StatusCode::CONFLICT
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM analytics_cache")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    sqlx::query("INSERT INTO analytics_cache(agent_id,cache_key,owner_epoch,payload) SELECT 'agent-a',n::text,2,'{}' FROM generate_series(1,256) n")
        .execute(&db.pool).await.unwrap();
    assert_eq!(
        post(
            app,
            "rollups",
            json!({"agent_id":"agent-a","owner_epoch":2,"key":"recent","payload":{}}),
            true
        )
        .await
        .status(),
        StatusCode::OK
    );
    let keys: i64 =
        sqlx::query_scalar("SELECT count(*) FROM analytics_cache WHERE agent_id='agent-a'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(keys, 256);
    db.close().await;
}
#[tokio::test]
async fn postgres_expired_request_never_delivered() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let app = app(db.pool.clone(), true);
    assert_eq!(
        post(app.clone(), "hello", hello_body(1), true)
            .await
            .status(),
        StatusCode::OK
    );
    let mut r = request();
    r.issued_at = OffsetDateTime::now_utc() - Duration::minutes(2);
    r.expires_at = OffsetDateTime::now_utc() - Duration::minutes(1);
    db.store().enqueue(&r).await.unwrap();
    let response = post(
        app,
        "channel",
        json!({"agent_id":"agent-a","owner_epoch":1}),
        true,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(json_body(response).await.as_array().unwrap().is_empty());
    assert!(
        db.store()
            .get(r.request_id)
            .await
            .unwrap()
            .unwrap()
            .delivered_at
            .is_none()
    );
    db.close().await;
}

#[tokio::test]
async fn configured_result_key_refuses_tampering_before_storage() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
    let routes = router(
        pool,
        true,
        vec![AgentBinding {
            allowed_worlds: vec!["world-a".into()],
            allowed_nodes: vec![],
            agent_id: "agent-a".into(),
            identity: Identity::san("urn:test:agent-a").unwrap(),
            result_key: Some((
                key.verifying_key(),
                signer::Validity {
                    not_before: 0,
                    not_after: i64::MAX,
                },
            )),
        }],
    )
    .unwrap();
    let mut envelope:signer::ResultEnvelope=serde_json::from_value(json!({"request_id":Uuid::now_v7(),"admin_operation_id":Uuid::now_v7(),"status":"succeeded","error":null,"result":{},"dry_run_preview":null,"game_ledger_id":null,"audit_event_ids":[],"effective_revision":null,"progress":null,"completed_at":null,"agent_id":"agent-a","agent_build":"test-build","signature":""})).unwrap();
    use ed25519_dalek::Signer;
    envelope.signature = URL_SAFE_NO_PAD.encode(
        key.sign(&signer::adm_x1_signing_bytes(&envelope).unwrap())
            .to_bytes(),
    );
    signer::verify_result(
        &envelope,
        &key.verifying_key(),
        signer::Validity {
            not_before: 0,
            not_after: i64::MAX,
        },
        OffsetDateTime::now_utc().unix_timestamp(),
    )
    .unwrap();
    envelope.agent_build = "tampered".into();
    let response = post(routes, "results", json!(envelope), true).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), MIB).await.unwrap()).unwrap();
    assert_eq!(value["error"]["code"], "ADM_BAD_SIGNATURE");
}

#[test]
fn agent_identity_requires_flag_exact_cn_and_bound_san() {
    let bindings = [
        AgentBinding {
            allowed_worlds: vec!["world-a".into()],
            allowed_nodes: vec![],
            agent_id: "agent-a".into(),
            identity: Identity::san("agent-a.oteryn.internal").unwrap(),
            result_key: None,
        },
        AgentBinding {
            allowed_worlds: vec!["world-a".into()],
            allowed_nodes: vec![],
            agent_id: "agent-spki".into(),
            identity: Identity::spki_sha256([7; 32]),
            result_key: None,
        },
    ];
    let san = Identity::san("agent-a.oteryn.internal").unwrap();
    assert!(AgentIdentities::new(false, &bindings).is_none());
    let agents = AgentIdentities::new(true, &bindings).unwrap();
    let agent = agents.verify("oteryn-admin-agent/agent-a", &san).unwrap();
    assert_eq!(agent.agent_id(), "agent-a");
    // The CN selects an entry; another verified identity never satisfies it.
    let other = Identity::san("agent-b.oteryn.internal").unwrap();
    assert!(
        agents
            .verify("oteryn-admin-agent/agent-a", &other)
            .is_none()
    );
    assert!(agents.verify("oteryn-admin-agent/agent-b", &san).is_none());
    for cn in [
        "agent-a",
        "oteryn-admin-agent/",
        "oteryn-admin-agent/agent a",
        "Oteryn-Admin-Agent/agent-a",
        " oteryn-admin-agent/agent-a",
        "oteryn-admin-agent/agent-a/x",
    ] {
        assert!(agents.verify(cn, &san).is_none(), "{cn}");
    }
    // An SPKI-bound agent is not matched by a SAN identity.
    assert!(
        agents
            .verify("oteryn-admin-agent/agent-spki", &san)
            .is_none()
    );
    assert!(
        agents
            .verify(
                "oteryn-admin-agent/agent-spki",
                &Identity::spki_sha256([7; 32])
            )
            .is_some()
    );
    // Duplicate agent ids are ambiguous.
    let duplicate =
        AgentIdentities::new(true, &[bindings[0].clone(), bindings[0].clone()]).unwrap();
    assert!(
        duplicate
            .verify("oteryn-admin-agent/agent-a", &san)
            .is_none()
    );
}

async fn wait_for_ownership_lock(db: &Database, blocker_pid: i32) {
    // PostgreSQL's wait graph provides a barrier while the blocker is held.
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE application_name=$1 AND $2=ANY(pg_blocking_pids(pid)))",
            )
            .bind(&db.schema)
            .bind(blocker_pid)
            .fetch_one(&db.root)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn postgres_hello_and_rollups_wait_for_control_before_http_ownership() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let version: String = sqlx::query_scalar("SHOW server_version")
        .fetch_one(&db.root)
        .await
        .unwrap();
    assert!(
        version.starts_with("18."),
        "PostgreSQL 18 required: {version}"
    );
    let url = std::env::var("PORTAL_TEST_DATABASE_URL").unwrap();
    let schema = db.schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .after_connect(move |connection, _| {
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false),set_config('application_name',$1,false)")
                    .bind(schema).execute(connection).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    let mut blocker = db.pool.begin().await.unwrap();
    store::ownership_lock(&mut blocker, false).await.unwrap();
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let router = app(pool.clone(), true);
    let hello_app = router.clone();
    let hello =
        tokio::spawn(async move { post(hello_app, "hello", hello_body(1), true).await.status() });
    wait_for_ownership_lock(&db, blocker_pid).await;
    let second_app = router.clone();
    let second = tokio::spawn(async move {
        post(second_app, "hello", hello_body(1), true)
            .await
            .status()
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE application_name=$1 AND wait_event='advisory'")
                .bind(&db.schema).fetch_one(&db.root).await.unwrap();
            if waiting == 2 { break; }
            tokio::task::yield_now().await;
        }
    }).await.expect("both handlers must reach PostgreSQL independently");
    let http_available: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock_shared(hashtextextended('admin-control-http',0))",
    )
    .fetch_one(&mut *blocker)
    .await
    .unwrap();
    blocker.rollback().await.unwrap();
    let status = hello.await.unwrap();
    assert_eq!(second.await.unwrap(), StatusCode::OK);
    assert!(
        http_available,
        "hello acquired HTTP ownership while waiting for control ownership"
    );
    assert_eq!(status, StatusCode::OK);

    sqlx::query("UPDATE admin_control_agents SET last_seen_at='-infinity'")
        .execute(&db.pool)
        .await
        .unwrap();
    let mut retry = db.pool.begin().await.unwrap();
    store::ownership_lock(&mut retry, true).await.unwrap();
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *retry)
        .await
        .unwrap();
    let rollup =
        json!({"agent_id":"agent-a","owner_epoch":1,"key":"online","payload":{"healthy":true}});
    let publish = tokio::spawn(async move { post(router, "rollups", rollup, true).await.status() });
    wait_for_ownership_lock(&db, blocker_pid).await;
    let still_stale: bool = sqlx::query_scalar(
        "SELECT last_seen_at='-infinity' FROM admin_control_agents WHERE agent_id='agent-a'",
    )
    .fetch_one(&mut *retry)
    .await
    .unwrap();
    let http_available: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtextextended('admin-control-http',0))",
    )
    .fetch_one(&mut *retry)
    .await
    .unwrap();
    retry.commit().await.unwrap();
    assert!(still_stale);
    assert!(
        http_available,
        "rollups acquired HTTP ownership while waiting for control ownership"
    );
    assert_eq!(publish.await.unwrap(), StatusCode::OK);
    let now_live: bool = sqlx::query_scalar(
        "SELECT last_seen_at > clock_timestamp() - interval '1 minute' FROM admin_control_agents WHERE agent_id='agent-a'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(now_live);
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn postgres_hello_uses_one_connection_under_ingress_contention() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let url = std::env::var("PORTAL_TEST_DATABASE_URL").unwrap();
    let schema = db.schema.clone();
    let pool = PgPoolOptions::new().max_connections(2)
        .acquire_timeout(std::time::Duration::from_secs(2))
        .after_connect(move |c, _| { let schema = schema.clone(); Box::pin(async move {
            sqlx::query("SELECT set_config('search_path',$1,false),set_config('application_name',$1,false)").bind(schema).execute(c).await?; Ok(())
        }) }).connect(&url).await.unwrap();
    let app = app(pool.clone(), true);
    // Pause hello's conflict read after ingress is exclusively locked.
    let mut blocker = db.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE admin_control_agents IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let hello_app = app.clone();
    let hello =
        tokio::spawn(async move { post(hello_app, "hello", hello_body(2), true).await.status() });
    wait_control_lock(&db, "SELECT EXISTS(SELECT 1 FROM admin_control_agents%").await;
    let channel = tokio::spawn(async move {
        post(
            app,
            "channel",
            json!({"agent_id":"agent-a","owner_epoch":2,"wait_seconds":0}),
            true,
        )
        .await
        .status()
    });
    wait_control_lock(
        &db,
        "SELECT pg_advisory_xact_lock_shared(hashtextextended('admin-control-http'%",
    )
    .await;
    blocker.commit().await.unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), hello)
            .await
            .unwrap()
            .unwrap(),
        StatusCode::OK
    );
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), channel)
            .await
            .unwrap()
            .unwrap(),
        StatusCode::OK
    );
    pool.close().await;
    db.close().await;
    eprintln!(
        "postgres_hello_uses_one_connection_under_ingress_contention duration={:?}",
        started.elapsed()
    );
}
async fn wait_control_lock(db: &Database, query: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE application_name=$1 AND wait_event_type='Lock' AND query LIKE $2)")
                .bind(&db.schema).bind(query).fetch_one(&db.root).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.unwrap();
}

#[tokio::test]
async fn postgres_result_uses_one_connection_under_stream_contention() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let url = std::env::var("PORTAL_TEST_DATABASE_URL").unwrap();
    let schema = db.schema.clone();
    let pool=PgPoolOptions::new().max_connections(2).acquire_timeout(std::time::Duration::from_secs(2))
        .after_connect(move |c,_| {let schema=schema.clone();Box::pin(async move {
            sqlx::query("SELECT set_config('search_path',$1,false),set_config('application_name',$1,false)").bind(schema).execute(c).await?;Ok(())
        })}).connect(&url).await.unwrap();
    let app = app(pool.clone(), true);
    assert_eq!(
        post(app.clone(), "hello", hello_body(2), true)
            .await
            .status(),
        StatusCode::OK
    );
    let r = request();
    db.store().enqueue(&r).await.unwrap();
    assert_eq!(
        post(
            app.clone(),
            "channel",
            json!({"agent_id":"agent-a","owner_epoch":2,"wait_seconds":0}),
            true
        )
        .await
        .status(),
        StatusCode::OK
    );
    let result = signed_result(&r, "accepted", Value::Null, Value::Null);
    let mut blocker = db.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE admin_control_results IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let result_app = app.clone();
    let result =
        tokio::spawn(async move { post(result_app, "results", result, true).await.status() });
    wait_control_lock(&db, "SELECT EXISTS(SELECT 1 FROM admin_control_results%").await;
    let stream = tokio::spawn(async move {
        post(app,"stream",json!({"agent_id":"agent-a","owner_epoch":2,"request_id":r.request_id,"chunks":[{"index":0,"data":URL_SAFE_NO_PAD.encode(b"test") }]}),true).await.status()
    });
    wait_control_lock(
        &db,
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 17))",
    )
    .await;
    blocker.commit().await.unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), result)
            .await
            .unwrap()
            .unwrap(),
        StatusCode::OK
    );
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), stream)
            .await
            .unwrap()
            .unwrap(),
        StatusCode::OK
    );
    pool.close().await;
    db.close().await;
    eprintln!(
        "postgres_result_uses_one_connection_under_stream_contention duration={:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn game_wire_bad_input_is_refused_before_storage() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .unwrap();
    let refused = |path: &'static str, body: Value| {
        let app = app(pool.clone(), true);
        async move { post(app, path, body, true).await }
    };
    // The agent never supplies an operation kind; the trusted catalogue does.
    let with_kind = game_hello(
        1,
        json!([{"operation":"admin.policy.get","version":1,"kind":"query"}]),
    );
    assert_eq!(
        refused("hello", with_kind).await.status(),
        StatusCode::BAD_REQUEST
    );
    let legacy = json!({"agent_id":"agent-a","build":"test-build","catalog_digest":URL_SAFE_NO_PAD.encode([1;32]),"advertised_operations":[{"operation":"admin.policy.get","operation_version":1,"kind":"query"}],"served_worlds":["world-a"],"served_nodes":[],"owner_epoch":1,"clock":"2026-11-05T23:00:00Z"});
    assert_eq!(
        refused("hello", legacy).await.status(),
        StatusCode::BAD_REQUEST
    );
    for operations in [
        json!([{"operation":"unknown.operation","version":1}]),
        json!([{"operation":"admin.agent.list","version":1}]),
        json!([{"operation":"analytics.catalog","version":1}]),
        json!([{"operation":"admin.policy.get","version":2}]),
        json!([{"operation":"staff.warning","version":0}]),
    ] {
        let response = refused("hello", game_hello(1, operations)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            json_body(response).await["error"]["code"],
            "ADM_UNKNOWN_OPERATION"
        );
    }
    for limit in [0, 33] {
        let mut poll = game_poll(1, 0);
        poll["limit"] = json!(limit);
        assert_eq!(
            refused("channel", poll).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        refused("channel", game_poll(1, 26)).await.status(),
        StatusCode::BAD_REQUEST
    );
    let mut clock = game_heartbeat(1);
    clock["clock"] = json!("not-a-clock");
    assert_eq!(
        refused("heartbeat", clock).await.status(),
        StatusCode::BAD_REQUEST
    );
    let mut missing = game_heartbeat(1);
    missing.as_object_mut().unwrap().remove("clock");
    assert_eq!(
        refused("heartbeat", missing).await.status(),
        StatusCode::BAD_REQUEST
    );
    let mut legacy = game_heartbeat(1);
    legacy["payload"] = json!({"healthy":true});
    assert_eq!(
        refused("heartbeat", legacy).await.status(),
        StatusCode::BAD_REQUEST
    );
    let mut scalar = game_heartbeat(1);
    scalar["health"] = json!(true);
    assert_eq!(
        refused("heartbeat", scalar).await.status(),
        StatusCode::BAD_REQUEST
    );
    let mut wrong = game_heartbeat(1);
    wrong["agent_id"] = json!("agent-b");
    assert_eq!(
        refused("heartbeat", wrong).await.status(),
        StatusCode::FORBIDDEN
    );
    // The former wrapped result framing is no longer accepted.
    let r = request();
    let wrapped =
        json!({"owner_epoch":1,"envelope":signed_result(&r, "succeeded", json!({}), Value::Null)});
    assert_eq!(
        refused("results", wrapped).await.status(),
        StatusCode::BAD_REQUEST
    );
    let mut other = signed_result(&r, "succeeded", json!({}), Value::Null);
    other["agent_id"] = json!("agent-b");
    assert_eq!(
        refused("results", other).await.status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn postgres_game_hello_registers_catalogue_kinds() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let app = app(db.pool.clone(), true);
    let unknown = game_hello(
        2,
        json!([{"operation":"admin.policy.get","version":1},{"operation":"unknown.operation","version":1}]),
    );
    assert_eq!(
        post(app.clone(), "hello", unknown, true).await.status(),
        StatusCode::BAD_REQUEST
    );
    let count = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM admin_control_agents")
            .fetch_one(&db.pool)
            .await
            .unwrap()
    };
    assert_eq!(count().await, 0);
    let operations: Vec<_> = catalog::GAME_OPERATIONS
        .iter()
        .filter(|op| op.phase == 2)
        .map(|op| json!({"operation":op.name,"version":1}))
        .collect();
    assert!(!operations.is_empty());
    let response = post(app.clone(), "hello", game_hello(2, json!(operations)), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let advertised: Value = sqlx::query_scalar(
        "SELECT advertised_operations FROM admin_control_agents WHERE agent_id='agent-a'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(advertised, json!([]));
    let unadvertised = request_for("db.status", Kind::Query);
    db.store().enqueue(&unadvertised).await.unwrap();
    let response = post(app.clone(), "channel", game_poll(2, 0), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await, json!([]));

    let mut operations = operations;
    operations.extend(
        catalog::REGISTERED_READS
            .iter()
            .map(|operation| json!({"operation":operation,"version":1})),
    );
    let response = post(app.clone(), "hello", game_hello(2, json!(operations)), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await, json!({"status":"registered"}));
    let row = sqlx::query("SELECT build,catalog_digest,advertised_operations,served_worlds,served_nodes,owner_epoch FROM admin_control_agents WHERE agent_id='agent-a'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    use sqlx::Row;
    assert_eq!(row.get::<String, _>("build"), "test-build");
    assert_eq!(row.get::<Vec<u8>, _>("catalog_digest"), vec![1; 32]);
    assert_eq!(row.get::<i64, _>("owner_epoch"), 2);
    assert_eq!(
        row.get::<Vec<String>, _>("served_worlds"),
        vec!["world-a".to_owned()]
    );
    assert!(row.get::<Vec<String>, _>("served_nodes").is_empty());
    assert_eq!(
        row.get::<Value, _>("advertised_operations"),
        json!(
            catalog::REGISTERED_READS
                .iter()
                .map(|operation| {
                    json!({"operation":operation,"operation_version":1,"kind":"query"})
                })
                .collect::<Vec<_>>()
        )
    );
    let mut outside = game_hello(3, json!([{"operation":"admin.policy.get","version":1}]));
    outside["worlds"] = json!(["outside"]);
    assert_eq!(
        post(app, "hello", outside, true).await.status(),
        StatusCode::FORBIDDEN
    );
    let epoch: i64 = sqlx::query_scalar("SELECT owner_epoch FROM admin_control_agents")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(epoch, 2);
    assert_eq!(count().await, 1);
    db.close().await;
}

#[tokio::test]
async fn postgres_agent_channel_follows_configured_scope() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let world_router = app(db.pool.clone(), true);
    let node_router = app_with_scope(db.pool.clone(), true, vec![], vec!["node-a".into()]);
    let advertised = json!([{"operation":"ops.overview.get","version":1},{"operation":"db.status","version":1},{"operation":"db.migrations.list","version":1}]);
    let mut node_hello = game_hello(1, advertised.clone());
    node_hello["nodes"] = json!(["node-a"]);
    node_hello["operations"]
        .as_array_mut()
        .unwrap()
        .push(json!({"operation":"node.get","version":1}));
    assert_eq!(
        post(node_router.clone(), "hello", node_hello.clone(), true)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            world_router.clone(),
            "hello",
            game_hello(1, advertised),
            true
        )
        .await
        .status(),
        StatusCode::OK
    );

    let delivered = request_for("ops.overview.get", Kind::Query);
    db.store().enqueue(&delivered).await.unwrap();
    let response = post(world_router, "channel", game_poll(1, 0), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await[0]["request_id"],
        json!(delivered.request_id)
    );

    let queued = request_for("ops.overview.get", Kind::Query);
    db.store().enqueue(&queued).await.unwrap();
    assert_eq!(
        post(node_router.clone(), "channel", game_poll(1, 0), true)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let result = signed_result(
        &delivered,
        "succeeded",
        json!({"operations":[]}),
        Value::Null,
    );
    assert_eq!(
        post(node_router.clone(), "results", result, true)
            .await
            .status(),
        StatusCode::CONFLICT
    );

    node_hello["owner_epoch"] = json!(2);
    node_hello["worlds"] = json!([]);
    assert_eq!(
        post(node_router.clone(), "hello", node_hello, true)
            .await
            .status(),
        StatusCode::OK
    );
    let response = post(node_router, "channel", game_poll(2, 0), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await, json!([]));
    let status: String =
        sqlx::query_scalar("SELECT status FROM admin_control_requests WHERE request_id=$1")
            .bind(queued.request_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(status, "queued");
    let node = request_for("node.get", Kind::Query);
    db.store().enqueue(&node).await.unwrap();
    let response = post(
        app_with_scope(db.pool.clone(), true, vec![], vec!["node-a".into()]),
        "channel",
        game_poll(2, 0),
        true,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let batch = json_body(response).await;
    assert_eq!(batch.as_array().unwrap().len(), 1);
    assert_eq!(batch[0]["request_id"], json!(node.request_id));
    let global_app = app_with_scope(db.pool.clone(), true, vec![], vec![]);
    let mut global_hello = game_hello(
        3,
        json!([{"operation":"db.status","version":1},{"operation":"db.migrations.list","version":1},{"operation":"ops.overview.get","version":1}]),
    );
    global_hello["worlds"] = json!([]);
    assert_eq!(
        post(global_app.clone(), "hello", global_hello, true)
            .await
            .status(),
        StatusCode::OK
    );
    for operation in ["db.status", "db.migrations.list"] {
        let input = request_for(operation, Kind::Query);
        let mut scoped = input.clone();
        scoped.target.world_id = Some("world-a".into());
        assert!(matches!(
            db.store().enqueue(&scoped).await,
            Err(Error::InvalidInput)
        ));
        db.store().enqueue(&input).await.unwrap();
    }
    let response = post(global_app, "channel", game_poll(3, 0), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let batch: Vec<signer::RequestEnvelope> =
        serde_json::from_value(json_body(response).await).unwrap();
    assert_eq!(batch.len(), 2);
    for envelope in batch {
        assert!(["db.status", "db.migrations.list"].contains(&envelope.operation.as_str()));
        assert!(envelope.target.world_id.is_none() && envelope.target.node_id.is_none());
    }
    db.close().await;
}

async fn last_seen(db: &Database) -> OffsetDateTime {
    sqlx::query_scalar("SELECT last_seen_at FROM admin_control_agents WHERE agent_id='agent-a'")
        .fetch_one(&db.pool)
        .await
        .unwrap()
}
async fn health_rows(db: &Database) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM admin_control_health")
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn postgres_game_poll_result_and_heartbeat() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let app = app(db.pool.clone(), true);
    assert_eq!(
        post(
            app.clone(),
            "hello",
            game_hello(2, json!([{"operation":"admin.policy.get","version":1}])),
            true
        )
        .await
        .status(),
        StatusCode::OK
    );
    let ok = request_for("admin.policy.get", Kind::Query);
    let refused = request_for("admin.policy.get", Kind::Query);
    db.store().enqueue(&ok).await.unwrap();
    db.store().enqueue(&refused).await.unwrap();
    // A smaller limit is honoured.
    let mut single = game_poll(2, 0);
    single["limit"] = json!(1);
    let response = post(app.clone(), "channel", single, true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let first = json_body(response).await;
    assert_eq!(first.as_array().unwrap().len(), 1);
    // A request is ready, so Game's 25-second long poll returns at once.
    let response = post(app.clone(), "channel", game_poll(2, 25), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let rest = json_body(response).await;
    let batch: Vec<&Value> = first
        .as_array()
        .unwrap()
        .iter()
        .chain(rest.as_array().unwrap())
        .collect();
    assert_eq!(batch.len(), 2);
    assert_ne!(batch[0]["request_id"], batch[1]["request_id"]);
    for value in batch {
        let signed: signer::RequestEnvelope = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(signed.operation, "admin.policy.get");
    }
    let result = signed_result(&ok, "succeeded", json!({"operations":[]}), Value::Null);
    for _ in 0..2 {
        let response = post(app.clone(), "results", result.clone(), true).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await, json!({"status":"recorded"}));
    }
    let stored = db.store().results(ok.request_id, 32).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].status, Status::Succeeded);
    assert_eq!(
        db.store().get(ok.request_id).await.unwrap().unwrap().status,
        Status::Succeeded
    );
    // Game's refusal shape: null result, closed error detail.
    let rejection = signed_result(
        &refused,
        "rejected",
        Value::Null,
        json!({"code":"ADM_FORBIDDEN","message":"AdmForbidden","retryable":false}),
    );
    let response = post(app.clone(), "results", rejection, true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        db.store()
            .get(refused.request_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        Status::Rejected
    );
    let mut tampered = signed_result(&ok, "failed", json!({}), Value::Null);
    tampered["agent_build"] = json!("tampered");
    assert_eq!(
        post(app.clone(), "results", tampered, true).await.status(),
        StatusCode::FORBIDDEN
    );
    // Liveness-only heartbeat: advances last_seen_at and writes no health row.
    sqlx::query("UPDATE admin_control_agents SET last_seen_at=clock_timestamp()-interval '20 seconds' WHERE agent_id='agent-a'")
        .execute(&db.pool)
        .await
        .unwrap();
    let before = last_seen(&db).await;
    let response = post(app.clone(), "heartbeat", game_heartbeat(2), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await, json!({"status":"recorded"}));
    assert!(last_seen(&db).await > before + Duration::seconds(10));
    assert_eq!(health_rows(&db).await, 0);
    // A stale epoch is refused before liveness moves.
    sqlx::query("UPDATE admin_control_agents SET last_seen_at=$1 WHERE agent_id='agent-a'")
        .bind(before)
        .execute(&db.pool)
        .await
        .unwrap();
    let response = post(app.clone(), "heartbeat", game_heartbeat(1), true).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        json_body(response).await["error"]["code"],
        "ADM_AGENT_SUPERSEDED"
    );
    assert_eq!(last_seen(&db).await, before);
    // An optional health snapshot is still stored when supplied.
    let mut snapshot = game_heartbeat(2);
    snapshot["health"] = json!({"nodes":[]});
    assert_eq!(
        post(app, "heartbeat", snapshot, true).await.status(),
        StatusCode::OK
    );
    assert_eq!(health_rows(&db).await, 1);
    db.close().await;
}

#[tokio::test]
async fn postgres_result_is_bound_to_its_delivery_epoch() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let app = app(db.pool.clone(), true);
    let hello = game_hello(2, json!([{"operation":"admin.policy.get","version":1}]));
    assert_eq!(
        post(app.clone(), "hello", hello, true).await.status(),
        StatusCode::OK
    );
    let r = request_for("admin.policy.get", Kind::Query);
    db.store().enqueue(&r).await.unwrap();
    let response = post(app.clone(), "channel", game_poll(2, 0), true).await;
    assert_eq!(json_body(response).await.as_array().unwrap().len(), 1);
    let chunk = |epoch, index| {
        json!({
            "agent_id": "agent-a", "owner_epoch": epoch, "request_id": r.request_id,
            "chunks": [{"index": index, "data": URL_SAFE_NO_PAD.encode(b"test")}],
        })
    };
    assert_eq!(
        post(app.clone(), "stream", chunk(2, 0), true)
            .await
            .status(),
        StatusCode::OK
    );
    // The same agent restarts under a newer epoch; the epoch-2 delivery is stale.
    let hello = game_hello(3, json!([{"operation":"admin.policy.get","version":1}]));
    assert_eq!(
        post(app.clone(), "hello", hello, true).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        post(app.clone(), "stream", chunk(3, 1), true)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let result = signed_result(&r, "succeeded", json!({"operations":[]}), Value::Null);
    let response = post(app.clone(), "results", result, true).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        json_body(response).await["error"]["code"],
        "ADM_AGENT_SUPERSEDED"
    );
    assert!(
        db.store()
            .results(r.request_id, 32)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.store().get(r.request_id).await.unwrap().unwrap().status,
        Status::Delivered
    );
    // A request delivered under the current epoch is still accepted.
    let current = request_for("admin.policy.get", Kind::Query);
    db.store().enqueue(&current).await.unwrap();
    let response = post(app.clone(), "channel", game_poll(3, 0), true).await;
    assert_eq!(json_body(response).await.as_array().unwrap().len(), 1);
    let result = signed_result(&current, "succeeded", json!({"operations":[]}), Value::Null);
    assert_eq!(
        post(app.clone(), "results", result, true).await.status(),
        StatusCode::OK
    );
    // A request never delivered has no delivery session to bind to.
    let queued = request_for("admin.policy.get", Kind::Query);
    db.store().enqueue(&queued).await.unwrap();
    let result = signed_result(&queued, "succeeded", json!({"operations":[]}), Value::Null);
    assert_eq!(
        post(app, "results", result, true).await.status(),
        StatusCode::CONFLICT
    );
    assert!(
        db.store()
            .results(queued.request_id, 32)
            .await
            .unwrap()
            .is_empty()
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_adm_results_validate_signed_payload_against_stored_operation() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let app = app(db.pool.clone(), true);
    assert_eq!(
        post(
            app.clone(),
            "hello",
            game_hello(
                1,
                json!([
                    {"operation":"node.list","version":1},
                    {"operation":"ops.overview.get","version":1}
                ])
            ),
            true,
        )
        .await
        .status(),
        StatusCode::OK
    );
    let request = request_for("node.list", Kind::Query);
    db.store().enqueue(&request).await.unwrap();
    let claimed = post(app.clone(), "channel", game_poll(1, 0), true).await;
    assert_eq!(claimed.status(), StatusCode::OK);
    assert_eq!(
        json_body(claimed).await[0]["request_id"],
        request.request_id.to_string()
    );
    let payload = json!({"nodes":[{
        "node_id":"node-test", "host":"node.internal", "build":"test-build",
        "uptime_seconds":12, "worlds":[], "ready":true, "cpu_percent":18.5, "memory_bytes":"1024"
    }]});
    let result = signed_result(&request, "succeeded", payload.clone(), Value::Null);
    assert_eq!(
        post(app.clone(), "results", result, true).await.status(),
        StatusCode::OK
    );
    let stored = db.store().results(request.request_id, 1).await.unwrap();
    assert_eq!(stored[0].payload["result"], payload);

    let overview = request_for("ops.overview.get", Kind::Query);
    db.store().enqueue(&overview).await.unwrap();
    let claimed = post(app.clone(), "channel", game_poll(1, 0), true).await;
    assert_eq!(claimed.status(), StatusCode::OK);
    assert_eq!(
        json_body(claimed).await[0]["request_id"],
        overview.request_id.to_string()
    );
    let mut counts = json!({
        "agents":[], "worlds":[], "nodes":[], "players_online":18.5,
        "db_available":true, "alerts":[]
    });
    let mut overflow = counts.clone();
    overflow["players_online"] = json!(u64::from(u32::MAX) + 1);
    for invalid in [counts.clone(), overflow, payload, Value::Null] {
        let result = signed_result(&overview, "succeeded", invalid, Value::Null);
        let refused = post(app.clone(), "results", result, true).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            json_body(refused).await["error"]["code"],
            "ADM_INVALID_PARAMS"
        );
        assert!(
            db.store()
                .results(overview.request_id, 1)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            db.store()
                .get(overview.request_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            Status::Delivered
        );
    }
    counts["players_online"] = json!(u32::MAX);
    let result = signed_result(&overview, "succeeded", counts.clone(), Value::Null);
    assert_eq!(
        post(app, "results", result, true).await.status(),
        StatusCode::OK
    );
    let stored = db.store().results(overview.request_id, 1).await.unwrap();
    assert_eq!(stored[0].payload["result"], counts);
    db.close().await;
}

#[tokio::test]
async fn exact_legacy_read_retry_is_acknowledged_only_by_its_delivery_owner() {
    retained_read_retry(json!({"operations":[]}), StatusCode::OK).await;
}

#[tokio::test]
async fn postgres_result_replay_rechecks_the_operation_schema() {
    retained_read_retry(json!({}), StatusCode::BAD_REQUEST).await;
}

async fn retained_read_retry(result: Value, expected: StatusCode) {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let app = app(db.pool.clone(), true);
    assert_eq!(
        post(app.clone(), "hello", hello_body(1), true)
            .await
            .status(),
        StatusCode::OK
    );
    let request = request_for("admin.policy.get", Kind::Query);
    db.store().enqueue(&request).await.unwrap();
    let claimed = post(app.clone(), "channel", game_poll(1, 0), true).await;
    assert_eq!(claimed.status(), StatusCode::OK);
    assert_eq!(
        json_body(claimed).await[0]["request_id"],
        request.request_id.to_string()
    );
    // Seed a retained receipt to verify validation on retry.
    let payload = signed_result(&request, "succeeded", result, Value::Null);
    db.store()
        .record_result(
            &NewResult {
                request_id: request.request_id,
                agent_id: "agent-a".into(),
                status: Status::Succeeded,
                game_ledger_id: Some("ledger-a".into()),
                error_code: None,
                payload: payload.clone(),
            },
            1,
        )
        .await
        .unwrap();
    let audit_count = || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_log WHERE request_id=$1")
            .bind(request.request_id)
            .fetch_one(&db.pool)
    };
    let before = audit_count().await.unwrap();
    assert_eq!(
        post(app.clone(), "results", payload.clone(), true)
            .await
            .status(),
        expected
    );
    assert_eq!(
        post(app.clone(), "hello", hello_body(2), true)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        post(app, "results", payload, true).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        db.store()
            .results(request.request_id, 32)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(audit_count().await.unwrap(), before);
    db.close().await;
}

#[tokio::test]
async fn postgres_result_authority_and_operation_policy() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let app = app(db.pool.clone(), true);
    assert_eq!(
        post(app.clone(), "hello", hello_body(1), true)
            .await
            .status(),
        StatusCode::OK
    );

    let read = request();
    let command = request_for("staff.warning", Kind::Command);
    db.store().enqueue(&read).await.unwrap();
    db.store().enqueue(&command).await.unwrap();
    let (key, current) = result_key();
    let expired = signer::Validity {
        not_before: 0,
        not_after: 1,
    };
    for value in [None, Some((key, expired))] {
        let restricted = app_with_key(db.pool.clone(), true, value);
        let refused = post(restricted, "channel", game_poll(1, 0), true).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            json_body(refused).await["error"]["code"],
            "ADM_SIGNER_UNTRUSTED"
        );
    }
    let response = post(app.clone(), "channel", game_poll(1, 0), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let delivered = json_body(response).await;
    assert_eq!(delivered.as_array().unwrap().len(), 1);
    assert_eq!(delivered[0]["request_id"], read.request_id.to_string());
    assert_eq!(
        db.store()
            .get(command.request_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        Status::Queued
    );

    let receipt = signed_result(&read, "succeeded", json!({"operations":[]}), Value::Null);
    for (value, code) in [
        (None, "ADM_SIGNER_UNTRUSTED"),
        (Some((key, expired)), "ADM_SIGNER_UNTRUSTED"),
        (
            Some((
                ed25519_dalek::SigningKey::from_bytes(&[8; 32]).verifying_key(),
                current,
            )),
            "ADM_BAD_SIGNATURE",
        ),
    ] {
        let response = post(
            app_with_key(db.pool.clone(), true, value),
            "results",
            receipt.clone(),
            true,
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(json_body(response).await["error"]["code"], code);
    }

    let mut wrong_operation = receipt.clone();
    wrong_operation["admin_operation_id"] = json!(command.admin_operation_id);
    let mut with_error = receipt.clone();
    with_error["error"] = json!({"code":"ADM_FORBIDDEN","message":"Denied","retryable":false});
    let invalid_error = signed_result(
        &read,
        "rejected",
        Value::Null,
        json!({"code":"ADM_UNRECOGNIZED","message":"Denied","retryable":false}),
    );
    for value in [
        sign_envelope(wrong_operation),
        sign_envelope(with_error),
        invalid_error,
    ] {
        assert_eq!(
            post(app.clone(), "results", value, true).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert!(
        db.store()
            .results(read.request_id, 32)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.store()
            .get(read.request_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        Status::Delivered
    );

    for _ in 0..2 {
        let response = post(app.clone(), "results", receipt.clone(), true).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await, json!({"status":"recorded"}));
    }
    let expired_router = app_with_key(db.pool.clone(), true, Some((key, expired)));
    assert_eq!(
        post(expired_router, "results", receipt, true)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        db.store().results(read.request_id, 32).await.unwrap().len(),
        1
    );
    assert_eq!(
        db.store()
            .get(read.request_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        Status::Succeeded
    );
    db.close().await;
}

#[tokio::test]
async fn backlog_pg_local_timeout_records_first_signed_expiry() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let app = app(db.pool.clone(), true);
    assert_eq!(
        post(
            app.clone(),
            "hello",
            game_hello(2, json!([{"operation":"admin.policy.get","version":1}])),
            true
        )
        .await
        .status(),
        StatusCode::OK
    );
    let sent = request();
    let queued = request();
    db.store().enqueue(&sent).await.unwrap();
    assert_eq!(
        post(app.clone(), "channel", game_poll(2, 0), true)
            .await
            .status(),
        StatusCode::OK
    );
    db.store().enqueue(&queued).await.unwrap();
    sqlx::query("UPDATE admin_control_requests SET expires_at=clock_timestamp()-interval '1 millisecond' WHERE request_id IN ($1,$2)")
        .bind(sent.request_id).bind(queued.request_id).execute(&db.pool).await.unwrap();
    assert_eq!(db.store().expire_due().await.unwrap(), 2);
    let unsent = signed_result(&queued, "expired", Value::Null, Value::Null);
    assert_eq!(
        post(app.clone(), "results", unsent, true).await.status(),
        StatusCode::CONFLICT
    );
    let expiry = signed_result(&sent, "expired", Value::Null, Value::Null);
    let mut changed = expiry.clone();
    changed["agent_build"] = json!("another-build");
    let changed = sign_envelope(changed);
    for payload in [expiry.clone(), expiry.clone()] {
        assert_eq!(
            post(app.clone(), "results", payload, true).await.status(),
            StatusCode::OK
        );
    }
    assert_eq!(
        post(app, "results", changed, true).await.status(),
        StatusCode::CONFLICT
    );
    let results = db.store().results(sent.request_id, 10).await.unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].payload, expiry);
    db.close().await;
}

#[test]
fn adm2_transport_hello_allowlist() {
    let operations = || {
        vec![
            HelloOperation {
                operation: "world.broadcast".into(),
                version: 1,
            },
            HelloOperation {
                operation: "analytics.query".into(),
                version: 1,
            },
            HelloOperation {
                operation: "world.broadcast".into(),
                version: 2,
            },
            HelloOperation {
                operation: "world.save_now".into(),
                version: 1,
            },
        ]
    };
    assert!(
        advertised(operations(), &Phase2Allowlist::default(), false)
            .unwrap()
            .is_empty()
    );
    let allowlist =
        Phase2Allowlist::new(vec!["world.broadcast".into(), "analytics.query".into()]).unwrap();
    let accepted = advertised(operations(), &allowlist, false).unwrap();
    assert_eq!(accepted.len(), 2);
    assert_eq!(accepted[0].operation, "world.broadcast");
    assert_eq!(accepted[0].kind, Kind::Command);
    assert_eq!(accepted[1].operation, "analytics.query");
    assert_eq!(accepted[1].kind, Kind::Query);
    assert!(Phase2Allowlist::new(vec!["host.start".into()]).is_err());
}

#[tokio::test]
async fn postgres_adm2_transport_sign_claim_validate_and_retry() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let allowlist =
        Phase2Allowlist::new(vec!["world.broadcast".into(), "analytics.query".into()]).unwrap();
    let app = router_with_phase2(
        db.pool.clone(),
        true,
        vec![AgentBinding {
            agent_id: "agent-a".into(),
            identity: Identity::san("urn:test:agent-a").unwrap(),
            allowed_worlds: vec!["world-a".into(), "world-b".into()],
            allowed_nodes: vec![],
            result_key: Some(result_key()),
        }],
        allowlist.clone(),
    )
    .unwrap();
    let store = db.store().with_phase2_allowlist(allowlist);
    let mut keys = signer::KeyRing::new(true);
    let key_id = "platform-admin-signer-1";
    keys.add(
        signer::AdminKey::new(
            key_id.into(),
            ed25519_dalek::SigningKey::from_bytes(&[7; 32]),
            signer::Validity {
                not_before: 0,
                not_after: i64::MAX,
            },
        )
        .unwrap(),
    )
    .unwrap();

    let command: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/world.broadcast-valid.json"
    ))
    .unwrap();
    let query: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/analytics.query.top_wealth-valid.json"
    ))
    .unwrap();
    let enqueue = |fixture: Value, world: &'static str| {
        let keys = &keys;
        let store = &store;
        async move {
            let mut envelope: signer::RequestEnvelope =
                serde_json::from_value(fixture["request"].clone()).unwrap();
            envelope.request_id = Uuid::now_v7();
            envelope.admin_operation_id = envelope.request_id;
            envelope.target.world_id = Some(world.into());
            envelope.actor.admin_id = Uuid::now_v7().to_string();
            store
                .enqueue_phase2(envelope, vec![], keys, key_id)
                .await
                .unwrap()
        }
    };
    let command_row = enqueue(command.clone(), "world-a").await;
    let query_row = enqueue(query.clone(), "world-a").await;
    let outside = enqueue(command.clone(), "world-b").await;
    assert_eq!(
        command_row.expires_at - command_row.issued_at,
        Duration::seconds(60)
    );

    let reads_only = game_hello(1, json!([{"operation":"analytics.query","version":1}]));
    assert_eq!(
        post(app.clone(), "hello", reads_only, true).await.status(),
        StatusCode::OK
    );
    let response = post(app.clone(), "channel", game_poll(1, 0), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let batch = json_body(response).await;
    assert_eq!(batch.as_array().unwrap().len(), 1);
    assert_eq!(batch[0]["request_id"], json!(query_row.request_id));

    let query_receipt = |result| {
        signed_result_for(
            query_row.request_id,
            query_row.admin_operation_id,
            "succeeded",
            result,
            Value::Null,
        )
    };
    let other_form: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/analytics.query.gold_supply-valid.json"
    ))
    .unwrap();
    let invalid = post(
        app.clone(),
        "results",
        query_receipt(other_form["result"].clone()),
        true,
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert!(
        store
            .results(query_row.request_id, 32)
            .await
            .unwrap()
            .is_empty()
    );
    let mut matching = query["result"].clone();
    matching["context"]["world_id"] = json!("world-a");
    let mut different_filters = matching.clone();
    different_filters["filters"]["from"] = json!("2026-11-05T11:01:00Z");
    assert_eq!(
        post(
            app.clone(),
            "results",
            query_receipt(different_filters),
            true
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(
        store
            .results(query_row.request_id, 32)
            .await
            .unwrap()
            .is_empty()
    );
    let valid = post(app.clone(), "results", query_receipt(matching), true).await;
    assert_eq!(valid.status(), StatusCode::OK);

    let commands = || game_hello(2, json!([{"operation":"world.broadcast","version":1}]));
    assert_eq!(
        post(app.clone(), "hello", commands(), true).await.status(),
        StatusCode::OK
    );
    let agent = store.agents().await.unwrap().remove(0);
    assert_eq!(
        agent.advertised_operations.0[0].operation,
        "world.broadcast"
    );
    assert_eq!(agent.advertised_operations.0[0].kind, Kind::Command);
    let response = post(app.clone(), "channel", game_poll(2, 0), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let batch = json_body(response).await;
    assert_eq!(batch.as_array().unwrap().len(), 1);
    let envelope: signer::RequestEnvelope = serde_json::from_value(batch[0].clone()).unwrap();
    assert_eq!(envelope.request_id, command_row.request_id);
    keys.verify(&envelope, OffsetDateTime::now_utc().unix_timestamp())
        .unwrap();
    assert_eq!(
        store.get(outside.request_id).await.unwrap().unwrap().status,
        Status::Queued
    );

    let receipt = |result| {
        signed_result_for(
            command_row.request_id,
            command_row.admin_operation_id,
            "succeeded",
            result,
            Value::Null,
        )
    };
    let invalid = post(
        app.clone(),
        "results",
        receipt(json!({"recipients":"5"})),
        true,
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert!(
        store
            .results(command_row.request_id, 32)
            .await
            .unwrap()
            .is_empty()
    );
    let accepted = signed_result_for(
        command_row.request_id,
        command_row.admin_operation_id,
        "accepted",
        Value::Null,
        Value::Null,
    );
    assert_eq!(
        post(app.clone(), "results", accepted, true).await.status(),
        StatusCode::OK,
    );
    // Simulate elapsed time without waiting for the production deadline.
    sqlx::query(
        "UPDATE admin_control_requests SET issued_at=clock_timestamp()-interval '61 seconds',
        expires_at=clock_timestamp()-interval '1 second' WHERE request_id=$1",
    )
    .bind(command_row.request_id)
    .execute(&db.pool)
    .await
    .unwrap();
    let valid = receipt(command["result"].clone());
    let disabled_app = app_with_scope(
        db.pool.clone(),
        true,
        vec!["world-a".into(), "world-b".into()],
        vec![],
    );
    let response = post(disabled_app.clone(), "results", valid.clone(), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let original = store.results(command_row.request_id, 32).await.unwrap();
    assert_eq!(original.len(), 2);
    let response = post(disabled_app, "results", valid.clone(), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let retried = store.results(command_row.request_id, 32).await.unwrap();
    assert_eq!(retried.len(), 2);
    assert_eq!(retried[0].result_id, original[0].result_id);
    assert_eq!(retried[0].payload, valid);

    let mut newer = commands();
    newer["owner_epoch"] = json!(3);
    assert_eq!(
        post(app.clone(), "hello", newer, true).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        post(app, "results", valid, true).await.status(),
        StatusCode::CONFLICT
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_phase2_alerts_keep_frozen_targets_and_fence_routing() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let allowlist =
        Phase2Allowlist::new(vec!["ops.alerts.ack".into(), "ops.alerts.list".into()]).unwrap();
    let app = router_with_phase2(
        db.pool.clone(),
        true,
        vec![AgentBinding {
            agent_id: "agent-a".into(),
            identity: Identity::san("urn:test:agent-a").unwrap(),
            allowed_worlds: vec!["world-a".into()],
            allowed_nodes: vec![],
            result_key: Some(result_key()),
        }],
        allowlist.clone(),
    )
    .unwrap();
    let hello = game_hello(
        1,
        json!([
            {"operation":"ops.alerts.ack","version":1},
            {"operation":"ops.alerts.list","version":1},
        ]),
    );
    assert_eq!(
        post(app.clone(), "hello", hello.clone(), true)
            .await
            .status(),
        StatusCode::OK
    );
    let store = db.store().with_phase2_allowlist(allowlist);
    let mut keys = signer::KeyRing::new(true);
    let key_id = "platform-admin-signer-3";
    keys.add(
        signer::AdminKey::new(
            key_id.into(),
            ed25519_dalek::SigningKey::from_bytes(&[7; 32]),
            result_key().1,
        )
        .unwrap(),
    )
    .unwrap();

    for fixture in [
        include_str!("fixtures/admin-control-v1/vectors/phase-2/ops.alerts.ack-valid.json"),
        include_str!("fixtures/admin-control-v1/vectors/phase-2/ops.alerts.list-valid.json"),
    ] {
        let vector: Value = serde_json::from_str(fixture).unwrap();
        let mut envelope: signer::RequestEnvelope =
            serde_json::from_value(vector["request"].clone()).unwrap();
        envelope.actor.admin_id = Uuid::now_v7().to_string();
        let request = store
            .enqueue_phase2(envelope, vec![], &keys, key_id)
            .await
            .unwrap();
        let response = post(app.clone(), "channel", game_poll(1, 0), true).await;
        assert_eq!(response.status(), StatusCode::OK);
        let batch = json_body(response).await;
        assert_eq!(batch.as_array().unwrap().len(), 1);
        assert_eq!(batch[0]["request_id"], json!(request.request_id));
        assert_eq!(batch[0]["target"], vector["request"]["target"]);
    }

    let vector: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/ops.alerts.ack-valid.json",
    ))
    .unwrap();
    let mut envelope: signer::RequestEnvelope =
        serde_json::from_value(vector["request"].clone()).unwrap();
    envelope.request_id = Uuid::now_v7();
    envelope.admin_operation_id = envelope.request_id;
    envelope.actor.admin_id = Uuid::now_v7().to_string();
    store
        .enqueue_phase2(envelope, vec![], &keys, key_id)
        .await
        .unwrap();
    let mut newer = hello;
    newer["owner_epoch"] = json!(2);
    assert_eq!(
        post(app.clone(), "hello", newer, true).await.status(),
        StatusCode::OK
    );
    let response = post(app, "channel", game_poll(2, 0), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await, json!([]));
    db.close().await;
}

#[tokio::test]
async fn disposition_dispatch_delivers_global_alerts() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let allowlist =
        Phase2Allowlist::new(vec!["ops.alerts.ack".into(), "ops.alerts.list".into()]).unwrap();
    let app = bare_mapping_router(&db, true, allowlist.clone());
    sqlx::query("INSERT INTO admin_control_admission VALUES ('staging',7,false,true)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO admin_control_route_owners VALUES ('staging','global','agent-a',2)")
        .execute(&db.pool)
        .await
        .unwrap();

    let offer = Some(("oteryn-admin-dispatch", DISPATCH_V1));
    let hello = game_hello(
        2,
        json!([
            {"operation":"ops.alerts.ack","version":1},
            {"operation":"ops.alerts.list","version":1},
        ]),
    );
    let response = post_dispatch(app.clone(), "hello", hello, true, offer).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["oteryn-admin-dispatch"], DISPATCH_V1);

    let store = db.store().with_phase2_allowlist(allowlist);
    let mut keys = signer::KeyRing::new(true);
    let key_id = "platform-admin-signer-3";
    keys.add(
        signer::AdminKey::new(
            key_id.into(),
            ed25519_dalek::SigningKey::from_bytes(&[7; 32]),
            result_key().1,
        )
        .unwrap(),
    )
    .unwrap();
    let mut requests = Vec::new();
    for fixture in [
        include_str!("fixtures/admin-control-v1/vectors/phase-2/ops.alerts.ack-valid.json"),
        include_str!("fixtures/admin-control-v1/vectors/phase-2/ops.alerts.list-valid.json"),
    ] {
        let vector: Value = serde_json::from_str(fixture).unwrap();
        let mut envelope: signer::RequestEnvelope =
            serde_json::from_value(vector["request"].clone()).unwrap();
        envelope.actor.admin_id = Uuid::now_v7().to_string();
        requests.push(
            store
                .enqueue_phase2(envelope, vec![], &keys, key_id)
                .await
                .unwrap(),
        );
    }

    let response = post_dispatch(app, "channel", game_poll(2, 0), true, offer).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["oteryn-admin-dispatch"], DISPATCH_V1);
    let batch = json_body(response).await;
    let items = batch.as_array().unwrap();
    assert_eq!(items.len(), requests.len());
    for request in requests {
        let item = items
            .iter()
            .find(|item| item["request"]["request_id"] == json!(request.request_id))
            .unwrap();
        assert_eq!(item["request"]["operation"], request.operation);
        assert_eq!(item["assignment"]["route"], "global");
        assert_eq!(item["assignment"]["agent_id"], "agent-a");
        assert_eq!(item["assignment"]["owner_epoch"], 2);
        let reference = item["assignment"]["dispatch_ref"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let delivery = dispatch::delivery(&db.pool, "staging", reference)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivery.logical_request_id, request.request_id);
        assert_eq!(delivery.route, "global");
    }
    db.close().await;
}

#[tokio::test]
async fn delivery_dispatch_flag_off_hello_accepts_legacy_max_epoch() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let epoch = 9_007_199_254_740_992;
    let response = post_dispatch(
        app(db.pool.clone(), true),
        "hello",
        hello_body(epoch),
        true,
        Some(("oteryn-admin-dispatch", DISPATCH_V1)),
    )
    .await;
    assert!(!response.headers().contains_key("oteryn-admin-dispatch"));
    assert_bare_ack(response, r#"{"status":"registered"}"#).await;
    let registered: i64 =
        sqlx::query_scalar("SELECT owner_epoch FROM admin_control_agents WHERE agent_id='agent-a'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(registered, epoch);
    db.close().await;
}

#[tokio::test]
async fn delivery_dispatch_epoch_boundary() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let router = bare_mapping_router(&db, true, Phase2Allowlist::default());
    assert_eq!(
        post(
            router.clone(),
            "hello",
            hello_body(9_007_199_254_740_991),
            true
        )
        .await
        .status(),
        StatusCode::OK
    );
    let legacy_max = 9_007_199_254_740_992;
    disposition_error(
        post_dispatch(
            router.clone(),
            "hello",
            hello_body(legacy_max),
            true,
            Some(("oteryn-admin-dispatch", DISPATCH_V1)),
        )
        .await,
        400,
        "ADM_INVALID_PARAMS",
        false,
    )
    .await;
    let response = post(router, "hello", hello_body(legacy_max), true).await;
    assert!(!response.headers().contains_key("oteryn-admin-dispatch"));
    assert_bare_ack(response, r#"{"status":"registered"}"#).await;
    let registered: i64 =
        sqlx::query_scalar("SELECT owner_epoch FROM admin_control_agents WHERE agent_id='agent-a'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(registered, legacy_max);
    db.close().await;
}

pub(in crate::control) const DISPATCH_V1: &str = "oteryn.admin-dispatch.v1";

pub(in crate::control) fn registry_fixture() -> Value {
    json!([
        {"environment":"staging","key_id":"result-agent-a","purpose":"result",
         "agent_id":"agent-a","epochs":[2],"public_key":URL_SAFE_NO_PAD.encode(result_key().0.as_bytes()),
         "not_before":0,"not_after":4102444800_i64,"retired_at":null,"revoked_at":null},
        {"environment":"staging","key_id":"control-staging","purpose":"control_evidence",
         "agent_id":null,"epochs":[],"public_key":URL_SAFE_NO_PAD.encode(ed25519_dalek::SigningKey::from_bytes(&[44;32]).verifying_key().as_bytes()),
         "not_before":0,"not_after":4102444800_i64,"retired_at":null,"revoked_at":null}
    ])
}

#[test]
fn delivery_dispatch_registry_rejects_invalid_configuration() {
    let valid = registry_fixture();
    assert!(dispatch::Registry::parse(&valid.to_string()).is_ok());
    for (field, value) in [
        ("public_key", json!("invalid")),
        ("public_key", json!(URL_SAFE_NO_PAD.encode([0; 32]))),
        ("epochs", json!([2, 2])),
        ("epochs", json!([9_007_199_254_740_992_i64])),
        ("environment", json!("production")),
        ("not_after", json!(0)),
        ("key_id", json!(".invalid")),
        ("retired_at", json!(-1)),
        ("purpose", json!("request")),
        ("extra", json!(true)),
    ] {
        let mut invalid = valid.clone();
        invalid[0][field] = value;
        assert!(
            dispatch::Registry::parse(&invalid.to_string()).is_err(),
            "{field}"
        );
    }
    let mut conflicting = valid.clone();
    conflicting.as_array_mut().unwrap().push(valid[0].clone());
    assert!(dispatch::Registry::parse(&conflicting.to_string()).is_err());
    conflicting[2]["key_id"] = json!("result-rotated");
    conflicting[2]["public_key"] = json!(
        URL_SAFE_NO_PAD.encode(
            ed25519_dalek::SigningKey::from_bytes(&[33; 32])
                .verifying_key()
                .as_bytes()
        )
    );
    assert!(dispatch::Registry::parse(&conflicting.to_string()).is_err());
    assert!(
        dispatch::Registry::parse(
            &valid
                .to_string()
                .replace("\"epochs\":[2]", "\"epochs\":[2],\"epochs\":[2]")
        )
        .is_err()
    );
}

#[tokio::test]
async fn delivery_dispatch_flag_off_keeps_bare_wire_bytes() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let app = app(db.pool.clone(), true);
    let hello = post_dispatch(
        app.clone(),
        "hello",
        hello_body(2),
        true,
        Some(("oteryn-admin-dispatch", DISPATCH_V1)),
    )
    .await;
    assert_eq!(hello.status(), StatusCode::OK);
    assert!(!hello.headers().contains_key("oteryn-admin-dispatch"));
    assert_eq!(
        to_bytes(hello.into_body(), MIB).await.unwrap(),
        r#"{"status":"registered"}"#
    );
    let r = request();
    db.store().enqueue(&r).await.unwrap();
    let mut envelope: Value = serde_json::from_slice(&r.canonical_envelope).unwrap();
    envelope["signature"] = json!(URL_SAFE_NO_PAD.encode(&r.signature));
    let poll = post_dispatch(
        app,
        "channel",
        game_poll(2, 0),
        true,
        Some(("oteryn-admin-dispatch", DISPATCH_V1)),
    )
    .await;
    assert_eq!(poll.status(), StatusCode::OK);
    assert!(!poll.headers().contains_key("oteryn-admin-dispatch"));
    assert_eq!(
        to_bytes(poll.into_body(), MIB).await.unwrap(),
        json!([envelope]).to_string()
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_control_deliveries")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    db.close().await;
}

#[tokio::test]
async fn negotiated_telemetry_and_stream_accept_overlapping_advertisements() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let first = Uuid::now_v7().to_string();
    let second = Uuid::now_v7().to_string();
    sqlx::query("INSERT INTO admin_control_admission(environment, admission_generation, draining, activation_confirmed)
        VALUES ('staging', 7, false, true)").execute(&db.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO admin_control_route_owners(environment,route,agent_id,owner_epoch)
        VALUES ('staging',$1,'agent-a',2), ('staging',$2,'agent-b',2)",
    )
    .bind(format!("world/{first}"))
    .bind(format!("world/{second}"))
    .execute(&db.pool)
    .await
    .unwrap();
    let mut keys = registry_fixture();
    let mut second_key = keys[0].clone();
    second_key["key_id"] = json!("result-agent-b");
    second_key["agent_id"] = json!("agent-b");
    second_key["public_key"] = json!(
        URL_SAFE_NO_PAD.encode(
            ed25519_dalek::SigningKey::from_bytes(&[33; 32])
                .verifying_key()
                .as_bytes()
        )
    );
    keys.as_array_mut().unwrap().push(second_key);
    let bindings: Vec<_> = ["agent-a", "agent-b"]
        .into_iter()
        .map(|agent| AgentBinding {
            agent_id: agent.into(),
            identity: Identity::san(&format!("urn:test:{agent}")).unwrap(),
            allowed_worlds: vec![first.clone(), second.clone()],
            allowed_nodes: vec![],
            result_key: Some(result_key()),
        })
        .collect();
    let legacy = router(db.pool.clone(), true, bindings.clone()).unwrap();
    let app = router_with_dispatch(
        db.pool.clone(),
        true,
        bindings,
        Phase2Allowlist::default(),
        Some(Arc::new(
            dispatch::Registry::parse(&keys.to_string()).unwrap(),
        )),
    )
    .unwrap();
    let mut hello = game_hello(2, json!([{"operation":"world.get","version":1}]));
    hello["worlds"] = json!([first, second]);
    let offer = Some(("oteryn-admin-dispatch", DISPATCH_V1));
    let a = post_dispatch(app.clone(), "hello", hello.clone(), true, offer).await;
    assert_eq!(a.status(), StatusCode::OK);
    assert_eq!(a.headers()["oteryn-admin-dispatch"], DISPATCH_V1);

    hello["agent_id"] = json!("agent-b");
    let mut b = Request::post("/internal/v1/admin-control/hello")
        .header("content-type", "application/json")
        .header("oteryn-admin-dispatch", DISPATCH_V1)
        .body(Body::from(hello.to_string()))
        .unwrap();
    b.extensions_mut()
        .insert(VerifiedAgent::from_verified_certificate_cn("oteryn-admin-agent/agent-b").unwrap());
    b.extensions_mut()
        .insert(guard::VerifiedClient::from_verified_tls13_http11(
            Identity::san("urn:test:agent-b").unwrap(),
        ));
    let b = app.clone().oneshot(b).await.unwrap();
    assert_eq!(b.status(), StatusCode::OK);
    assert_eq!(b.headers()["oteryn-admin-dispatch"], DISPATCH_V1);

    let request = request_for_target("world.get", Kind::Query, Some(first.clone()));
    db.store().enqueue(&request).await.unwrap();
    let poll = post_dispatch(app.clone(), "channel", game_poll(2, 0), true, offer).await;
    assert_eq!(poll.status(), StatusCode::OK);
    let poll: Value =
        serde_json::from_slice(&to_bytes(poll.into_body(), MIB).await.unwrap()).unwrap();
    assert_eq!(poll[0]["assignment"]["route"], format!("world/{first}"));

    let heartbeat = json!({"agent_id":"agent-a","owner_epoch":2,
        "clock":"2026-11-05T23:00:00Z","health":{"online":4}});
    let rollup =
        json!({"agent_id":"agent-a","owner_epoch":2,"key":"population","payload":{"online":4}});
    let stream = json!({"agent_id":"agent-a","owner_epoch":2,"request_id":request.request_id,
        "chunks":[{"index":0,"data":URL_SAFE_NO_PAD.encode(b"chunk")}]});
    let health_reply = post(app.clone(), "heartbeat", heartbeat.clone(), true).await;
    let rollup_reply = post(app.clone(), "rollups", rollup.clone(), true).await;
    let stream_reply = post(app.clone(), "stream", stream.clone(), true).await;
    assert_eq!(
        [
            health_reply.status(),
            rollup_reply.status(),
            stream_reply.status()
        ],
        [StatusCode::OK; 3],
        "heartbeat, rollups, stream",
    );
    assert_bare_ack(health_reply, r#"{"status":"recorded"}"#).await;
    assert_bare_ack(rollup_reply, r#"{"status":"stored"}"#).await;
    assert_bare_ack(stream_reply, r#"{"status":"stored"}"#).await;
    let health: Value =
        sqlx::query_scalar("SELECT payload FROM admin_control_health WHERE agent_id='agent-a'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let analytics: Value = sqlx::query_scalar(
        "SELECT payload FROM analytics_cache WHERE agent_id='agent-a' AND cache_key='population'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let chunk: Vec<u8> =
        sqlx::query_scalar("SELECT payload FROM admin_control_stream_chunks WHERE request_id=$1")
            .bind(request.request_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(health, heartbeat["health"]);
    assert_eq!(analytics, rollup["payload"]);
    assert_eq!(chunk, b"chunk");

    for (endpoint, body) in [
        ("heartbeat", heartbeat.clone()),
        ("rollups", rollup),
        ("stream", stream.clone()),
    ] {
        disposition_error(
            post(legacy.clone(), endpoint, body, true).await,
            409,
            "ADM_AGENT_SUPERSEDED",
            false,
        )
        .await;
    }

    // Keep A's session eligible on another route after B takes the delivered route.
    sqlx::query(
        "INSERT INTO admin_control_route_owners(environment,route,agent_id,owner_epoch)
        VALUES ('staging','global','agent-a',2)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE admin_control_route_owners SET agent_id='agent-b',owner_epoch=3
        WHERE environment='staging' AND route=$1",
    )
    .bind(format!("world/{first}"))
    .execute(&db.pool)
    .await
    .unwrap();
    assert_bare_ack(
        post(app.clone(), "heartbeat", heartbeat, true).await,
        r#"{"status":"recorded"}"#,
    )
    .await;
    disposition_error(
        post(app, "stream", stream, true).await,
        409,
        "ADM_AGENT_SUPERSEDED",
        false,
    )
    .await;
    db.close().await;
}

#[tokio::test]
async fn disposition_dispatch_matches_exact_envelope_and_assigned_route() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let first = Uuid::now_v7().to_string();
    let second = Uuid::now_v7().to_string();
    let mut hello = game_hello(2, json!([{"operation":"world.get","version":1}]));
    hello["worlds"] = json!([first, second]);
    let router = |registry: Value| {
        router_with_dispatch(
            db.pool.clone(),
            true,
            vec![AgentBinding {
                agent_id: "agent-a".into(),
                identity: Identity::san("urn:test:agent-a").unwrap(),
                allowed_worlds: vec![first.clone(), second.clone()],
                allowed_nodes: vec![],
                result_key: Some(result_key()),
            }],
            Phase2Allowlist::default(),
            Some(Arc::new(
                dispatch::Registry::parse(&registry.to_string()).unwrap(),
            )),
        )
        .unwrap()
    };
    let app = router(registry_fixture());
    assert_eq!(
        post_dispatch(
            app.clone(),
            "hello",
            hello.clone(),
            false,
            Some(("oteryn-admin-dispatch", DISPATCH_V1))
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_dispatch(
            app.clone(),
            "hello",
            hello.clone(),
            true,
            Some(("oteryn-admin-dispatch", "invalid"))
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post_dispatch(
            app.clone(),
            "hello",
            hello.clone(),
            true,
            Some(("oteryn-admin-dispatch", DISPATCH_V1))
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO admin_control_admission(environment, admission_generation, draining, activation_confirmed)
        VALUES ('staging', 7, false, true)").execute(&db.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO admin_control_route_owners(environment,route,agent_id,owner_epoch)
        VALUES ('staging',$1,'agent-a',2), ('staging',$2,'agent-b',2)",
    )
    .bind(format!("world/{first}"))
    .bind(format!("world/{second}"))
    .execute(&db.pool)
    .await
    .unwrap();
    let reply = post_dispatch(
        app.clone(),
        "hello",
        hello,
        true,
        Some(("oteryn-admin-dispatch", DISPATCH_V1)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.headers()["oteryn-admin-dispatch"], DISPATCH_V1);

    let own = request_for_target("world.get", Kind::Query, Some(first.clone()));
    let other = request_for_target("world.get", Kind::Query, Some(second.clone()));
    db.store().enqueue(&own).await.unwrap();
    db.store().enqueue(&other).await.unwrap();
    assert_eq!(
        post(app.clone(), "channel", game_poll(2, 0), true)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_dispatch(
            app.clone(),
            "channel",
            game_poll(2, 0),
            true,
            Some(("oteryn-admin-dispatch", "invalid"))
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    // Bare issuance takes this advisory lock before reading the request row.
    // A negotiated channel must skip the contended request without an abort.
    let mut issuance = db.pool.begin().await.unwrap();
    dispatch::lock_request(&mut issuance, own.request_id)
        .await
        .unwrap();
    let contended = post_dispatch(
        app.clone(),
        "channel",
        game_poll(2, 0),
        true,
        Some(("oteryn-admin-dispatch", DISPATCH_V1)),
    )
    .await;
    assert_eq!(contended.status(), StatusCode::OK);
    assert_eq!(to_bytes(contended.into_body(), MIB).await.unwrap(), "[]");
    sqlx::query(
        "SELECT request_id FROM admin_control_requests WHERE request_id=$1 FOR UPDATE NOWAIT",
    )
    .bind(own.request_id)
    .fetch_one(&mut *issuance)
    .await
    .unwrap();
    issuance.commit().await.unwrap();
    let poll = post_dispatch(
        app.clone(),
        "channel",
        game_poll(2, 0),
        true,
        Some(("oteryn-admin-dispatch", DISPATCH_V1)),
    )
    .await;
    assert_eq!(poll.status(), StatusCode::OK);
    assert_eq!(poll.headers()["oteryn-admin-dispatch"], DISPATCH_V1);
    let poll_bytes = to_bytes(poll.into_body(), MIB).await.unwrap();
    let batch: Value = serde_json::from_slice(&poll_bytes).unwrap();
    assert_eq!(canonical::encode_wire(&batch).unwrap(), poll_bytes);
    assert_eq!(batch.as_array().unwrap().len(), 1);
    let item = &batch[0];
    let reference = item["assignment"]["dispatch_ref"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let row = dispatch::delivery(&db.pool, "staging", reference)
        .await
        .unwrap()
        .unwrap();
    let owner = dispatch::route_owner(&db.pool, "staging", &format!("world/{first}"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(owner.agent_id, "agent-a");
    assert_eq!(owner.owner_epoch, 2);
    let mut request: Value = serde_json::from_slice(&own.canonical_envelope).unwrap();
    request["signature"] = json!(URL_SAFE_NO_PAD.encode(&own.signature));
    let exact = canonical::encode_wire(&request).unwrap();
    assert_eq!(row.signed_request.as_deref(), Some(exact.as_slice()));
    assert_eq!(row.logical_request_id, own.request_id);
    assert_eq!(row.delivery_id, own.request_id);
    let event_request: Uuid = sqlx::query_scalar(
        "SELECT request_id FROM audit_log WHERE id=$1 AND action='admin.control.transition'
            AND after->>'status'='delivered' AND after->>'owner_epoch'='2'",
    )
    .bind(row.delivered_event_id.unwrap())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(event_request, own.request_id);
    assert_eq!(row.admin_operation_id, own.admin_operation_id);
    assert_eq!(
        item,
        &json!({"assignment":{
        "contract":DISPATCH_V1,"dispatch_ref":reference.to_string(),
        "request_fingerprint":URL_SAFE_NO_PAD.encode(<sha2::Sha256 as sha2::Digest>::digest(&exact)),
        "route":format!("world/{first}"),"agent_id":"agent-a","owner_epoch":2,
        "admission_generation":7,"mode":"execute","history_ref":null
    },"request":request,"history":null})
    );
    let receipt = signed_result(
        &own,
        "rejected",
        Value::Null,
        json!({"code":"ADM_TARGET_NOT_FOUND","message":"Target unavailable","retryable":false}),
    );
    assert_eq!(
        post(app.clone(), "results", receipt.clone(), true)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let publication = |reference: String, receipt: &Value| {
        use ed25519_dalek::Signer;
        let mut proof = json!({
            "contract":"oteryn.admin-publication.v1","purpose":"result",
            "dispatch_ref":reference,"route":format!("world/{first}"),
            "request_fingerprint":row.request_fingerprint,
            "body_sha256":URL_SAFE_NO_PAD.encode(<sha2::Sha256 as sha2::Digest>::digest(canonical::encode_wire(receipt).unwrap())),
            "publisher_agent_id":"agent-a","publishing_epoch":2,"signature":""
        });
        proof["signature"] = json!(
            URL_SAFE_NO_PAD.encode(
                ed25519_dalek::SigningKey::from_bytes(&[9; 32])
                    .sign(&signer::adm_x1_signing_bytes(&proof).unwrap())
                    .to_bytes()
            )
        );
        URL_SAFE_NO_PAD.encode(canonical::encode_wire(&proof).unwrap())
    };
    // delivery-dispositions.md:220 requires an inactive or revoked key to
    // return ADM_SIGNER_UNTRUSTED even when the negotiated session still exists.
    let mut readiness = Vec::new();
    for field in ["not_after", "revoked_at"] {
        let mut registry = registry_fixture();
        registry[0][field] = json!(OffsetDateTime::now_utc().unix_timestamp() - 1);
        let response = post_dispatch(
            router(registry),
            "results",
            receipt.clone(),
            true,
            Some((
                "oteryn-admin-publication",
                &publication(reference.to_string(), &receipt),
            )),
        )
        .await;
        readiness.push((response.status(), json_body(response).await));
    }
    // delivery-dispositions.md:228 assigns 422 ADM_PRECONDITION_FAILED
    // to an illegal transition. Delivered cannot jump directly to InProgress.
    let progress = signed_result(&own, "in_progress", Value::Null, Value::Null);
    let illegal = post_dispatch(
        app.clone(),
        "results",
        progress.clone(),
        true,
        Some((
            "oteryn-admin-publication",
            &publication(reference.to_string(), &progress),
        )),
    )
    .await;
    assert_eq!(illegal.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        (readiness, json_body(illegal).await),
        (
            vec![
                (
                    StatusCode::FORBIDDEN,
                    json!({"error":{"code":"ADM_SIGNER_UNTRUSTED","retryable":false}})
                );
                2
            ],
            json!({"error":{"code":"ADM_PRECONDITION_FAILED","retryable":false}})
        ),
    );
    // Contract line 229 treats both storage and audit failures as retryable.
    for table in ["admin_control_results", "audit_log"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE {table} ADD CONSTRAINT reject_test_write CHECK (false) NOT VALID"
        )))
        .execute(&db.pool)
        .await
        .unwrap();
        let failed = post_dispatch(
            app.clone(),
            "results",
            receipt.clone(),
            true,
            Some((
                "oteryn-admin-publication",
                &publication(reference.to_string(), &receipt),
            )),
        )
        .await;
        assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            json_body(failed).await,
            json!({"error":{"code":"ADM_TARGET_UNAVAILABLE","retryable":true}})
        );
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE {table} DROP CONSTRAINT reject_test_write"
        )))
        .execute(&db.pool)
        .await
        .unwrap();
        let delivery = dispatch::delivery(&db.pool, "staging", reference)
            .await
            .unwrap()
            .unwrap();
        assert!(delivery.outcome.is_none());
    }
    for (header, expected) in [
        ("invalid".into(), StatusCode::BAD_REQUEST),
        (
            publication(i64::MAX.to_string(), &receipt),
            StatusCode::NOT_FOUND,
        ),
        (publication(reference.to_string(), &receipt), StatusCode::OK),
        (publication(reference.to_string(), &receipt), StatusCode::OK),
    ] {
        assert_eq!(
            post_dispatch(
                app.clone(),
                "results",
                receipt.clone(),
                true,
                Some(("oteryn-admin-publication", &header))
            )
            .await
            .status(),
            expected
        );
    }
    let settled = dispatch::delivery(&db.pool, "staging", reference)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.outcome.as_deref(), Some("ordinary_result"));

    // Age the committed fixture without waiting for the cleanup worker.
    let mut fixture = db.pool.begin().await.unwrap();
    sqlx::query("ALTER TABLE admin_control_deliveries DISABLE TRIGGER admin_control_preserve_dispatch_assignment")
        .execute(&mut *fixture).await.unwrap();
    sqlx::query("UPDATE admin_control_deliveries SET recorded_at=clock_timestamp()-interval '721 hours' WHERE dispatch_ref=$1")
        .bind(reference).execute(&mut *fixture).await.unwrap();
    sqlx::query("ALTER TABLE admin_control_deliveries ENABLE TRIGGER admin_control_preserve_dispatch_assignment")
        .execute(&mut *fixture).await.unwrap();
    fixture.commit().await.unwrap();
    assert_eq!(
        post_dispatch(
            app.clone(),
            "results",
            receipt.clone(),
            true,
            Some((
                "oteryn-admin-publication",
                &publication(reference.to_string(), &receipt)
            )),
        )
        .await
        .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let result_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM admin_control_results WHERE request_id=$1")
            .bind(own.request_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(result_count, 1);
    assert!(
        sqlx::query("UPDATE admin_control_deliveries SET agent_id='agent-b' WHERE dispatch_ref=$1")
            .bind(reference)
            .execute(&db.pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE admin_control_route_owners SET agent_id='agent-b' WHERE route=$1")
            .bind(format!("world/{first}"))
            .execute(&db.pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE admin_control_admission SET admission_generation=9007199254740992")
            .execute(&db.pool)
            .await
            .is_err()
    );

    sqlx::query("UPDATE admin_control_admission SET admission_generation=8")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        post_dispatch(
            app,
            "channel",
            game_poll(2, 0),
            true,
            Some(("oteryn-admin-dispatch", DISPATCH_V1))
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    db.close().await;
}

const DISPOSITION_ENDPOINT: &str = "delivery-dispositions";

async fn disposition_post(app: Router, body: Vec<u8>, proof: &str, trusted: bool) -> Response {
    let mut request = Request::post(format!("/internal/v1/admin-control/{DISPOSITION_ENDPOINT}"))
        .header("content-type", "application/json")
        .header("oteryn-admin-publication", proof)
        .body(Body::from(body))
        .unwrap();
    request
        .extensions_mut()
        .insert(VerifiedAgent::from_verified_certificate_cn("oteryn-admin-agent/agent-a").unwrap());
    request
        .extensions_mut()
        .insert(guard::VerifiedClient::from_verified_tls13_http11(
            Identity::san(if trusted {
                "urn:test:agent-a"
            } else {
                "urn:test:unlisted"
            })
            .unwrap(),
        ));
    app.oneshot(request).await.unwrap()
}

async fn disposition_error(response: Response, status: u16, code: &str, retryable: bool) {
    assert_eq!(response.status().as_u16(), status);
    assert_eq!(
        to_bytes(response.into_body(), MIB).await.unwrap(),
        format!(r#"{{"error":{{"code":"{code}","retryable":{retryable}}}}}"#),
    );
}

#[tokio::test]
async fn disposition_endpoint_flag_off() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .unwrap();
    for enabled in [false, true] {
        disposition_error(
            disposition_post(
                app(pool.clone(), enabled),
                b"invalid".to_vec(),
                "invalid",
                false,
            )
            .await,
            404,
            "ADM_CONTROL_MISSING",
            false,
        )
        .await;
    }
}

fn disposition_proof(
    body: &Value,
    reference: &str,
    fingerprint: &str,
    route: &str,
    purpose: &str,
) -> String {
    use ed25519_dalek::Signer;
    let mut proof = json!({
        "contract":"oteryn.admin-publication.v1", "purpose":purpose,
        "dispatch_ref":reference, "route":route, "request_fingerprint":fingerprint,
        "body_sha256":dispatch::fingerprint(&canonical::encode_wire(body).unwrap()),
        "publisher_agent_id":"agent-a", "publishing_epoch":2, "signature":"",
    });
    proof["signature"] = json!(
        URL_SAFE_NO_PAD.encode(
            ed25519_dalek::SigningKey::from_bytes(&[9; 32])
                .sign(&signer::adm_x1_signing_bytes(&proof).unwrap())
                .to_bytes()
        )
    );
    URL_SAFE_NO_PAD.encode(canonical::encode_wire(&proof).unwrap())
}

#[tokio::test]
async fn disposition_endpoint_original_acceptance() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let world = Uuid::now_v7().to_string();
    let route = format!("world/{world}");
    let app = router_with_dispatch(
        db.pool.clone(),
        true,
        vec![AgentBinding {
            agent_id: "agent-a".into(),
            identity: Identity::san("urn:test:agent-a").unwrap(),
            allowed_worlds: vec![world.clone()],
            allowed_nodes: vec![],
            result_key: Some(result_key()),
        }],
        Phase2Allowlist::default(),
        Some(Arc::new(
            dispatch::Registry::parse(&registry_fixture().to_string()).unwrap(),
        )),
    )
    .unwrap();
    sqlx::query("INSERT INTO admin_control_admission VALUES ('staging',7,false,true)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO admin_control_route_owners VALUES ('staging',$1,'agent-a',2)")
        .bind(&route)
        .execute(&db.pool)
        .await
        .unwrap();
    let mut hello = game_hello(2, json!([{"operation":"world.get","version":1}]));
    hello["worlds"] = json!([world]);
    let offer = Some(("oteryn-admin-dispatch", DISPATCH_V1));
    assert_eq!(
        post_dispatch(app.clone(), "hello", hello, true, offer)
            .await
            .status(),
        StatusCode::OK
    );

    for race in [false, true] {
        let request = request_for_target("world.get", Kind::Query, Some(world.clone()));
        db.store().enqueue(&request).await.unwrap();
        let poll = post_dispatch(app.clone(), "channel", game_poll(2, 0), true, offer).await;
        assert_eq!(poll.status(), StatusCode::OK);
        let assignment = &json_body(poll).await[0]["assignment"];
        let reference = assignment["dispatch_ref"].as_str().unwrap();
        let fingerprint = assignment["request_fingerprint"].as_str().unwrap();
        let mut frame = json!({
            "contract":"oteryn.admin-delivery-disposition.v1",
            "dispatch_ref":reference, "request_fingerprint":fingerprint,
            "disposition_id": Uuid::now_v7(),
            "request_id":request.request_id, "admin_operation_id":request.admin_operation_id,
            "route":route, "kind":"binding_conflict", "recorded_at":"2026-11-05T12:00:10Z",
            "payload":{"code":"ADM_IDEMPOTENCY_CONFLICT"},
        });
        let bytes = canonical::encode_wire(&frame).unwrap();
        let proof = disposition_proof(&frame, reference, fingerprint, &route, "disposition");
        let post_frame =
            |bytes, proof, trusted| disposition_post(app.clone(), bytes, proof, trusted);
        if race {
            let receipt = signed_result(
                &request,
                "rejected",
                Value::Null,
                json!({"code":"ADM_TARGET_NOT_FOUND","message":"Target unavailable","retryable":false}),
            );
            let result_proof =
                disposition_proof(&receipt, reference, fingerprint, &route, "result");
            let (disposition, result) = tokio::join!(
                post_frame(bytes, &proof, true),
                post_dispatch(
                    app.clone(),
                    "results",
                    receipt,
                    true,
                    Some(("oteryn-admin-publication", &result_proof))
                ),
            );
            let mut statuses = [disposition.status().as_u16(), result.status().as_u16()];
            statuses.sort_unstable();
            assert_eq!(statuses, [200, 422]);
            let row = dispatch::delivery(&db.pool, "staging", reference.parse().unwrap())
                .await
                .unwrap()
                .unwrap();
            let results: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM admin_control_results WHERE request_id=$1",
            )
            .bind(request.request_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            let dispositions: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM admin_control_dispositions WHERE environment=$1 AND dispatch_ref=$2",
            )
            .bind(&row.environment).bind(row.dispatch_ref)
            .fetch_one(&db.pool).await.unwrap();
            assert_eq!(dispositions + results, 1);
            assert_eq!(
                results,
                i64::from(row.outcome.as_deref() == Some("ordinary_result"))
            );
            continue;
        }

        disposition_error(
            post_frame(bytes.clone(), &proof, false).await,
            403,
            "ADM_FORBIDDEN",
            false,
        )
        .await;
        disposition_error(
            post_frame(bytes.clone(), "invalid", true).await,
            400,
            "ADM_INVALID_PARAMS",
            false,
        )
        .await;
        let oversized_header = "a".repeat(2049);
        disposition_error(
            post_frame(bytes.clone(), &oversized_header, true).await,
            413,
            "ADM_LIMIT_EXCEEDED",
            false,
        )
        .await;
        disposition_error(
            post_frame(vec![b' '; MIB + 1], &proof, true).await,
            413,
            "ADM_LIMIT_EXCEEDED",
            false,
        )
        .await;
        let mut spaced = bytes.clone();
        spaced.push(b'\n');
        let duplicate = format!(
            r#"{{"kind":"binding_conflict",{}"#,
            std::str::from_utf8(&bytes[1..]).unwrap()
        );
        for malformed in [spaced, duplicate.into_bytes(), vec![0xff], b"{}".to_vec()] {
            disposition_error(
                post_frame(malformed, &proof, true).await,
                400,
                "ADM_INVALID_PARAMS",
                false,
            )
            .await;
        }
        let mut foreign = frame.clone();
        foreign["dispatch_ref"] = json!(i64::MAX.to_string());
        let unknown_proof = disposition_proof(
            &foreign,
            &i64::MAX.to_string(),
            fingerprint,
            &route,
            "disposition",
        );
        disposition_error(
            post_frame(
                canonical::encode_wire(&foreign).unwrap(),
                &unknown_proof,
                true,
            )
            .await,
            404,
            "ADM_TARGET_NOT_FOUND",
            false,
        )
        .await;
        let mut mismatch = frame.clone();
        mismatch["request_id"] = json!(Uuid::now_v7());
        let mismatched_proof =
            disposition_proof(&mismatch, reference, fingerprint, &route, "disposition");
        disposition_error(
            post_frame(
                canonical::encode_wire(&mismatch).unwrap(),
                &mismatched_proof,
                true,
            )
            .await,
            422,
            "ADM_IDEMPOTENCY_CONFLICT",
            false,
        )
        .await;
        let ack = canonical::encode_wire(&json!({
            "status":"recorded", "dispatch_ref":reference, "disposition_id":frame["disposition_id"],
            "body_sha256":dispatch::fingerprint(&bytes),
        }))
        .unwrap();
        for _ in 0..2 {
            let response = post_frame(bytes.clone(), &proof, true).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(to_bytes(response.into_body(), MIB).await.unwrap(), ack);
        }
        let flag_off = app_with_scope(db.pool.clone(), true, vec![world.clone()], vec![]);
        disposition_error(
            post(flag_off, "results", rejected_receipt(&request), true).await,
            409,
            "ADM_PRECONDITION_FAILED",
            false,
        )
        .await;
        assert_eq!(
            db.store()
                .get(request.request_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            Status::Delivered
        );
        let persisted: (Vec<u8>, Vec<u8>) = sqlx::query_as(
            "SELECT frame, publication_proof FROM admin_control_dispositions WHERE disposition_id=$1",
        )
        .bind(frame["disposition_id"].as_str().unwrap().parse::<Uuid>().unwrap())
        .fetch_one(&db.pool).await.unwrap();
        assert_eq!(persisted, (bytes, URL_SAFE_NO_PAD.decode(&proof).unwrap()));
        frame["recorded_at"] = json!("2026-11-05T12:00:11Z");
        let changed = canonical::encode_wire(&frame).unwrap();
        disposition_error(
            post_frame(changed.clone(), &proof, true).await,
            403,
            "ADM_BAD_SIGNATURE",
            false,
        )
        .await;
        let changed_proof =
            disposition_proof(&frame, reference, fingerprint, &route, "disposition");
        disposition_error(
            post_frame(changed, &changed_proof, true).await,
            422,
            "ADM_IDEMPOTENCY_CONFLICT",
            false,
        )
        .await;
    }
    sqlx::query("UPDATE admin_control_route_owners SET owner_epoch=3 WHERE route=$1")
        .bind(&route)
        .execute(&db.pool)
        .await
        .unwrap();
    let reference: i64 =
        sqlx::query_scalar("SELECT dispatch_ref FROM admin_control_dispositions LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let bytes: Vec<u8> =
        sqlx::query_scalar("SELECT frame FROM admin_control_dispositions WHERE dispatch_ref=$1")
            .bind(reference)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let frame: Value = serde_json::from_slice(&bytes).unwrap();
    let proof = disposition_proof(
        &frame,
        &reference.to_string(),
        frame["request_fingerprint"].as_str().unwrap(),
        &route,
        "disposition",
    );
    disposition_error(
        disposition_post(app, bytes, &proof, true).await,
        409,
        "ADM_AGENT_SUPERSEDED",
        false,
    )
    .await;
    db.close().await;
}

fn bare_mapping_router(db: &Database, enabled: bool, allowlist: Phase2Allowlist) -> Router {
    router_with_dispatch(
        db.pool.clone(),
        true,
        vec![AgentBinding {
            agent_id: "agent-a".into(),
            identity: Identity::san("urn:test:agent-a").unwrap(),
            allowed_worlds: vec!["world-a".into()],
            allowed_nodes: vec![],
            result_key: Some(result_key()),
        }],
        allowlist,
        enabled
            .then(|| Arc::new(dispatch::Registry::parse(&registry_fixture().to_string()).unwrap())),
    )
    .unwrap()
}

fn rejected_receipt(request: &NewRequest) -> Value {
    signed_result(
        request,
        "rejected",
        Value::Null,
        json!({"code":"ADM_TARGET_NOT_FOUND","message":"Target unavailable","retryable":false}),
    )
}

async fn bare_mapping_setup(db: &Database, app: &Router, hello: Value, route: &str) {
    sqlx::query("INSERT INTO admin_control_admission VALUES ('staging',7,false,false)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO admin_control_route_owners VALUES ('staging',$1,'agent-a',2)")
        .bind(route)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        post(app.clone(), "hello", hello, true).await.status(),
        StatusCode::OK
    );
}

async fn prepare_bare_mapping(db: &Database, ids: (Uuid, Uuid), receipt: &Value) {
    let request = db.store().get(ids.0).await.unwrap().unwrap();
    let signed = dispatch::signed_request(&request.canonical_envelope, &request.signature).unwrap();
    let signed = dispatch::exact_bytes(&signed).unwrap();
    let reference: i64 = sqlx::query_scalar(
        "INSERT INTO admin_control_deliveries
         (environment, delivery_id, logical_request_id, admin_operation_id, signed_request,
          request_fingerprint, mode, route, agent_id, owner_epoch, delivered_event_id)
         SELECT 'staging',$1,$1,$2,$3,$4,'execute',o.route,'agent-a',2,a.id
         FROM audit_log a CROSS JOIN admin_control_route_owners o
         WHERE a.request_id=$1 AND a.action='admin.control.transition'
         AND a.after->>'status'='delivered' RETURNING dispatch_ref",
    )
    .bind(ids.0)
    .bind(ids.1)
    .bind(&signed)
    .bind(dispatch::fingerprint(&signed))
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let bytes = canonical::encode_wire(receipt).unwrap();
    sqlx::query("INSERT INTO admin_control_bare_receipts VALUES ('staging',$1,$2,$3,NULL)")
        .bind(reference)
        .bind(&bytes)
        .bind(dispatch::fingerprint(&bytes))
        .execute(&db.pool)
        .await
        .unwrap();
}

async fn poll_bare(app: &Router) {
    let response = post(app.clone(), "channel", game_poll(2, 0), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await.as_array().unwrap().len(), 1);
}

async fn assert_bare_ack(response: Response, ack: &str) {
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(to_bytes(response.into_body(), MIB).await.unwrap(), ack);
}

#[tokio::test]
async fn disposition_endpoint_mapped_bare_receipt_matches_and_links() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let app = bare_mapping_router(&db, true, Phase2Allowlist::default());
    let off = bare_mapping_router(&db, false, Phase2Allowlist::default());
    bare_mapping_setup(&db, &app, hello_body(2), "global").await;
    for already_recorded in [false, true] {
        let request = request();
        db.store().enqueue(&request).await.unwrap();
        poll_bare(&app).await;
        let result = rejected_receipt(&request);
        if already_recorded {
            assert_bare_ack(
                post(app.clone(), "results", result.clone(), true).await,
                r#"{"status":"recorded"}"#,
            )
            .await;
        }
        prepare_bare_mapping(
            &db,
            (request.request_id, request.admin_operation_id),
            &result,
        )
        .await;
        // Game delivery-dispositions.md at c25678410377a033cf3d61633f0f19c95eee7e9e,
        // lines 144–150: prepared mismatches conflict and matching posts settle or recover the ack.
        let mut mismatch = result.clone();
        mismatch["game_ledger_id"] = json!("other-ledger");
        for router in [&app, &off] {
            disposition_error(
                post(
                    router.clone(),
                    "results",
                    sign_envelope(mismatch.clone()),
                    true,
                )
                .await,
                409,
                "ADM_IDEMPOTENCY_CONFLICT",
                false,
            )
            .await;
        }
        let outcome: Option<String> = sqlx::query_scalar(
            "SELECT outcome FROM admin_control_deliveries WHERE logical_request_id=$1",
        )
        .bind(request.request_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(outcome, None);
        for router in [&app, &off] {
            assert_bare_ack(
                post(router.clone(), "results", result.clone(), true).await,
                r#"{"status":"recorded"}"#,
            )
            .await;
        }
        let (recorded, outcome): (i64, String) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM admin_control_results WHERE request_id=$1), outcome
             FROM admin_control_deliveries WHERE logical_request_id=$1",
        )
        .bind(request.request_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!((recorded, outcome.as_str()), (1, "ordinary_result"));
    }
    db.close().await;
}

#[tokio::test]
async fn disposition_endpoint_prepared_mapping_fences_flag_off_progress() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let app = bare_mapping_router(&db, false, Phase2Allowlist::default());
    bare_mapping_setup(&db, &app, hello_body(2), "global").await;
    let request = request();
    db.store().enqueue(&request).await.unwrap();
    poll_bare(&app).await;
    prepare_bare_mapping(
        &db,
        (request.request_id, request.admin_operation_id),
        &rejected_receipt(&request),
    )
    .await;
    for router in [
        app,
        bare_mapping_router(&db, true, Phase2Allowlist::default()),
    ] {
        for status in ["accepted", "in_progress"] {
            let progress = signed_result(&request, status, Value::Null, Value::Null);
            disposition_error(
                post(router.clone(), "results", progress, true).await,
                409,
                "ADM_PRECONDITION_FAILED",
                false,
            )
            .await;
        }
    }
    assert_eq!(
        db.store()
            .get(request.request_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        Status::Delivered
    );
    db.close().await;
}

#[tokio::test]
async fn disposition_flag_off_unmapped_stream_retry_survives_request_row_contention() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let app = bare_mapping_router(&db, false, Phase2Allowlist::default());
    bare_mapping_setup(&db, &app, hello_body(2), "global").await;
    let request = request();
    db.store().enqueue(&request).await.unwrap();
    poll_bare(&app).await;
    let stream = json!({"agent_id":"agent-a","owner_epoch":2,
        "request_id":request.request_id,
        "chunks":[{"index":0,"data":URL_SAFE_NO_PAD.encode(b"original")}]});
    assert_bare_ack(
        post(app.clone(), "stream", stream.clone(), true).await,
        r#"{"status":"stored"}"#,
    )
    .await;

    // Hold the same request-row lock as expire_due for the entire retry.
    let mut expiry = db.pool.begin().await.unwrap();
    sqlx::query("SELECT request_id FROM admin_control_requests WHERE request_id=$1 FOR UPDATE")
        .bind(request.request_id)
        .fetch_one(&mut *expiry)
        .await
        .unwrap();
    let response = post(app, "stream", stream, true).await;
    expiry.rollback().await.unwrap();
    assert_bare_ack(response, r#"{"status":"stored"}"#).await;
    db.close().await;
}

#[tokio::test]
async fn disposition_endpoint_prepared_mapping_fences_novel_stream_chunks() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let off = bare_mapping_router(&db, false, Phase2Allowlist::default());
    let on = bare_mapping_router(&db, true, Phase2Allowlist::default());
    bare_mapping_setup(&db, &off, hello_body(2), "global").await;
    let request = request();
    db.store().enqueue(&request).await.unwrap();
    poll_bare(&off).await;
    let chunk = |index, bytes: &[u8]| {
        json!({"agent_id":"agent-a","owner_epoch":2,
        "request_id":request.request_id,"chunks":[{"index":index,"data":URL_SAFE_NO_PAD.encode(bytes)}]})
    };
    assert_bare_ack(
        post(off.clone(), "stream", chunk(0, b"original"), true).await,
        r#"{"status":"stored"}"#,
    )
    .await;
    prepare_bare_mapping(
        &db,
        (request.request_id, request.admin_operation_id),
        &rejected_receipt(&request),
    )
    .await;
    for router in [on, off] {
        assert_bare_ack(
            post(router.clone(), "stream", chunk(0, b"original"), true).await,
            r#"{"status":"stored"}"#,
        )
        .await;
        disposition_error(
            post(router.clone(), "stream", chunk(0, b"changed"), true).await,
            409,
            "ADM_IDEMPOTENCY_CONFLICT",
            false,
        )
        .await;
        disposition_error(
            post(router, "stream", chunk(1, b"novel"), true).await,
            409,
            "ADM_PRECONDITION_FAILED",
            false,
        )
        .await;
    }
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM admin_control_stream_chunks WHERE request_id=$1")
            .bind(request.request_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(count, 1);
    db.close().await;
}

#[tokio::test]
async fn disposition_endpoint_phase2_validation_precedes_mapping_guard() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let allowlist = Phase2Allowlist::new(vec!["world.broadcast".into()]).unwrap();
    let app = bare_mapping_router(&db, true, allowlist.clone());
    let off = bare_mapping_router(&db, false, allowlist.clone());
    let key_id = "platform-admin-signer-1";
    let mut keys = signer::KeyRing::new(true);
    keys.add(
        signer::AdminKey::new(
            key_id.into(),
            ed25519_dalek::SigningKey::from_bytes(&[7; 32]),
            signer::Validity {
                not_before: 0,
                not_after: i64::MAX,
            },
        )
        .unwrap(),
    )
    .unwrap();
    let fixture: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/world.broadcast-valid.json"
    ))
    .unwrap();
    let mut envelope: signer::RequestEnvelope =
        serde_json::from_value(fixture["request"].clone()).unwrap();
    envelope.request_id = Uuid::now_v7();
    envelope.admin_operation_id = envelope.request_id;
    envelope.target.world_id = Some("world-a".into());
    envelope.actor.admin_id = Uuid::now_v7().to_string();
    let row = db
        .store()
        .with_phase2_allowlist(allowlist)
        .enqueue_phase2(envelope, vec![], &keys, key_id)
        .await
        .unwrap();
    // The legacy fixture route only provides the persisted original audit binding.
    bare_mapping_setup(
        &db,
        &app,
        game_hello(2, json!([{"operation":"world.broadcast","version":1}])),
        "global",
    )
    .await;
    poll_bare(&app).await;
    let valid = signed_result_for(
        row.request_id,
        row.admin_operation_id,
        "expired",
        Value::Null,
        Value::Null,
    );
    prepare_bare_mapping(&db, (row.request_id, row.admin_operation_id), &valid).await;
    let invalid = signed_result_for(
        row.request_id,
        Uuid::now_v7(),
        "expired",
        Value::Null,
        Value::Null,
    );
    disposition_error(
        post(app, "results", invalid, true).await,
        400,
        "ADM_INVALID_PARAMS",
        false,
    )
    .await;
    assert_eq!(
        db.store()
            .get(row.request_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        Status::Delivered
    );
    assert_bare_ack(
        post(off.clone(), "results", valid.clone(), true).await,
        r#"{"status":"recorded"}"#,
    )
    .await;
    let outcome: String = sqlx::query_scalar(
        "SELECT outcome FROM admin_control_deliveries WHERE logical_request_id=$1",
    )
    .bind(row.request_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(outcome, "ordinary_result");
    let error = json!({"code":"ADM_INTERNAL","message":"Command failed","retryable":false});
    for (result, status, code) in [
        (json!({"unexpected":true}), 400, "ADM_INVALID_PARAMS"),
        (Value::Null, 409, "ADM_IDEMPOTENCY_CONFLICT"),
    ] {
        let failed = signed_result_for(
            row.request_id,
            row.admin_operation_id,
            "failed",
            result,
            error.clone(),
        );
        disposition_error(
            post(off.clone(), "results", failed, true).await,
            status,
            code,
            false,
        )
        .await;
    }
    assert_bare_ack(
        post(off, "results", valid, true).await,
        r#"{"status":"recorded"}"#,
    )
    .await;
    db.close().await;
}

#[tokio::test]
async fn disposition_endpoint_flag_off_keeps_legacy_response_bytes() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let app = bare_mapping_router(&db, false, Phase2Allowlist::default());
    assert_bare_ack(
        post(app.clone(), "hello", hello_body(2), true).await,
        r#"{"status":"registered"}"#,
    )
    .await;
    assert_bare_ack(
        post(app.clone(), "channel", game_poll(2, 0), true).await,
        "[]",
    )
    .await;
    let request = request();
    db.store().enqueue(&request).await.unwrap();
    poll_bare(&app).await;
    let result = rejected_receipt(&request);
    let chunk = json!({"agent_id":"agent-a","owner_epoch":2,"request_id":request.request_id,
        "chunks":[{"index":0,"data":URL_SAFE_NO_PAD.encode(b"legacy")}]});
    for _ in 0..2 {
        assert_bare_ack(
            post(app.clone(), "stream", chunk.clone(), true).await,
            r#"{"status":"stored"}"#,
        )
        .await;
        assert_bare_ack(
            post(app.clone(), "results", result.clone(), true).await,
            r#"{"status":"recorded"}"#,
        )
        .await;
    }
    db.close().await;
}

#[tokio::test]
async fn disposition_endpoint_flag_off_channel_observes_admission_fence() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let app = bare_mapping_router(&db, false, Phase2Allowlist::default());
    bare_mapping_setup(&db, &app, hello_body(2), "global").await;
    let request = request();
    db.store().enqueue(&request).await.unwrap();
    for (draining, confirmed) in [(true, false), (false, true)] {
        sqlx::query(
            "UPDATE admin_control_admission SET draining=$1,activation_confirmed=$2,
             admission_generation=admission_generation+1",
        )
        .bind(draining)
        .bind(confirmed)
        .execute(&db.pool)
        .await
        .unwrap();
        disposition_error(
            post(app.clone(), "channel", game_poll(2, 0), true).await,
            403,
            "ADM_FORBIDDEN",
            false,
        )
        .await;
        assert_eq!(
            db.store()
                .get(request.request_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            Status::Queued
        );
    }
    db.close().await;
}

#[tokio::test]
async fn disposition_endpoint_flag_off_hello_revokes_persisted_negotiation() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let on = bare_mapping_router(&db, true, Phase2Allowlist::default());
    let off = bare_mapping_router(&db, false, Phase2Allowlist::default());
    bare_mapping_setup(&db, &off, hello_body(2), "global").await;
    sqlx::query("UPDATE admin_control_admission SET activation_confirmed=true")
        .execute(&db.pool)
        .await
        .unwrap();
    let offer = Some(("oteryn-admin-dispatch", DISPATCH_V1));
    let response = post_dispatch(on.clone(), "hello", hello_body(2), true, offer).await;
    assert_eq!(
        response.headers().get("oteryn-admin-dispatch").unwrap(),
        DISPATCH_V1
    );
    assert_bare_ack(
        post(off, "hello", hello_body(2), true).await,
        r#"{"status":"registered"}"#,
    )
    .await;
    disposition_error(
        post_dispatch(on, "channel", game_poll(2, 0), true, offer).await,
        403,
        "ADM_FORBIDDEN",
        false,
    )
    .await;
    db.close().await;
}

fn phase3_hello_operations() -> Vec<Value> {
    catalog::GAME_OPERATIONS
        .iter()
        .filter(|op| op.phase == 3)
        .map(|op| json!({"operation":op.name,"version":catalog::PHASE3_VERSION}))
        .collect()
}

#[test]
fn phase3_hello_skips_unless_allowlisted() {
    let operations = || {
        catalog::GAME_OPERATIONS
            .iter()
            .filter(|op| op.phase == 3)
            .flat_map(|op| {
                [1, 2].map(|version| HelloOperation {
                    operation: op.name.into(),
                    version,
                })
            })
            .collect::<Vec<_>>()
    };
    assert!(!operations().is_empty());
    assert!(
        advertised(operations(), &Phase2Allowlist::default(), false)
            .unwrap()
            .is_empty()
    );
    for op in catalog::GAME_OPERATIONS.iter().filter(|op| op.phase == 3) {
        let allowlist = Phase2Allowlist::new(vec![op.name.into()]).unwrap();
        let accepted = advertised(operations(), &allowlist, false).unwrap();
        assert_eq!(accepted.len(), 1, "{}", op.name);
        assert_eq!(accepted[0].operation, op.name);
        assert_eq!(accepted[0].operation_version, catalog::PHASE3_VERSION);
        let kind = match op.kind {
            signer::Kind::Command => Kind::Command,
            signer::Kind::Query => Kind::Query,
        };
        assert_eq!(accepted[0].kind, kind, "{}", op.name);
    }
    // Game phase-4 operations stay unknown to Platform.
    assert!(
        advertised(
            vec![HelloOperation {
                operation: "db.restore".into(),
                version: 1,
            }],
            &Phase2Allowlist::default(),
            false,
        )
        .is_err()
    );
}

#[tokio::test]
async fn postgres_phase3_hello_registers_only_allowlisted_operations() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let advertised = || async {
        sqlx::query_scalar::<_, Value>(
            "SELECT advertised_operations FROM admin_control_agents WHERE agent_id='agent-a'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap()
    };
    let mut operations = phase3_hello_operations();
    operations.push(json!({"operation":"admin.policy.get","version":1}));
    let response = post(
        app(db.pool.clone(), true),
        "hello",
        game_hello(2, json!(operations)),
        true,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        advertised().await,
        json!([{"operation":"admin.policy.get","operation_version":1,"kind":"query"}])
    );

    let command = catalog::GAME_OPERATIONS
        .iter()
        .find(|op| op.phase == 3 && op.kind == signer::Kind::Command)
        .unwrap();
    let query = catalog::GAME_OPERATIONS
        .iter()
        .find(|op| op.phase == 3 && op.kind == signer::Kind::Query)
        .unwrap();
    let allowlisted = router_with_phase2(
        db.pool.clone(),
        true,
        vec![AgentBinding {
            agent_id: "agent-a".into(),
            identity: Identity::san("urn:test:agent-a").unwrap(),
            allowed_worlds: vec!["world-a".into()],
            allowed_nodes: vec![],
            result_key: Some(result_key()),
        }],
        Phase2Allowlist::new(vec![command.name.into(), query.name.into()]).unwrap(),
    )
    .unwrap();
    let response = post(
        allowlisted.clone(),
        "hello",
        game_hello(3, json!(phase3_hello_operations())),
        true,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let expected: Vec<_> = catalog::GAME_OPERATIONS
        .iter()
        .filter(|op| op.name == command.name || op.name == query.name)
        .map(|op| {
            let kind = if op.kind == signer::Kind::Command {
                "command"
            } else {
                "query"
            };
            json!({"operation":op.name,"operation_version":catalog::PHASE3_VERSION,"kind":kind})
        })
        .collect();
    assert_eq!(advertised().await, json!(expected));
    // An advertised phase-3 query is never delivered.
    let read = request_for_target(query.name, Kind::Query, Some("world-a".into()));
    db.store().enqueue(&read).await.unwrap();
    let response = post(allowlisted.clone(), "channel", game_poll(3, 0), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await, json!([]));

    let phase4 = game_hello(4, json!([{"operation":"db.restore","version":1}]));
    assert_eq!(
        post(allowlisted, "hello", phase4, true).await.status(),
        StatusCode::BAD_REQUEST
    );
    let epoch: i64 = sqlx::query_scalar("SELECT owner_epoch FROM admin_control_agents")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(epoch, 3);
    db.close().await;
}

#[test]
fn activity_analytics_registers_only_behind_its_switch() -> Result<(), Box<dyn std::error::Error>> {
    let offered = || {
        Vec::from([1, 2].map(|version| HelloOperation {
            operation: "analytics.query".into(),
            version,
        }))
    };
    let versions = |phase2: &store::Phase2Allowlist| {
        advertised(offered(), phase2, false)
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|entry| entry.operation_version)
                    .collect::<Vec<_>>()
            })
            .map_err(|_| "hello refused")
    };
    let listed = store::Phase2Allowlist::new(vec!["analytics.query".into()])?;
    assert_eq!(versions(&store::Phase2Allowlist::default())?, [0; 0]);
    assert_eq!(versions(&listed)?, [1]);
    assert_eq!(versions(&listed.with_activity(true))?, [1, 2]);
    Ok(())
}

/// Bare-delivery recovery accepts the version that a named form fixes, and no other.
#[tokio::test]
async fn bare_recovery_finds_a_signed_activity_query_at_its_own_version() {
    use crate::control::recovery::{Error as RecoveryError, issuance::lookup_bare};
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let world = Uuid::now_v7().to_string();
    let route = format!("world/{world}");
    sqlx::query("INSERT INTO admin_control_admission VALUES ('staging',7,false,false)")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO admin_control_route_owners VALUES ('staging',$1,'agent-a',10)")
        .bind(&route)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO admin_control_agents
         (agent_id,build,catalog_digest,advertised_operations,served_worlds,served_nodes,owner_epoch)
         VALUES ('agent-a','fixture',decode(repeat('00',32),'hex'),'[]',ARRAY[$1::text],'{}',10)",
    )
    .bind(&world)
    .execute(&db.pool)
    .await
    .unwrap();
    for (version, found) in [(2, true), (1, false)] {
        let request = request_for_target("analytics.query", Kind::Query, Some(world.clone()));
        let id = request.request_id;
        let mut signed =
            dispatch::signed_request(&request.canonical_envelope, &request.signature).unwrap();
        signed["operation_version"] = json!(version);
        signed["params"] = json!({"query_id":"players_online","params":{},
            "from":"2026-11-05T00:00:00Z","to":"2026-11-07T00:00:00Z","grain":"day"});
        sqlx::query(
            "INSERT INTO admin_control_requests
             (request_id,admin_operation_id,operation,operation_version,kind,target,params,
              params_digest,dry_run,risk_class,actor,reason,approvals,issued_at,expires_at,nonce,
              signer_key_id,canonical_envelope,signature,status,agent_id,delivered_at)
             VALUES ($1,$1,'analytics.query',$2,'query',$3,$4,$5,false,'R2',$6,$7,'[]',$8,$9,$10,
              $11,$12,$13,'delivered','agent-a',$8)",
        )
        .bind(id)
        .bind(version)
        .bind(&signed["target"])
        .bind(&signed["params"])
        .bind(&request.params_digest)
        .bind(request.actor)
        .bind(&request.reason)
        .bind(request.issued_at)
        .bind(request.expires_at)
        .bind(&request.nonce)
        .bind(&request.signer_key_id)
        .bind(signer::adm_x1_signing_bytes(&signed).unwrap())
        .bind(&request.signature)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO audit_log (action,target,before,after,request_id)
             VALUES ('admin.control.transition',$1,'{\"status\":\"queued\"}',
             '{\"status\":\"delivered\",\"owner_epoch\":10}',$2)",
        )
        .bind(id.to_string())
        .bind(id)
        .execute(&db.pool)
        .await
        .unwrap();
        let signing: Uuid = sqlx::query_scalar(
            "INSERT INTO audit_log (action,target,actor,request_id,before,after)
             VALUES ('admin.control.phase2.signed',$1,$2,$3,'null','null') RETURNING id",
        )
        .bind(id.to_string())
        .bind(request.actor)
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        let mut tx = db.pool.begin().await.unwrap();
        let issuance = lookup_bare(&mut tx, "staging", id, false).await;
        tx.rollback().await.unwrap();
        if found {
            let issuance = issuance.unwrap();
            assert_eq!(issuance.signing_event, Some(signing));
            assert_eq!(issuance.route, route);
        } else {
            assert!(matches!(issuance, Err(RecoveryError::Missing)));
        }
    }
    db.close().await;
}
