use super::{
    Error,
    config::{self, Config, Settings},
    configured_router_from, store,
    wire::{self, Action, Empty, Envelope, HostError, HostState, Receipt, ReceiptStatus},
};
use crate::{
    rbac::{Authorizer, CheckContext},
    web::{self, PanelConfig, PortalIdentity, StaffIdentity, StaffSession},
};
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use oteryn_internal_api::guard::{Identity, VerifiedClient};
use oteryn_web::{ratelimit::RateLimiter, session::BrowserSession};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::{
    collections::HashMap, io::Write, net::SocketAddr, os::unix::fs::OpenOptionsExt, sync::Arc,
};
use tower::ServiceExt;
use uuid::Uuid;

mod transitions;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const OPS_SEED: u8 = 31;
const SUPERVISOR_SEED: u8 = 41;
const RELAY: &str = "relay.host.test";

fn seed_file(seed: u8) -> TestResult<String> {
    let path = std::env::temp_dir().join(format!("host-lifecycle-{}", Uuid::now_v7()));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?
        .write_all(&[seed; 32])?;
    Ok(path.to_str().ok_or("temporary path")?.to_owned())
}

fn settings_map() -> TestResult<HashMap<&'static str, String>> {
    let supervisor = SigningKey::from_bytes(&[SUPERVISOR_SEED; 32]);
    Ok(HashMap::from([
        (config::ENABLED, "true".to_owned()),
        ("OTERYN_ENV", "testing".to_owned()),
        ("APP_ENV", "testing".to_owned()),
        (config::HOST_ID, "host-test".to_owned()),
        (config::NODE_ID, "node-test".to_owned()),
        (config::RELAY_SAN, RELAY.to_owned()),
        (config::OPS_KEY_FILE, seed_file(OPS_SEED)?),
        (config::OPS_KEY_ID, "test-ops".to_owned()),
        (config::OPS_KEY_NOT_BEFORE, "0".to_owned()),
        (config::OPS_KEY_NOT_AFTER, "9999999999".to_owned()),
        (
            config::RECEIPT_PUBLIC_KEY,
            URL_SAFE_NO_PAD.encode(supervisor.verifying_key().as_bytes()),
        ),
        (config::RECEIPT_KEY_ID, "test-supervisor".to_owned()),
        (config::RECEIPT_KEY_NOT_BEFORE, "0".to_owned()),
        (config::RECEIPT_KEY_NOT_AFTER, "9999999999".to_owned()),
    ]))
}

fn config_of(map: &HashMap<&'static str, String>) -> Config {
    Config::from_lookup(&|key| map.get(key).cloned())
}

fn ready(config: &Config) -> TestResult<&Settings> {
    Ok(config.ready().ok_or("settings not accepted")?)
}

fn direct_start() -> TestResult<Envelope> {
    let vector: Value = serde_json::from_str(include_str!("fixtures/start-valid.json"))?;
    let mut envelope: Envelope = serde_json::from_value(vector["envelope"].clone())?;
    envelope.controls.approvals.clear();
    envelope.controls.preview_digest = None;
    Ok(envelope)
}

#[test]
fn published_vectors_are_byte_compatible() -> TestResult {
    let keys: Value = serde_json::from_str(include_str!("fixtures/test-keys.json"))?;
    let public: [u8; 32] = URL_SAFE_NO_PAD
        .decode(keys["ops_public_key"].as_str().ok_or("public key")?)?
        .try_into()
        .map_err(|_| "public key length")?;
    let public = VerifyingKey::from_bytes(&public)?;
    let signing =
        SigningKey::from_bytes(&[u8::try_from(keys["ops_seed_byte"].as_u64().ok_or("seed")?)?; 32]);
    for source in [
        include_str!("fixtures/start-valid.json"),
        include_str!("fixtures/status-valid.json"),
    ] {
        let vector: Value = serde_json::from_str(source)?;
        let envelope: Envelope = serde_json::from_value(vector["envelope"].clone())?;
        assert_eq!(serde_json::to_value(&envelope)?, vector["envelope"]);
        assert!(wire::signature_valid(
            &envelope,
            &envelope.signature,
            &public
        ));
        let mut signed = envelope.clone();
        signed.signature = String::new();
        wire::sign(&mut signed, &signing)?;
        assert_eq!(signed.signature, envelope.signature);
        let mut tampered = envelope.clone();
        tampered.seq += 1;
        assert!(!wire::signature_valid(
            &tampered,
            &tampered.signature,
            &public
        ));
    }
    Ok(())
}

#[test]
fn published_receipt_vectors_decode_only_when_valid() -> TestResult {
    let keys: Value = serde_json::from_str(include_str!("fixtures/test-keys.json"))?;
    let public: [u8; 32] = URL_SAFE_NO_PAD
        .decode(keys["receipt_public_key"].as_str().ok_or("public key")?)?
        .try_into()
        .map_err(|_| "public key length")?;
    let public = VerifyingKey::from_bytes(&public)?;
    for source in [
        include_str!("fixtures/receipt-succeeded-valid.json"),
        include_str!("fixtures/receipt-rejected-expired-valid.json"),
        include_str!("fixtures/receipt-rejected-replay-valid.json"),
        include_str!("fixtures/receipt-rejected-out-of-order-valid.json"),
        include_str!("fixtures/receipt-rejected-without-last-seq-invalid.json"),
        include_str!("fixtures/receipt-succeeded-with-last-seq-invalid.json"),
        include_str!("fixtures/receipt-ops-key-invalid.json"),
    ] {
        let vector: Value = serde_json::from_str(source)?;
        let decoded = wire::decode_receipt(&serde_json::to_vec(&vector["receipt"])?);
        let answer = match &decoded {
            None => "invalid-params",
            Some((receipt, value))
                if !wire::signature_valid(value, &receipt.signature, &public) =>
            {
                "bad-signature"
            }
            Some(_) => "valid",
        };
        assert_eq!(vector["expected"], answer, "{source}");
    }
    // A refusal must agree with the sequence it names and with its own error.
    let replay: Value =
        serde_json::from_str(include_str!("fixtures/receipt-rejected-replay-valid.json"))?;
    for (member, value) in [
        ("last_consumed_seq", json!(6)),
        ("last_consumed_seq", Value::Null),
        ("last_consumed_seq", json!(wire::MAX_NUMBER + 1)),
        ("error", Value::Null),
        ("error", json!("busy")),
        ("error", json!("out-of-order")),
        ("state", json!("running")),
        ("safe_point", json!("reconciled")),
    ] {
        let mut changed = replay["receipt"].clone();
        changed[member] = value;
        assert!(
            wire::decode_receipt(&serde_json::to_vec(&changed)?).is_none(),
            "{changed}"
        );
    }
    Ok(())
}

