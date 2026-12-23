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
use serde_json::Value;
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::{
    collections::HashMap, io::Write, net::SocketAddr, os::unix::fs::OpenOptionsExt, sync::Arc,
};
use tower::ServiceExt;
use uuid::Uuid;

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
    // Verbs outside this slice do not decode.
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
    let mut receipt = Receipt {
        contract: wire::CONTRACT.into(),
        command_id: envelope.command_id.clone(),
        host_id: envelope.host_id.clone(),
        node_id: envelope.node_id.clone(),
        seq: envelope.seq,
        request_digest: wire::request_digest(envelope)?,
        status,
        state: HostState::Running,
        safe_point: wire::SafePoint::Reconciled,
        error,
        audit_id: "audit-test".into(),
        impact: (),
        recorded_at: envelope.not_before,
        signer_key_id: "test-supervisor".into(),
        signature: String::new(),
    };
    let signature = SigningKey::from_bytes(&[seed; 32]).sign(&wire::signed_bytes(&receipt)?);
    receipt.signature = URL_SAFE_NO_PAD.encode(signature.to_bytes());
    Ok(serde_json::to_string(&receipt)?)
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
    let overview = store::overview(&db.pool, &settings.host_id).await?;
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

    // A rejected command consumes nothing; `replay` proves consumption.
    for (error, next) in [(HostError::Busy, 1), (HostError::Replay, 2)] {
        db.request(settings, admin, STATUS, None).await?;
        let envelope = db.collect(settings).await?;
        assert_eq!(envelope.seq, 1);
        let rejected = receipt(
            &envelope,
            ReceiptStatus::Rejected,
            Some(error),
            SUPERVISOR_SEED,
        )?;
        store::receive(&db.pool, settings, rejected.as_bytes()).await?;
        let consumed: i64 =
            sqlx::query_scalar("SELECT consumed_seq FROM admin_host_lifecycle_hosts")
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(consumed + 1, next);
    }

    db.step_up(admin).await?;
    db.request(settings, admin, START, Some("node-test"))
        .await?;
    db.collect(settings).await?;
    db.lapse().await?;
    assert!(store::pending(&db.pool, settings).await?.is_none());
    assert!(matches!(
        db.request(settings, admin, START, Some("node-test")).await,
        Err(Error::Unresolved)
    ));
    db.request(settings, admin, STATUS, None).await?;
    let status = db.collect(settings).await?;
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
    web::guarded(
        crate::console::host_lifecycle::routes(db.pool.clone(), (*config).clone(), &|_| None),
        db.pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Staff(account, db.pool.clone()),
        PortalIdentity::configured_from(db.pool.clone(), &|_| None),
        crate::rbac::Permission::Access,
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