#[test]
fn a_direct_command_has_no_approver_and_start_needs_its_controls() -> TestResult {
    let envelope = direct_start()?;
    assert!(wire::is_direct(&envelope));
    let mut self_approved = envelope.clone();
    self_approved.controls.approvals.push(wire::Approval {
        admin_id: envelope.controls.requester.clone(),
        approval_id: "approval-self".into(),
        approved_at: envelope.not_before,
    });
    assert!(!wire::is_direct(&self_approved));
    let mut no_step_up = envelope.clone();
    no_step_up.controls.step_up_at = None;
    assert!(!wire::is_direct(&no_step_up));
    let mut wrong_node = envelope.clone();
    wrong_node.controls.target_confirmation = Some("node-other".into());
    assert!(!wire::is_direct(&wrong_node));
    // A transition without its drain receipt, and verbs outside this slice, do not decode.
    let mut other = serde_json::to_value(&envelope)?;
    other["action"]["verb"] = "stop".into();
    assert!(serde_json::from_value::<Envelope>(other).is_err());
    assert!(Action::parse("deploy").is_none());
    assert_eq!(Action::parse("status"), Some(Action::Status(Empty {})));
    Ok(())
}

#[test]
fn settings_are_required_together_and_production_refuses() -> TestResult {
    let map = settings_map()?;
    assert!(config_of(&map).ready().is_some());
    let mut off = map.clone();
    off.remove(config::ENABLED);
    assert!(matches!(config_of(&off), Config::Disabled));
    for (key, value) in [("OTERYN_ENV", "production"), ("APP_ENV", "production")] {
        let mut production = map.clone();
        production.insert(key, value.into());
        assert!(matches!(config_of(&production), Config::Refused), "{key}");
    }
    for key in map.keys().filter(|key| **key != config::ENABLED) {
        let mut missing = map.clone();
        missing.remove(key);
        assert!(matches!(config_of(&missing), Config::Refused), "{key}");
    }
    let mut shared = map.clone();
    shared.insert("PORTAL_ADMIN_CONTROL_SIGNER_KEY_FILE", seed_file(OPS_SEED)?);
    assert!(matches!(config_of(&shared), Config::Refused));
    for (key, value) in [
        ("OTERYN_GATEWAY_SAN", RELAY.to_owned()),
        (
            "PORTAL_CHARACTER_COMMAND_IDENTITIES",
            format!(r#"{{"{RELAY}":[]}}"#),
        ),
        (
            "PORTAL_ADMIN_CONTROL_AGENTS_JSON",
            format!(r#"[{{"identity":{{"san":"{RELAY}"}}}}]"#),
        ),
    ] {
        let mut peer = map.clone();
        peer.insert(key, value);
        assert!(matches!(config_of(&peer), Config::Refused), "{key}");
    }
    let mut admin_id = map.clone();
    admin_id.insert(config::OPS_KEY_ID, "platform-admin-signer-1".into());
    assert!(matches!(config_of(&admin_id), Config::Refused));
    Ok(())
}

async fn post(
    routes: &Router,
    san: &str,
    path: &str,
    body: impl Into<String>,
) -> TestResult<(StatusCode, String)> {
    let response = routes
        .clone()
        .layer(Extension(VerifiedClient::from_verified_tls13_http11(
            Identity::dns_san(san)?,
        )))
        .oneshot(
            Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(body.into()))?,
        )
        .await?;
    let status = response.status();
    let body = to_bytes(response.into_body(), wire::MAX_FRAME).await?;
    Ok((status, String::from_utf8(body.to_vec())?))
}

const PENDING: &str = "/internal/v1/host-commands/pending";
const RECEIPTS: &str = "/internal/v1/host-commands/receipts";
const OWN_HOST: &str = r#"{"host_id":"host-test"}"#;

fn lazy_pool() -> TestResult<PgPool> {
    Ok(PgPoolOptions::new().connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")?)
}

fn router(map: &HashMap<&'static str, String>, pool: PgPool) -> TestResult<Router> {
    let mut map = map.clone();
    map.insert("OTERYN_ADMIN_PANEL", "true".into());
    map.insert("OTERYN_ADMIN_HOST", "staff.test".into());
    configured_router_from(pool, &|key| map.get(key).cloned()).map_err(|e| e.to_string().into())
}

#[tokio::test]
async fn flag_off_has_no_routes_and_the_relay_routes_refuse_outsiders() -> TestResult {
    let map = settings_map()?;
    let mut off = map.clone();
    off.remove(config::ENABLED);
    let disabled = router(&off, lazy_pool()?)?;
    for path in [PENDING, RECEIPTS, "/en/admin/console/host"] {
        let (status, _) = post(&disabled, RELAY, path, OWN_HOST).await?;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    let enabled = router(&map, lazy_pool()?)?;
    for path in [PENDING, RECEIPTS] {
        let (status, _) = post(&enabled, "other.host.test", path, OWN_HOST).await?;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let (status, _) = post(&enabled, RELAY, PENDING, r#"{"host_id":"host-other"}"#).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = post(
        &enabled,
        RELAY,
        PENDING,
        r#"{"host_id":"host-test","verb":"stop"}"#,
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let mut production = map.clone();
    production.insert("OTERYN_ENV", "production".into());
    let production = router(&production, lazy_pool()?)?;
    for path in [PENDING, RECEIPTS] {
        let (status, _) = post(&production, RELAY, path, OWN_HOST).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
    }
    Ok(())
}

struct Db {
    _guard: oteryn_db::test_support::GlobalLockGuard,
    root: PgPool,
    pool: PgPool,
    schema: String,
}

impl Db {
    async fn open() -> TestResult<Option<Self>> {
        let (Ok(url), Some(guard)) = (
            std::env::var("PORTAL_TEST_DATABASE_URL"),
            oteryn_db::test_support::global_lock_guard().await?,
        ) else {
            eprintln!("SKIPPED: PORTAL_TEST_DATABASE_URL is not set");
            return Ok(None);
        };
        let root = PgPool::connect(&url).await?;
        let schema = format!("host_lifecycle_{}", Uuid::now_v7().simple());
        oteryn_db::test_support::create_fixture_schema(&root, &schema).await?;
        let search_path = schema.clone();
        let pool = PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(search_path)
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

    async fn account(&self, admin: bool) -> TestResult<CheckContext> {
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,email_verified_at,password_hash,status,locale)
             VALUES ($1,now(),'fixture','active','en') RETURNING id",
        )
        .bind(format!("{}@example.test", Uuid::now_v7().simple()))
        .fetch_one(&self.pool)
        .await?;
        if admin {
            sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
                .bind(account)
                .execute(&self.pool)
                .await?;
        }
        Ok(CheckContext {
            account,
            require_staff_mfa: true,
            mfa_verified: true,
            session_proof: Some(crate::test_staff::proof(&self.pool, account).await?),
        })
    }

    async fn step_up(&self, context: CheckContext) -> TestResult {
        let proof = context.session_proof.ok_or("session")?;
        sqlx::query(
            "UPDATE web_sessions SET data=data || jsonb_build_object('admin_control_step_up',
               jsonb_build_object('account',$2::text,
                 'step_up_at',floor(extract(epoch FROM clock_timestamp()))::bigint))
             WHERE id_hash=$1",
        )
        .bind(proof.session_hash.as_slice())
        .bind(context.account.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn request(
        &self,
        settings: &Settings,
        context: CheckContext,
        action: Action,
        confirmation: Option<&str>,
    ) -> Result<String, Error> {
        let authority = Authorizer::new(
            self.pool.clone(),
            PortalIdentity::configured_from(self.pool.clone(), &|_| None),
        );
        store::request(
            &self.pool,
            &authority,
            context,
            settings,
            store::Request {
                action,
                reason: "maintenance window",
                confirmation,
            },
        )
        .await
    }

    async fn collect(&self, settings: &Settings) -> TestResult<Envelope> {
        let body = store::pending(&self.pool, settings)
            .await?
            .ok_or("no command")?;
        Ok(serde_json::from_str(&body)?)
    }

    /// End a signed command's admission lifetime but not its execution time.
    async fn lapse_admission(&self) -> TestResult {
        sqlx::query(
            "UPDATE admin_host_lifecycle_commands
                SET expires_at=floor(extract(epoch FROM clock_timestamp()))::bigint-1
              WHERE state='pending'",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn audit_count(&self, action: &str) -> TestResult<i64> {
        Ok(
            sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action=$1")
                .bind(action)
                .fetch_one(&self.pool)
                .await?,
        )
    }

    async fn state_of(&self, envelope: &Envelope) -> TestResult<String> {
        Ok(sqlx::query_scalar(
            "SELECT state FROM admin_host_lifecycle_commands WHERE command_id=$1",
        )
        .bind(&envelope.command_id)
        .fetch_one(&self.pool)
        .await?)
    }

    async fn consumed(&self) -> TestResult<i64> {
        Ok(
            sqlx::query_scalar("SELECT consumed_seq FROM admin_host_lifecycle_hosts")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    async fn poll(&self, settings: &Settings) -> TestResult<String> {
        Ok(store::pending(&self.pool, settings)
            .await?
            .ok_or("no command")?)
    }

    /// Sign a `status`, withdraw it unanswered and sign the next one, which
    /// reuses its number. Returns both envelopes as served.
    async fn withdraw_and_reuse(
        &self,
        settings: &Settings,
        context: CheckContext,
    ) -> TestResult<(String, String)> {
        self.request(settings, context, STATUS, None).await?;
        let first = self.poll(settings).await?;
        let envelope: Envelope = serde_json::from_str(&first)?;
        self.lapse().await?;
        self.withdraw(settings, context, &envelope.command_id)
            .await?;
        self.request(settings, context, STATUS, None).await?;
        let second = self.poll(settings).await?;
        Ok((first, second))
    }

    async fn latest_state(&self) -> TestResult<String> {
        Ok(sqlx::query_scalar(
            "SELECT state FROM admin_host_lifecycle_commands
              ORDER BY requested_at DESC,command_id DESC LIMIT 1",
        )
        .fetch_one(&self.pool)
        .await?)
    }

    async fn withdraw(
        &self,
        settings: &Settings,
        context: CheckContext,
        command_id: &str,
    ) -> Result<(), Error> {
        let authority = Authorizer::new(
            self.pool.clone(),
            PortalIdentity::configured_from(self.pool.clone(), &|_| None),
        );
        store::withdraw(&self.pool, &authority, context, settings, command_id).await
    }

    /// Move a signed command past its lifetime without waiting.
    async fn lapse(&self) -> TestResult {
        sqlx::query("UPDATE admin_host_lifecycle_commands SET expires_at=0 WHERE state='pending'")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema).await?;
        Ok(())
    }
}

const START: Action = Action::Start(Empty {});
const STATUS: Action = Action::Status(Empty {});

fn receipt(
    envelope: &Envelope,
    status: ReceiptStatus,
    error: Option<HostError>,
    seed: u8,
) -> TestResult<String> {
    receipt_at(
        envelope,
        status,
        error,
        seed,
        HostState::Running,
        envelope.not_before,
    )
}

fn receipt_at(
    envelope: &Envelope,
    status: ReceiptStatus,
    error: Option<HostError>,
    seed: u8,
    state: HostState,
    recorded_at: u64,
) -> TestResult<String> {
    sign_receipt(
        Receipt {
            contract: wire::CONTRACT.into(),
            command_id: envelope.command_id.clone(),
            host_id: envelope.host_id.clone(),
            node_id: envelope.node_id.clone(),
            seq: envelope.seq,
            request_digest: wire::request_digest(envelope)?,
            status,
            state,
            safe_point: wire::SafePoint::Reconciled,
            error,
            audit_id: "audit-test".into(),
            impact: None,
            last_consumed_seq: None,
            recorded_at,
            signer_key_id: "test-supervisor".into(),
            signature: String::new(),
        },
        seed,
    )
}

fn sign_receipt(mut receipt: Receipt, seed: u8) -> TestResult<String> {
    let signature = SigningKey::from_bytes(&[seed; 32]).sign(&wire::signed_bytes(&receipt)?);
    receipt.signature = URL_SAFE_NO_PAD.encode(signature.to_bytes());
    Ok(serde_json::to_string(&receipt)?)
}

/// The host's refusal before admission: nothing ran, `last` is what it consumed.
fn refusal(envelope: &Envelope, error: HostError, last: u64) -> TestResult<String> {
    let (mut receipt, _) = wire::decode_receipt(
        receipt(
            envelope,
            ReceiptStatus::Failed,
            Some(error),
            SUPERVISOR_SEED,
        )?
        .as_bytes(),
    )
    .ok_or("receipt")?;
    receipt.status = ReceiptStatus::Rejected;
    receipt.state = HostState::Unknown;
    receipt.safe_point = wire::SafePoint::BeforeEffect;
    receipt.last_consumed_seq = Some(last);
    sign_receipt(receipt, SUPERVISOR_SEED)
}

#[tokio::test]
async fn a_command_is_signed_once_and_its_receipt_is_idempotent() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let map = settings_map()?;
    let config = config_of(&map);
    let settings = ready(&config)?;
    let admin = db.account(true).await?;
    let outsider = db.account(false).await?;

    assert!(matches!(
        db.request(settings, outsider, STATUS, None).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        db.request(settings, admin, START, Some("node-test")).await,
        Err(Error::StepUp)
    ));
    db.step_up(admin).await?;
    assert!(matches!(
        db.request(settings, admin, START, Some("node-other")).await,
        Err(Error::Confirmation)
    ));
    assert!(store::pending(&db.pool, settings).await?.is_none());

    db.request(settings, admin, START, Some("node-test"))
        .await?;
    let first = store::pending(&db.pool, settings)
        .await?
        .ok_or("no command")?;
    assert_eq!(
        store::pending(&db.pool, settings).await?.as_ref(),
        Some(&first)
    );
    let envelope: Envelope = serde_json::from_str(&first)?;
    assert_eq!(envelope.seq, 1);
    assert_eq!(envelope.environment, wire::Environment::Test);
    assert_eq!(envelope.expires_at - envelope.not_before, 120);
    assert!(wire::is_direct(&envelope));
    assert!(wire::signature_valid(
        &envelope,
        &envelope.signature,
        &settings.ops_key.verifying_key()
    ));

    let good = receipt(&envelope, ReceiptStatus::Succeeded, None, SUPERVISOR_SEED)?;
    let forged = receipt(&envelope, ReceiptStatus::Succeeded, None, OPS_SEED)?;
    assert!(matches!(
        store::receive(&db.pool, settings, forged.as_bytes()).await,
        Err(Error::Malformed)
    ));
    let mut expired_key = map.clone();
    expired_key.insert(config::RECEIPT_KEY_NOT_AFTER, "1".into());
    let expired_key = config_of(&expired_key);
    assert!(matches!(
        store::receive(&db.pool, ready(&expired_key)?, good.as_bytes()).await,
        Err(Error::Malformed)
    ));
    let early = receipt(&envelope, ReceiptStatus::Accepted, None, SUPERVISOR_SEED)?;
    assert!(matches!(
        store::receive(&db.pool, settings, early.as_bytes()).await,
        Err(Error::Mismatch)
    ));
    let mut other_host = envelope.clone();
    other_host.host_id = "host-other".into();
    let other_host = receipt(&other_host, ReceiptStatus::Succeeded, None, SUPERVISOR_SEED)?;
    assert!(matches!(
        store::receive(&db.pool, settings, other_host.as_bytes()).await,
        Err(Error::Denied)
    ));
    let mut other_digest = envelope.clone();
    other_digest.controls.reason = "another reason".into();
    let unbound = receipt(
        &other_digest,
        ReceiptStatus::Succeeded,
        None,
        SUPERVISOR_SEED,
    )?;
    assert!(matches!(
        store::receive(&db.pool, settings, unbound.as_bytes()).await,
        Err(Error::Mismatch)
    ));

    store::receive(&db.pool, settings, good.as_bytes()).await?;
    store::receive(&db.pool, settings, good.as_bytes()).await?;
    let conflicting = receipt(&envelope, ReceiptStatus::Failed, None, SUPERVISOR_SEED)?;
    assert!(matches!(
        store::receive(&db.pool, settings, conflicting.as_bytes()).await,
        Err(Error::Conflict)
    ));
    assert!(store::pending(&db.pool, settings).await?.is_none());
    let overview = store::overview(&db.pool, &settings.host_id, &settings.node_id).await?;
    assert_eq!(
        overview.observed.map(|(state, _)| state).as_deref(),
        Some("running")
    );
    let audited: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_log WHERE action LIKE 'admin.host.%' ORDER BY action",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(
        audited,
        [
            "admin.host.command.receipt",
            "admin.host.command.requested",
            "admin.host.command.signed"
        ]
    );
    db.close().await
}

#[tokio::test]
async fn expiry_withdrawal_and_rejection_keep_the_sequence_honest() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&settings_map()?);
    let settings = ready(&config)?;
    let admin = db.account(true).await?;

    // A refused command consumes nothing; the refusal names what the host consumed.
    for (error, next) in [(HostError::Expired, 1), (HostError::Replay, 2)] {
        db.request(settings, admin, STATUS, None).await?;
        let envelope = db.collect(settings).await?;
        assert_eq!(envelope.seq, 1);
        let rejected = refusal(&envelope, error, next - 1)?;
        store::receive(&db.pool, settings, rejected.as_bytes()).await?;
        let consumed: i64 =
            sqlx::query_scalar("SELECT consumed_seq FROM admin_host_lifecycle_hosts")
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(consumed + 1, i64::try_from(next)?);
    }

    db.step_up(admin).await?;
    db.request(settings, admin, START, Some("node-test"))
        .await?;
    let start = store::pending(&db.pool, settings)
        .await?
        .ok_or("no command")?;
    let start_envelope: Envelope = serde_json::from_str(&start)?;
    db.lapse_admission().await?;
    // Still served, still open, and not yet withdrawable.
    assert_eq!(
        store::pending(&db.pool, settings).await?.as_ref(),
        Some(&start)
    );
    assert!(matches!(
        db.request(settings, admin, START, Some("node-test")).await,
        Err(Error::Busy)
    ));
    assert!(matches!(
        db.withdraw(settings, admin, &start_envelope.command_id)
            .await,
        Err(Error::NotWithdrawable)
    ));
    db.lapse().await?;
    assert_eq!(
        store::pending(&db.pool, settings).await?.as_ref(),
        Some(&start)
    );
    assert_eq!(db.audit_count("admin.host.command.expired").await?, 0);
    db.withdraw(settings, admin, &start_envelope.command_id)
        .await?;
    assert_eq!(db.audit_count("admin.host.command.withdrawn").await?, 1);
    assert!(store::pending(&db.pool, settings).await?.is_none());
    assert!(matches!(
        db.request(settings, admin, START, Some("node-test")).await,
        Err(Error::Unresolved)
    ));
    db.request(settings, admin, STATUS, None).await?;
    let status = db.collect(settings).await?;
    // The withdrawal consumed nothing.
    assert_eq!(status.seq, start_envelope.seq);
    let done = receipt(&status, ReceiptStatus::Succeeded, None, SUPERVISOR_SEED)?;
    store::receive(&db.pool, settings, done.as_bytes()).await?;
    db.request(settings, admin, START, Some("node-test"))
        .await?;

    // Authority lost before collection: nothing is signed.
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(admin.account)
        .execute(&db.pool)
        .await?;
    assert!(store::pending(&db.pool, settings).await?.is_none());
    let state: String = sqlx::query_scalar(
        "SELECT state FROM admin_host_lifecycle_commands ORDER BY requested_at DESC,command_id DESC LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(state, "withdrawn");
    db.close().await
}

#[tokio::test]
async fn concurrent_starts_leave_one_open_command() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&settings_map()?);
    let settings = ready(&config)?;
    let first = db.account(true).await?;
    let second = db.account(true).await?;
    db.step_up(first).await?;
    db.step_up(second).await?;
    let (a, b) = tokio::join!(
        db.request(settings, first, START, Some("node-test")),
        db.request(settings, second, START, Some("node-test")),
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    assert!(matches!(a.and(b), Err(Error::Busy)));
    db.close().await
}

#[derive(Clone)]
struct Staff(Uuid, PgPool);

const MFA_KEY_BYTE: u8 = 0x13;

impl StaffSession for Staff {
    async fn resolve(&self, session: &BrowserSession) -> Option<StaffIdentity> {
        crate::test_staff_authenticate(&self.1, session, self.0)
            .await
            .ok()?;
        Some(StaffIdentity {
            account: self.0,
            mfa_satisfied: true,
        })
    }
}

fn page_app(db: &Db, config: Arc<Config>, account: Uuid) -> Router {
    let lookup =
        |key: &str| (key == "OTERYN_MFA_KEY").then(|| format!("{MFA_KEY_BYTE:02x}").repeat(32));
    web::guarded(
        crate::console::host_lifecycle::routes(db.pool.clone(), (*config).clone(), &lookup),
        db.pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Staff(account, db.pool.clone()),
        PortalIdentity::configured_from(db.pool.clone(), &|_| None),
        crate::rbac::Permission::ManageHostLifecycle,
    )
    .layer(Extension(ConnectInfo(SocketAddr::from((
        [127, 0, 0, 1],
        12345,
    )))))
    .layer(Extension(RateLimiter::new(db.pool.clone())))
}

#[tokio::test]
async fn the_page_renders_in_both_languages_and_records_a_request() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = Arc::new(config_of(&settings_map()?));
    let admin = db.account(true).await?;
    let app = page_app(&db, config.clone(), admin.account);
    let mut cookie = String::new();
    let mut csrf = String::new();
    for (lang, title, unknown) in [
        ("en", "Game host", "No recent signed report"),
        ("pl", "Host gry", "Brak świeżego podpisanego raportu"),
    ] {
        let mut request =
            Request::get(format!("/{lang}/admin/console/host")).header("host", "staff.test");
        if !cookie.is_empty() {
            request = request.header("cookie", &cookie);
        }
        let response = app.clone().oneshot(request.body(Body::empty())?).await?;
        assert_eq!(response.status(), StatusCode::OK, "{lang}");
        if let Some(value) = response.headers().get("set-cookie") {
            cookie = value
                .to_str()?
                .split(';')
                .next()
                .ok_or("cookie")?
                .to_owned();
        }
        let body = to_bytes(response.into_body(), 1 << 20).await?;
        let html = std::str::from_utf8(&body)?;
        assert!(html.contains(title) && html.contains(unknown), "{lang}");
        // Without a fresh step-up only the confirmation form is offered.
        assert!(html.contains("/admin/console/host/step-up"), "{lang}");
        assert!(!html.contains("name=\"confirmation\""), "{lang}");
        csrf = html
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .ok_or("csrf")?
            .to_owned();
    }
    let response = app
        .oneshot(
            Request::post("/en/admin/console/host")
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .header("x-csrf-token", &csrf)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("verb=status&reason=routine+check"))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let outsider = db.account(false).await?;
    let denied = page_app(&db, config, outsider.account)
        .oneshot(
            Request::get("/en/admin/console/host")
                .header("host", "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    db.close().await
}

#[tokio::test]
async fn an_unanswered_envelope_is_served_again_and_takes_a_late_receipt() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&settings_map()?);
    let settings = ready(&config)?;
    let admin = db.account(true).await?;
    db.request(settings, admin, STATUS, None).await?;
    let first = store::pending(&db.pool, settings)
        .await?
        .ok_or("no command")?;
    let envelope: Envelope = serde_json::from_str(&first)?;
    // Set back for a host clock that runs behind.
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(&db.pool)
            .await?;
    assert!(i64::try_from(envelope.not_before)? <= now - 5);
    assert_eq!(envelope.expires_at - envelope.not_before, 120);

    db.lapse().await?;
    assert_eq!(
        store::pending(&db.pool, settings).await?.as_ref(),
        Some(&first)
    );
    let overview = store::overview(&db.pool, &settings.host_id, &settings.node_id).await?;
    assert!(overview.open);
    assert_eq!(
        overview.history.first().map(|row| row.state.as_str()),
        Some("unanswered")
    );
    assert_eq!(
        overview.withdrawable.as_deref(),
        Some(envelope.command_id.as_str())
    );
    assert!(matches!(
        db.request(settings, admin, STATUS, None).await,
        Err(Error::Busy)
    ));

    let done = receipt(&envelope, ReceiptStatus::Succeeded, None, SUPERVISOR_SEED)?;
    store::receive(&db.pool, settings, done.as_bytes()).await?;
    assert_eq!(db.latest_state().await?, "final");
    assert!(store::pending(&db.pool, settings).await?.is_none());
    db.request(settings, admin, STATUS, None).await?;
    assert_eq!(db.collect(settings).await?.seq, envelope.seq + 1);
    db.close().await
}

#[tokio::test]
async fn two_polls_at_once_sign_one_envelope() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&settings_map()?);
    let settings = ready(&config)?;
    let admin = db.account(true).await?;
    db.request(settings, admin, STATUS, None).await?;
    let (a, b) = tokio::join!(
        store::pending(&db.pool, settings),
        store::pending(&db.pool, settings),
    );
    let a = a?.ok_or("no command")?;
    assert_eq!(b?.as_ref(), Some(&a));
    assert_eq!(db.audit_count("admin.host.command.signed").await?, 1);
    db.close().await
}

#[tokio::test]
async fn a_receipt_from_the_future_does_not_hide_the_reported_state() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&settings_map()?);
    let settings = ready(&config)?;
    let admin = db.account(true).await?;
    for (state, ahead) in [(HostState::Running, 0), (HostState::Stopped, 10_000)] {
        db.request(settings, admin, STATUS, None).await?;
        let envelope = db.collect(settings).await?;
        let body = receipt_at(
            &envelope,
            ReceiptStatus::Succeeded,
            None,
            SUPERVISOR_SEED,
            state,
            envelope.not_before + ahead,
        )?;
        store::receive(&db.pool, settings, body.as_bytes()).await?;
    }
    let overview = store::overview(&db.pool, &settings.host_id, &settings.node_id).await?;
    assert_eq!(
        overview.observed.map(|(state, _)| state).as_deref(),
        Some("running")
    );

    // A newer report that arrived before its own time stays ignored once the
    // clock has caught up with it.
    db.request(settings, admin, STATUS, None).await?;
    let envelope = db.collect(settings).await?;
    let body = receipt_at(
        &envelope,
        ReceiptStatus::Succeeded,
        None,
        SUPERVISOR_SEED,
        HostState::Stopped,
        envelope.not_before + 5,
    )?;
    store::receive(&db.pool, settings, body.as_bytes()).await?;
    for (lead, expected) in [(31, "running"), (30, "stopped")] {
        sqlx::query(
            "UPDATE admin_host_lifecycle_receipts SET received_at=recorded_at-$2
              WHERE command_id=$1",
        )
        .bind(&envelope.command_id)
        .bind(i64::from(lead))
        .execute(&db.pool)
        .await?;
        let overview = store::overview(&db.pool, &settings.host_id, &settings.node_id).await?;
        assert_eq!(
            overview.observed.map(|(state, _)| state).as_deref(),
            Some(expected),
            "{lead}"
        );
    }
    db.close().await
}

#[tokio::test]
async fn a_withdrawn_command_takes_its_receipt_before_its_number_is_reused() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&settings_map()?);
    let settings = ready(&config)?;
    let admin = db.account(true).await?;
    db.request(settings, admin, STATUS, None).await?;
    let envelope = db.collect(settings).await?;
    db.lapse().await?;
    db.withdraw(settings, admin, &envelope.command_id).await?;
    assert!(store::pending(&db.pool, settings).await?.is_none());

    let done = receipt(&envelope, ReceiptStatus::Succeeded, None, SUPERVISOR_SEED)?;
    store::receive(&db.pool, settings, done.as_bytes()).await?;
    assert_eq!(db.state_of(&envelope).await?, "final");
    assert_eq!(db.consumed().await?, i64::try_from(envelope.seq)?);
    db.request(settings, admin, STATUS, None).await?;
    assert_eq!(db.collect(settings).await?.seq, envelope.seq + 1);
    db.close().await
}

#[tokio::test]
async fn a_withdrawn_envelope_is_offered_again_and_its_receipt_closes_the_next() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&settings_map()?);
    let settings = ready(&config)?;
    let admin = db.account(true).await?;
    let (first, second) = db.withdraw_and_reuse(settings, admin).await?;
    let withdrawn: Envelope = serde_json::from_str(&first)?;
    let open: Envelope = serde_json::from_str(&second)?;
    assert_eq!(open.seq, withdrawn.seq);
    // While the open command can still be admitted it is served alone.
    assert_eq!(db.poll(settings).await?, second);

    db.lapse().await?;
    for expected in [&first, &second, &first, &second] {
        assert_eq!(&db.poll(settings).await?, expected);
    }

    let done = receipt(&withdrawn, ReceiptStatus::Succeeded, None, SUPERVISOR_SEED)?;
    store::receive(&db.pool, settings, done.as_bytes()).await?;
    assert_eq!(db.state_of(&withdrawn).await?, "final");
    assert_eq!(db.state_of(&open).await?, "withdrawn");
    assert_eq!(db.consumed().await?, i64::try_from(withdrawn.seq)?);
    // One withdrawal by staff, one of the stranded command.
    assert_eq!(db.audit_count("admin.host.command.withdrawn").await?, 2);
    let consumed_by: String = sqlx::query_scalar(
        "SELECT after->>'consumed_by' FROM audit_log
          WHERE action='admin.host.command.withdrawn' AND target=$1",
    )
    .bind(&open.command_id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(consumed_by, withdrawn.command_id);
    assert!(store::pending(&db.pool, settings).await?.is_none());

    db.request(settings, admin, STATUS, None).await?;
    let next = db.collect(settings).await?;
    assert_eq!(next.seq, open.seq + 1);
    // The closed command's receipt is still recorded and touches nothing else.
    let refused = refusal(&open, HostError::Replay, open.seq)?;
    store::receive(&db.pool, settings, refused.as_bytes()).await?;
    assert_eq!(db.state_of(&next).await?, "pending");
    db.close().await
}

#[tokio::test]
async fn a_replay_of_the_withdrawn_command_leaves_the_next_one_open() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&settings_map()?);
    let settings = ready(&config)?;
    let admin = db.account(true).await?;
    let (first, second) = db.withdraw_and_reuse(settings, admin).await?;
    let withdrawn: Envelope = serde_json::from_str(&first)?;
    let open: Envelope = serde_json::from_str(&second)?;
    db.lapse().await?;

    let refused = refusal(&withdrawn, HostError::Replay, withdrawn.seq)?;
    store::receive(&db.pool, settings, refused.as_bytes()).await?;
    assert_eq!(db.consumed().await?, i64::try_from(withdrawn.seq)?);
    // The host may have executed the open command, so its receipt is still asked for.
    assert_eq!(db.state_of(&open).await?, "pending");
    assert_eq!(db.poll(settings).await?, second);
    let done = receipt(&open, ReceiptStatus::Succeeded, None, SUPERVISOR_SEED)?;
    store::receive(&db.pool, settings, done.as_bytes()).await?;
    assert_eq!(db.state_of(&open).await?, "final");
    db.close().await
}

#[tokio::test]
async fn the_next_commands_receipt_may_arrive_before_the_withdrawn_one() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&settings_map()?);
    let settings = ready(&config)?;
    let admin = db.account(true).await?;
    let (first, second) = db.withdraw_and_reuse(settings, admin).await?;
    let withdrawn: Envelope = serde_json::from_str(&first)?;
    let open: Envelope = serde_json::from_str(&second)?;

    let refused = refusal(&open, HostError::Replay, open.seq)?;
    store::receive(&db.pool, settings, refused.as_bytes()).await?;
    assert_eq!(db.consumed().await?, i64::try_from(withdrawn.seq)?);
    let done = receipt(&withdrawn, ReceiptStatus::Succeeded, None, SUPERVISOR_SEED)?;
    store::receive(&db.pool, settings, done.as_bytes()).await?;
    assert_eq!(db.state_of(&withdrawn).await?, "final");
    assert_eq!(db.state_of(&open).await?, "final");
    assert_eq!(db.consumed().await?, i64::try_from(withdrawn.seq)?);
    assert_eq!(db.audit_count("admin.host.command.withdrawn").await?, 1);
    db.request(settings, admin, STATUS, None).await?;
    assert_eq!(db.collect(settings).await?.seq, open.seq + 1);
    db.close().await
}

#[tokio::test]
async fn one_refusal_restores_a_lost_sequence_and_never_lowers_it() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&settings_map()?);
    let settings = ready(&config)?;
    let admin = db.account(true).await?;
    db.request(settings, admin, STATUS, None).await?;
    let envelope = db.collect(settings).await?;
    let done = receipt(&envelope, ReceiptStatus::Succeeded, None, SUPERVISOR_SEED)?;
    store::receive(&db.pool, settings, done.as_bytes()).await?;
    db.request(settings, admin, STATUS, None).await?;
    let envelope = db.collect(settings).await?;
    assert_eq!(envelope.seq, 2);
    // The host is far ahead, as after a Platform restore.
    let refused = refusal(&envelope, HostError::Replay, 40)?;
    store::receive(&db.pool, settings, refused.as_bytes()).await?;
    assert_eq!(db.state_of(&envelope).await?, "final");
    assert_eq!(db.consumed().await?, 40);
    // A refusal does not hide the state the host reported before it.
    let overview = store::overview(&db.pool, &settings.host_id, &settings.node_id).await?;
    assert_eq!(
        overview.observed.map(|(state, _)| state).as_deref(),
        Some("running")
    );

    db.request(settings, admin, STATUS, None).await?;
    let envelope = db.collect(settings).await?;
    assert_eq!(envelope.seq, 41);
    let refused = refusal(&envelope, HostError::OutOfOrder, 7)?;
    store::receive(&db.pool, settings, refused.as_bytes()).await?;
    assert_eq!(db.consumed().await?, 40);
    db.close().await
}

#[tokio::test]
async fn a_refusal_of_a_withdrawn_start_allows_the_next_start() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&settings_map()?);
    let settings = ready(&config)?;
    let admin = db.account(true).await?;
    db.step_up(admin).await?;
    db.request(settings, admin, START, Some("node-test"))
        .await?;
    let start = db.collect(settings).await?;
    db.lapse().await?;
    db.withdraw(settings, admin, &start.command_id).await?;
    assert!(matches!(
        db.request(settings, admin, START, Some("node-test")).await,
        Err(Error::Unresolved)
    ));
    // The refusal is final: the host never admits these bytes.
    let refused = refusal(&start, HostError::Expired, start.seq - 1)?;
    store::receive(&db.pool, settings, refused.as_bytes()).await?;
    db.request(settings, admin, START, Some("node-test"))
        .await?;
    assert_eq!(db.collect(settings).await?.seq, start.seq);
    db.close().await
}

#[tokio::test]
async fn a_requester_who_lost_the_role_gets_nothing_signed() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&settings_map()?);
    let settings = ready(&config)?;
    let admin = db.account(true).await?;
    db.request(settings, admin, STATUS, None).await?;
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(admin.account)
        .execute(&db.pool)
        .await?;
    assert!(store::pending(&db.pool, settings).await?.is_none());
    assert_eq!(db.latest_state().await?, "withdrawn");
    assert_eq!(db.audit_count("admin.host.command.withdrawn").await?, 1);
    assert_eq!(db.audit_count("admin.host.command.signed").await?, 0);
    db.close().await
}

/// A browser on the staff page: the current cookie and CSRF token.
#[derive(Default)]
struct Browser {
    cookie: String,
    csrf: String,
}

impl Browser {
    fn remember(&mut self, response: &axum::response::Response) -> TestResult {
        if let Some(value) = response.headers().get("set-cookie") {
            value
                .to_str()?
                .split(';')
                .next()
                .ok_or("cookie")?
                .clone_into(&mut self.cookie);
        }
        Ok(())
    }

    async fn open(&mut self, app: &Router) -> TestResult<String> {
        let mut request = Request::get("/en/admin/console/host").header("host", "staff.test");
        if !self.cookie.is_empty() {
            request = request.header("cookie", &self.cookie);
        }
        let response = app.clone().oneshot(request.body(Body::empty())?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        self.remember(&response)?;
        let body = to_bytes(response.into_body(), 1 << 20).await?;
        let html = String::from_utf8(body.to_vec())?;
        html.split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .ok_or("csrf")?
            .clone_into(&mut self.csrf);
        Ok(html)
    }

    async fn submit(
        &mut self,
        app: &Router,
        path: &str,
        body: String,
        with_csrf: bool,
    ) -> TestResult<StatusCode> {
        let mut request = Request::post(path)
            .header("host", "staff.test")
            .header("cookie", &self.cookie)
            .header("content-type", "application/x-www-form-urlencoded");
        if with_csrf {
            request = request.header("x-csrf-token", &self.csrf);
        }
        let response = app.clone().oneshot(request.body(Body::from(body))?).await?;
        self.remember(&response)?;
        Ok(response.status())
    }
}

const PAGE: &str = "/en/admin/console/host";
const STEP_UP: &str = "/en/admin/console/host/step-up";
const START_FORM: &str = "verb=start&reason=planned+start&confirmation=node-test";

#[tokio::test]
async fn staff_confirm_identity_and_start_over_http() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = Arc::new(config_of(&settings_map()?));
    let settings = ready(&config)?;
    let admin = db.account(true).await?;
    let password = "local staff test passphrase";
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(admin.account)
        .bind(oteryn_identity::password::hash(password)?)
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE account_mfa_totp SET confirmed=false WHERE account_id=$1")
        .bind(admin.account)
        .execute(&db.pool)
        .await?;
    let mfa = oteryn_identity::mfa::Mfa::new(db.pool.clone(), [MFA_KEY_BYTE; 32]);
    let secret = [8; 20];
    assert!(
        mfa.enroll_with_secret(admin.account, password, secret)
            .await?
            .is_some()
    );
    let totp = totp_rs::Builder::new().with_secret(secret).build()?;
    assert!(
        mfa.confirm(
            admin.account,
            password,
            &totp.generate_current().to_string()
        )
        .await?
        .is_some()
    );
    // The confirmation spent the current code; allow it once more.
    sqlx::query("UPDATE account_mfa_totp SET last_step=-1 WHERE account_id=$1")
        .bind(admin.account)
        .execute(&db.pool)
        .await?;

    let app = page_app(&db, config.clone(), admin.account);
    let mut browser = Browser::default();
    browser.open(&app).await?;
    // Without the CSRF token nothing is recorded.
    assert_eq!(
        browser
            .submit(&app, PAGE, "verb=status&reason=check".into(), false)
            .await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(db.audit_count("admin.host.command.requested").await?, 0);
    assert_eq!(
        browser.submit(&app, PAGE, START_FORM.into(), true).await?,
        StatusCode::FORBIDDEN
    );
    let code = totp.generate_current().to_string();
    assert_eq!(
        browser
            .submit(&app, STEP_UP, format!("code={code}"), true)
            .await?,
        StatusCode::SEE_OTHER
    );
    assert!(browser.open(&app).await?.contains("name=\"confirmation\""));
    assert_eq!(
        browser.submit(&app, PAGE, START_FORM.into(), true).await?,
        StatusCode::SEE_OTHER
    );
    let envelope = db.collect(settings).await?;
    assert!(wire::is_direct(&envelope));
    assert_eq!(envelope.action, START);
    db.close().await
}

#[tokio::test]
async fn the_page_refuses_staff_without_the_permission_and_an_unready_step_up() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let map = settings_map()?;
    let support = db.account(false).await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='support'",
    )
    .bind(support.account)
    .execute(&db.pool)
    .await?;
    let response = page_app(&db, Arc::new(config_of(&map)), support.account)
        .oneshot(
            Request::get(PAGE)
                .header("host", "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(db.audit_count("admin.access.denied").await?, 1);

    let admin = db.account(true).await?;
    let mut browser = Browser::default();
    browser
        .open(&page_app(&db, Arc::new(config_of(&map)), admin.account))
        .await?;
    let mut production = map.clone();
    production.insert("OTERYN_ENV", "production".into());
    let unready = page_app(&db, Arc::new(config_of(&production)), admin.account);
    assert_eq!(
        browser
            .submit(&unready, STEP_UP, "code=000000".into(), true)
            .await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_control_step_up_attempts")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(attempts, 0);
    db.close().await
}

#[tokio::test]
async fn observations_follow_node_and_sequence() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&settings_map()?);
    let settings = ready(&config)?;
    let admin = db.account(true).await?;
    let mut recorded = None;
    for state in [HostState::Stopped, HostState::Running] {
        db.request(settings, admin, STATUS, None).await?;
        let envelope = db.collect(settings).await?;
        let body = receipt_at(
            &envelope,
            ReceiptStatus::Succeeded,
            None,
            SUPERVISOR_SEED,
            state,
            *recorded.get_or_insert(envelope.not_before),
        )?;
        store::receive(&db.pool, settings, body.as_bytes()).await?;
    }
    sqlx::query("UPDATE admin_host_lifecycle_receipts SET received_at=recorded_at")
        .execute(&db.pool)
        .await?;
    let current = store::overview(&db.pool, &settings.host_id, &settings.node_id).await?;
    assert_eq!(current.observed.map(|r| r.0).as_deref(), Some("running"));
    let next = store::overview(&db.pool, &settings.host_id, "another-node").await?;
    assert!(next.observed.is_none());
    assert_eq!(next.history.len(), 2);
    assert!(
        next.history
            .iter()
            .all(|row| row.node_id == settings.node_id)
    );
    db.close().await
}
