#![allow(clippy::unwrap_used, clippy::panic)]
use super::super::{
    status::{GameState, PlatformState, operator_status},
    tests::Database,
};
use super::*;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;
const FIXTURE: &[u8] = include_bytes!("../fixtures/closure.json");
fn vectors() -> Vec<(String, Vec<u8>, String)> {
    let value: Value = serde_json::from_slice(FIXTURE).unwrap();
    value["vectors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (
                v["name"].as_str().unwrap().into(),
                v["wire"].as_str().unwrap().as_bytes().to_vec(),
                v["sha256"].as_str().unwrap().into(),
            )
        })
        .collect()
}
fn seed() -> SigningKey {
    SigningKey::from_bytes(&[0x42; 32])
}
fn settings() -> Settings {
    Settings {
        enabled: true,
        v2_qualified: true,
        reversible_quarantine_accepted: true,
        disposition_and_retention_accepted: true,
        conflict_operator_configured: true,
    }
}
#[derive(Debug)]
struct Recovery(AtomicU64);
impl RecoveryFence for Recovery {
    fn current<'a>(&'a self, _: &'a mut Transaction<'_, Postgres>) -> RecoveryFuture<'a> {
        Box::pin(async { Ok(self.0.load(Ordering::SeqCst)) })
    }
}
#[derive(Debug)]
struct Local;
impl Boundary for Local {
    fn authorize<'a>(
        &'a self,
        _: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
        proof: &'a ActorProof,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            if proof.0 == account.to_string() {
                Ok(())
            } else {
                Err(Error::Unauthorized)
            }
        })
    }
    fn check_blockers<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM account_characters WHERE account_id=$1)",
            )
            .bind(account)
            .fetch_one(&mut **tx)
            .await?;
            if blocked {
                Err(Error::UnknownState)
            } else {
                Ok(())
            }
        })
    }
    fn revoke<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
        _: bool,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
                .bind(account)
                .execute(&mut **tx)
                .await?;
            Ok(())
        })
    }
}
fn boundary(settings: Settings, recovery: Arc<Recovery>) -> Arc<GameBoundary> {
    Arc::new(
        GameBoundary::new(
            settings,
            Arc::new(Local),
            recovery,
            seed().verifying_key(),
            "oteryn:character-authority:primary".into(),
        )
        .unwrap(),
    )
}
fn service(db: &Database, boundary: Arc<GameBoundary>) -> Terminations {
    Terminations::new(
        db.pool.clone(),
        Config {
            enabled: true,
            ..Config::default()
        },
        boundary,
    )
    .unwrap()
}
async fn request(s: &Terminations, account: Uuid) -> Termination {
    s.request(
        account,
        &ActorProof(account.to_string()),
        "termination test password",
        "TERMINATE",
    )
    .await
    .unwrap()
}
#[test]
fn every_pinned_fixture_hash_wire_signature_and_payload() {
    assert_eq!(
        wire::hex(&digest(FIXTURE)),
        "22ea70a219875c97d988cd5bf1a74303eb772ef2027dd89b7e22a345033c2f19"
    );
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    for (name, raw, hash) in vectors() {
        assert_eq!(wire::hex(&digest(&raw)), hash);
        let sig = seed().sign(&raw).to_bytes();
        b.verify(&raw, &sig, 4096).unwrap();
        let wrong = SigningKey::from_bytes(&[0x43; 32]).sign(&raw).to_bytes();
        assert!(b.verify(&raw, &wrong, 4096).is_err());
        let mut changed = raw.clone();
        changed[20] ^= 1;
        assert!(b.verify(&changed, &sig, 4096).is_err());
        assert!(b.verify(&raw, &[], 4096).is_err());
        match name.as_str() {
            "close" | "cancel_resolution" => {
                assert_eq!(Intent::parse(&raw).unwrap().bytes().unwrap(), raw);
            }
            "closed_receipt" => {
                let receipt = Receipt::parse(&raw).unwrap();
                let intent = vectors().remove(0).1;
                receipt.bind(&Intent::parse(&intent).unwrap(), 3).unwrap();
                assert!(receipt.bind(&Intent::parse(&intent).unwrap(), 4).is_err());
                let payload = AccountClosureDecisionV1 {
                    intent_sha256: digest(&intent),
                    receipt: raw.clone(),
                    receipt_sha256: digest(&raw),
                    recovery_generation: 3,
                };
                let encoded = payload.encode_to_vec();
                let decoded = AccountClosureDecisionV1::decode(encoded.as_slice()).unwrap();
                decoded.validate(&intent).unwrap();
                let mut bad = decoded;
                bad.receipt_sha256[0] ^= 1;
                assert!(bad.validate(&intent).is_err());
            }
            "closure_projection" => {
                Projection::parse(&raw).unwrap();
            }
            _ => panic!("uncovered fixture {name}"),
        }
    }
}
#[test]
fn strict_wire_refuses_ambiguity_and_bad_proofs() {
    for (name, raw, _) in vectors() {
        let text = String::from_utf8(raw).unwrap();
        for changed in [
            format!("{text}\n"),
            text.replace(
                "\"contract_version\":2",
                "\"contract_version\":2,\"contract_version\":2",
            ),
            text.replace(
                "\"contract_version\":2",
                "\"contract_version\":2,\"unknown\":0",
            ),
            text.replace("\"contract_version\":2", "\"contract_version\":1"),
            text.replace("\"contract_version\":2", "\"contract_version\":2.0"),
            text.replace("0192a000", "0192A000"),
            text.replace("\"3\"", "\"03\""),
            text.replace("\"operation_id\":\"", "\"operation_id\":\"\\u0030"),
        ] {
            let valid = match name.as_str() {
                "close" | "cancel_resolution" => Intent::parse(changed.as_bytes()).is_ok(),
                "closed_receipt" => Receipt::parse(changed.as_bytes()).is_ok(),
                _ => Projection::parse(changed.as_bytes()).is_ok(),
            };
            assert!(!valid, "{name}: {changed}");
        }
    }
    let raw = vectors().remove(1).1;
    let text = String::from_utf8(raw).unwrap().replace(
        "\"detached_characters\":\"0\"",
        "\"detached_characters\":\"1\"",
    );
    assert!(Receipt::parse(text.as_bytes()).is_err());
    let mut payload = AccountClosureDecisionV1 {
        intent_sha256: vec![],
        receipt: vec![],
        receipt_sha256: vec![],
        recovery_generation: 0,
    };
    assert!(payload.validate(b"{}").is_err());
    payload.recovery_generation = 3;
    assert!(payload.validate(b"{}").is_err());
}
#[test]
fn owner_gates_default_off_and_watermark_staleness() {
    assert!(Settings::default().ready().is_err());
    for i in 0..5 {
        let mut s = settings();
        match i {
            0 => s.enabled = false,
            1 => s.v2_qualified = false,
            2 => s.reversible_quarantine_accepted = false,
            3 => s.disposition_and_retention_accepted = false,
            _ => s.conflict_operator_configured = false,
        }
        assert!(s.ready().is_err());
    }
    let wm = Watermark {
        contract_version: 2,
        operation: "PublishProjectionWatermarkV1".into(),
        source_authority: "oteryn:character-authority:primary".into(),
        family: "account_closure".into(),
        projection_epoch: "3".into(),
        complete_through: "100".into(),
        observed_at: "101".into(),
    };
    assert!(wm.fresh(129).unwrap());
    assert!(!wm.fresh(130).unwrap());
    assert!(!wm.fresh(98).unwrap());
    Watermark::parse(&serde_json::to_vec(&wm).unwrap()).unwrap();
}
async fn issue(db: &Database, s: &Terminations, account: Uuid) -> (Termination, Intent) {
    let t = request(s, account).await;
    db.due(t.id).await.unwrap();
    assert_eq!(s.run_worker(100).await.unwrap().blocked, 1);
    let raw: Vec<u8> =
        sqlx::query_scalar("SELECT intent FROM plat3_closure_commands WHERE termination_id=$1")
            .bind(t.id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    (t, Intent::parse(&raw).unwrap())
}
fn publications(intent: &Intent, now: i64, authority: &str) -> (Vec<u8>, Projection, Watermark) {
    let mut receipt = Receipt::parse(&vectors().remove(1).1).unwrap();
    receipt.operation_id = intent.operation_id.clone();
    receipt.decided_at = intent.issued_at_source.clone();
    receipt.recovery_generation = intent.expected_recovery_generation.clone();
    let result = receipt.result_data.as_mut().unwrap();
    result.account_id = intent.account_id.clone();
    result.termination_id = intent.termination_id.clone();
    result.lifecycle_generation = intent.lifecycle_generation.clone();
    let bytes = serde_json::to_vec(result).unwrap();
    let marker = b",\"proof_sha256\":";
    let pos = bytes
        .windows(marker.len())
        .position(|w| w == marker)
        .unwrap();
    let mut proof = bytes[..pos].to_vec();
    proof.push(b'}');
    result.proof_sha256 = wire::hex(&digest(&proof));
    let proof_hash = result.proof_sha256.clone();
    let raw = serde_json::to_vec(&receipt).unwrap();
    let mut projection = Projection::parse(&vectors().remove(2).1).unwrap();
    projection.account_id = intent.account_id.clone();
    projection.source_observed_at = intent.issued_at_source.clone();
    let record = &mut projection.closures[0];
    record.termination_id = intent.termination_id.clone();
    record.operation_id = intent.operation_id.clone();
    record.lifecycle_generation = intent.lifecycle_generation.clone();
    record.receipt_digest = wire::hex(&digest(&raw));
    record.proof_sha256 = proof_hash;
    let wm = Watermark {
        contract_version: 2,
        operation: "PublishProjectionWatermarkV1".into(),
        source_authority: authority.into(),
        family: "account_closure".into(),
        projection_epoch: "3".into(),
        complete_through: now.to_string(),
        observed_at: now.to_string(),
    };
    (raw, projection, wm)
}
const RECEIPT_PATH: &str = "/internal/v1/game-auth/character-commands/receipt";
const PROJECTION_PATH: &str = "/internal/v1/game-auth/account-closure";
const WATERMARK_PATH: &str = "/internal/v1/game-auth/account-closure/watermark";
const PENDING_PATH: &str = "/internal/v1/game-auth/character-commands/pending";

struct ClosureHttp {
    router: axum::Router,
    identity: oteryn_internal_api::guard::Identity,
}
impl ClosureHttp {
    fn new(db: &Database, boundary: Arc<GameBoundary>) -> Self {
        use oteryn_internal_api::guard::{Binding, Identity, IdentityMap};
        let identity = Identity::san("closure-character").unwrap();
        let identities = Arc::new(
            IdentityMap::new(vec![Binding {
                identity: identity.clone(),
                group: http::GROUP.into(),
            }])
            .unwrap(),
        );
        Self {
            router: http::router(db.pool.clone(), boundary, String::new(), identities),
            identity,
        }
    }

    async fn post(&self, path: &str, bytes: &[u8], authenticate: bool) -> axum::response::Response {
        use axum::{body::Body, http::Request};
        use oteryn_internal_api::guard::VerifiedClient;
        use tower::ServiceExt;

        let mut request = Request::post(path).header("content-type", "application/json");
        if authenticate {
            request = request.extension(VerifiedClient::from_verified_tls13_http11(
                self.identity.clone(),
            ));
        }
        self.router
            .clone()
            .oneshot(request.body(Body::from(bytes.to_vec())).unwrap())
            .await
            .unwrap()
    }

    async fn status(&self, path: &str, bytes: &[u8]) -> axum::http::StatusCode {
        self.post(path, bytes, true).await.status()
    }

    async fn pending(&self) -> Vec<String> {
        let response = self
            .post(
                PENDING_PATH,
                include_bytes!("../fixtures/pending.json"),
                true,
            )
            .await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        value["pending"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["operation_id"].as_str().unwrap().to_owned())
            .collect()
    }
}

fn durable_boundary(settings: Settings, generation: u64) -> Arc<GameBoundary> {
    Arc::new(
        GameBoundary::new(
            settings,
            Arc::new(Local),
            Arc::new(runtime::DurableRecoveryFence { generation }),
            seed().verifying_key(),
            "oteryn:character-authority:primary".into(),
        )
        .unwrap(),
    )
}

async fn acknowledged_restore(db: &Database, source: &str, restored: u64, resumed: u64) {
    let event = Uuid::now_v7();
    let notice = format!(
        r#"{{"contract_version":1,"operation":"PublishGameRestoreNoticeV1","source_authority":"{source}","restore_event_id":"{event}","restored_generation":"{restored}","new_recovery_generation":"{resumed}","restore_point":"1","backup_label":"fixture"}}"#,
    );
    let restore = oteryn_characters::restore::Restore::new(
        db.pool.clone(),
        oteryn_characters::restore::Settings {
            enabled: true,
            source_authority: source.to_owned(),
            ..Default::default()
        },
    );
    let response: Value =
        serde_json::from_str(&restore.notice(notice.as_bytes()).await.unwrap()).unwrap();
    assert_eq!(response["status"], "ACKNOWLEDGED");
}

async fn publish_empty_portfolio(db: &Database, b: &GameBoundary, intent: &Intent, now: i64) {
    sqlx::query("UPDATE account_character_feed SET highest_epoch='3',watermark_epoch='3',source_authority=$1,complete_through=$2,observed_at=$2 WHERE id=1").bind(&b.authority).bind(now).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,$2,'3','12',$3,$4)").bind(wire::id(&intent.account_id).unwrap()).bind(&b.authority).bind(now).bind(digest(b"empty test portfolio")).execute(&db.pool).await.unwrap();
}
async fn advance_portfolio_epoch(db: &Database, account: Uuid, epoch: &str) -> Result<()> {
    sqlx::query("UPDATE account_character_feed SET highest_epoch=$1,watermark_epoch=$1 WHERE id=1")
        .bind(epoch)
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE account_character_snapshots SET projection_epoch=$2 WHERE account_id=$1")
        .bind(account)
        .bind(epoch)
        .execute(&db.pool)
        .await?;
    Ok(())
}

async fn publish(
    db: &Database,
    b: &GameBoundary,
    intent: &Intent,
    lcfa: bool,
) -> (Vec<u8>, Projection) {
    let now = sqlx::query_scalar::<_, i64>("SELECT extract(epoch FROM clock_timestamp())::bigint")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let (raw, projection, wm) = publications(intent, now, &b.authority);
    b.ingest_receipt(&db.pool, &raw, &seed().sign(&raw).to_bytes())
        .await
        .unwrap();
    b.ingest_receipt(&db.pool, &raw, &seed().sign(&raw).to_bytes())
        .await
        .unwrap();
    let bytes = serde_json::to_vec(&projection).unwrap();
    b.ingest_projection(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
        .await
        .unwrap();
    let bytes = serde_json::to_vec(&wm).unwrap();
    b.ingest_watermark(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
        .await
        .unwrap();
    if lcfa {
        publish_empty_portfolio(db, b, intent, now).await;
    }
    (raw, projection)
}
#[tokio::test]
async fn postgres_paused_intake_cancels_pending_termination() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let account = db.account().await?;
    let pending = request(&service(&db, b.clone()), account).await;
    db.due(pending.id).await?;
    let paused = Terminations::new(db.pool.clone(), Config::default(), b)?;
    let proof = ActorProof(account.to_string());
    assert!(matches!(
        paused.cancel(account, &proof, "wrong password").await,
        Err(Error::Unauthorized)
    ));
    paused
        .cancel(account, &proof, "termination test password")
        .await?;
    assert_eq!(paused.run_worker(100).await?, WorkerResult::default());
    let cancelled: bool = sqlx::query_scalar("SELECT cancelled_at IS NOT NULL AND finalized_at IS NULL FROM account_terminations WHERE id=$1")
        .bind(pending.id).fetch_one(&db.pool).await?;
    assert!(cancelled);
    db.close().await
}

#[tokio::test]
async fn postgres_projection_requires_work_under_account_lock() -> TestResult {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
    use tower::ServiceExt;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let account = db.account().await?;
    let unrelated = db.account().await?;
    let (_, intent) = issue(&db, &service(&db, b.clone()), account).await;
    let (_, mut projection, _) = publications(&intent, 0, &b.authority);
    let pending = serde_json::to_vec(&projection)?;
    projection.account_id = unrelated.to_string();
    projection.closures.clear();
    projection.projection_epoch = "4".into();
    let unrelated = serde_json::to_vec(&projection)?;
    let peer = Identity::san("closure-proof-test")?;
    let app = http::router(
        db.pool.clone(),
        b,
        "closure-test".into(),
        Arc::new(IdentityMap::new(vec![Binding {
            identity: peer.clone(),
            group: http::GROUP.into(),
        }])?),
    );
    let proof = |payload: Vec<u8>| {
        Request::builder()
            .method("POST")
            .uri("/internal/v1/game-auth/account-closure")
            .header("content-type", "application/json")
            .extension(VerifiedClient::from_verified_tls13_http11(peer.clone()))
            .body(Body::from(payload))
    };
    let before: String =
        sqlx::query_scalar("SELECT highest_epoch FROM plat3_closure_feed WHERE id=1")
            .fetch_one(&db.pool)
            .await?;
    let refused = app.clone().oneshot(proof(unrelated)?).await?;
    let after: String =
        sqlx::query_scalar("SELECT highest_epoch FROM plat3_closure_feed WHERE id=1")
            .fetch_one(&db.pool)
            .await?;
    let snapshots: i64 = sqlx::query_scalar("SELECT count(*) FROM plat3_closure_snapshots")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(
        refused.status(),
        StatusCode::NOT_FOUND,
        "epoch {after}, snapshots {snapshots}"
    );
    assert_eq!(before, after);
    assert_eq!(snapshots, 0);
    assert_eq!(app.oneshot(proof(pending)?).await?.status(), StatusCode::OK);
    db.close().await
}

#[tokio::test]
async fn postgres_due_termination_drains_after_intake_disabled() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let enabled = service(&db, b.clone());
    let account = db.account().await?;
    let accepted = request(&enabled, account).await;
    let disabled = Terminations::new(db.pool.clone(), Config::default(), b.clone())?;
    assert_eq!(disabled.run_worker(100).await?, WorkerResult::default());
    db.due(accepted.id).await?;
    assert_eq!(
        disabled.run_worker(100).await?.blocked,
        1,
        "Game proof is still required"
    );
    let raw: Vec<u8> =
        sqlx::query_scalar("SELECT intent FROM plat3_closure_commands WHERE termination_id=$1")
            .bind(accepted.id)
            .fetch_one(&db.pool)
            .await?;
    publish(&db, &b, &Intent::parse(&raw)?, true).await;
    assert_eq!(disabled.run_worker(100).await?.finalized, 1);
    assert_eq!(disabled.run_worker(100).await?, WorkerResult::default());
    let closed: bool = sqlx::query_scalar(
        "SELECT a.status='closed' AND a.password_hash='!closed' AND a.email_verified_at IS NULL
                AND a.email='terminated+'||a.id::text AND t.finalized_at IS NOT NULL
         FROM accounts a JOIN account_terminations t ON t.account_id=a.id WHERE t.id=$1",
    )
    .bind(accepted.id)
    .fetch_one(&db.pool)
    .await?;
    assert!(closed);
    db.close().await
}
#[tokio::test]
async fn postgres_close_proof_requery_finalize_and_atomic_audit() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery);
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (t, intent) = issue(&db, &s, account).await;
    assert_eq!(s.run_worker(100).await?.blocked, 1);
    let status = s.latest_status(account).await?.ok_or("missing closure")?;
    assert_eq!(status.platform, PlatformState::Pending);
    assert_eq!(status.game, GameState::Unavailable);
    publish(&db, &b, &intent, true).await;
    let status = s.latest_status(account).await?.ok_or("missing closure")?;
    assert_eq!(status.platform, PlatformState::Pending);
    assert_eq!(status.game, GameState::CloseReceipt);
    assert_eq!(s.run_worker(100).await?.finalized, 1);
    let status = operator_status(&db.pool, &t.id.to_string())
        .await?
        .ok_or("missing closure")?;
    assert_eq!(status.platform, PlatformState::Finalized);
    assert_eq!(status.game, GameState::Unavailable);
    assert_eq!(s.run_worker(100).await?, WorkerResult::default());
    let finalized: bool =
        sqlx::query_scalar("SELECT finalized_at IS NOT NULL FROM account_terminations WHERE id=$1")
            .bind(t.id)
            .fetch_one(&db.pool)
            .await?;
    assert!(finalized);
    let decision: String =
        sqlx::query_scalar("SELECT resolution FROM plat3_closure_work WHERE termination_id=$1")
            .bind(t.id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(decision, "FINALIZE");
    let payload: Vec<u8> = sqlx::query_scalar("SELECT payload FROM plat3_closure_audit_outbox")
        .fetch_one(&db.pool)
        .await?;
    let raw: Vec<u8> = sqlx::query_scalar(
        "SELECT intent FROM plat3_closure_commands WHERE command='CloseAccount'",
    )
    .fetch_one(&db.pool)
    .await?;
    AccountClosureDecisionV1::decode(payload.as_slice())?.validate(&raw)?;
    sqlx::query("UPDATE plat3_closure_audit_outbox SET expires_at=now()-interval '1 second'")
        .execute(&db.pool)
        .await?;
    oteryn_db::outbox::Cleanup::clean(&AuditRetention(db.pool.clone()))
        .await
        .map_err(std::io::Error::other)?;
    let retained: i64 = sqlx::query_scalar("SELECT count(*) FROM plat3_closure_receipts")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(retained, 1);
    let expired: i64 = sqlx::query_scalar("SELECT count(*) FROM plat3_closure_audit_outbox")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(expired, 0);
    assert!(
        sqlx::query("UPDATE plat3_closure_commands SET intent=$1")
            .bind(b"{}".as_slice())
            .execute(&db.pool)
            .await
            .is_err()
    );
    db.close().await
}
#[tokio::test]
async fn postgres_retained_close_finalizes_only_after_fresh_restore_projections() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery.clone());
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (_, intent) = issue(&db, &s, account).await;
    let (receipt, mut projection) = publish(&db, &b, &intent, true).await;

    recovery.0.store(5, Ordering::SeqCst);
    b.ingest_receipt(&db.pool, &receipt, &seed().sign(&receipt).to_bytes())
        .await?;
    assert_eq!(s.run_worker(100).await?.blocked, 1);

    let now: i64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
        .fetch_one(&db.pool)
        .await?;
    let (_, _, mut watermark) = publications(&intent, now, &b.authority);
    projection.projection_epoch = "4".into();
    projection.source_observed_at = now.to_string();
    let snapshot = serde_json::to_vec(&projection)?;
    b.ingest_projection(&db.pool, &snapshot, &seed().sign(&snapshot).to_bytes())
        .await?;
    watermark.projection_epoch = projection.projection_epoch;
    let watermark = serde_json::to_vec(&watermark)?;
    b.ingest_watermark(&db.pool, &watermark, &seed().sign(&watermark).to_bytes())
        .await?;
    assert_eq!(s.run_worker(100).await?.blocked, 1);

    sqlx::query("UPDATE account_character_feed SET highest_epoch='4',watermark_epoch='4',complete_through=$1,observed_at=$1 WHERE id=1")
        .bind(now).execute(&db.pool).await?;
    sqlx::query("UPDATE account_character_snapshots SET projection_epoch='4',projection_revision='1',source_observed_at=$2 WHERE account_id=$1")
        .bind(account).bind(now).execute(&db.pool).await?;
    assert_eq!(s.run_worker(100).await?.finalized, 1);

    let receipts: Vec<Vec<u8>> = sqlx::query_scalar("SELECT receipt FROM plat3_closure_receipts")
        .fetch_all(&db.pool)
        .await?;
    assert_eq!(receipts, vec![receipt]);
    let resolve: Vec<u8> = sqlx::query_scalar(
        "SELECT intent FROM plat3_closure_commands WHERE command='ResolveAccountClosure'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(Intent::parse(&resolve)?.expected_recovery_generation, "5");
    db.close().await
}

#[tokio::test]
async fn postgres_missing_lcfa_stale_recovery_withdrawal_and_conflicting_receipt_stay_pending()
-> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery.clone());
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (t, intent) = issue(&db, &s, account).await;
    let (raw, mut projection) = publish(&db, &b, &intent, false).await;
    assert_eq!(s.run_worker(100).await?.blocked, 1);
    let changed =
        String::from_utf8(raw.clone())?.replace("\"decided_at\":\"", "\"decided_at\":\"1");
    assert!(
        b.ingest_receipt(
            &db.pool,
            changed.as_bytes(),
            &seed().sign(changed.as_bytes()).to_bytes()
        )
        .await
        .is_err()
    );
    recovery.0.store(4, Ordering::SeqCst);
    assert_eq!(s.run_worker(100).await?.blocked, 1);
    recovery.0.store(3, Ordering::SeqCst);
    projection.projection_revision = "2".into();
    projection.closures.clear();
    let bytes = serde_json::to_vec(&projection)?;
    b.ingest_projection(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
        .await?;
    assert_eq!(s.run_worker(100).await?.blocked, 1);
    let finalized: bool =
        sqlx::query_scalar("SELECT finalized_at IS NOT NULL FROM account_terminations WHERE id=$1")
            .bind(t.id)
            .fetch_one(&db.pool)
            .await?;
    assert!(!finalized);
    db.close().await
}
#[tokio::test]
async fn postgres_cancel_before_delivery_and_after_proof_never_issues_finalize() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery.clone());
    let s = service(&db, b.clone());
    for (proof, terminal_reject, delayed) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, false, true),
    ] {
        recovery.0.store(3, Ordering::SeqCst);
        let account = db.account().await?;
        let (t, intent) = issue(&db, &s, account).await;
        if proof {
            publish(&db, &b, &intent, true).await;
        }
        s.cancel(
            account,
            &ActorProof(account.to_string()),
            "termination test password",
        )
        .await?;
        assert_eq!(s.run_worker(100).await?, WorkerResult::default());
        let raw:Vec<u8>=sqlx::query_scalar("SELECT intent FROM plat3_closure_commands WHERE termination_id=$1 AND command='ResolveAccountClosure'").bind(t.id).fetch_one(&db.pool).await?;
        let resolution = Intent::parse(&raw)?;
        assert_eq!(resolution.decision.as_deref(), Some("CANCEL"));
        assert_eq!(
            wire::number(&resolution.lifecycle_generation, true)?,
            wire::number(&intent.lifecycle_generation, true)? + 1
        );
        assert_eq!(
            resolution.close_operation_id.as_deref(),
            Some(intent.operation_id.as_str())
        );
        let retry = s
            .request(
                account,
                &ActorProof(account.to_string()),
                "termination test password",
                "TERMINATE",
            )
            .await;
        assert!(
            matches!(retry, Err(Error::UnknownState)),
            "new termination must wait for the CANCEL receipt"
        );
        let raw = serde_json::to_vec(&wire::LifecycleRequest {
            contract_version: 2,
            operation: "ReadAccountClosureLifecycleV1".into(),
            source_authority: b.authority.clone(),
            account_id: account.to_string(),
            termination_id: t.id.to_string(),
            recovery_generation: "3".into(),
            audience: "OTERYN_PLATFORM_CHARACTER_AUTHORITY".into(),
        })?;
        let observation: wire::LifecycleObservation =
            serde_json::from_slice(&b.read_lifecycle(&db.pool, &raw).await?)?;
        assert_eq!(observation.phase, "CANCEL");
        assert_eq!(
            observation.lifecycle_generation,
            resolution.lifecycle_generation
        );

        let now = wire::time(&resolution.issued_at_source)?;
        let (_, base, mut watermark) = publications(&intent, now, &b.authority);
        let (mut receipt, mut raw, mut projection) =
            resolution_publications(&resolution, base, "CANCELLED")?;
        if terminal_reject {
            // A terminal rejection is not re-issued, so it must not hold the
            // generation and block every later termination request.
            receipt.outcome = "REJECTED".into();
            receipt.result_code = "CHAR_CMD_ACCOUNT_CLOSE_RESOLUTION_CONFLICT".into();
            receipt.result_data = None;
            raw = serde_json::to_vec(&receipt)?;
        }
        if delayed {
            recovery.0.store(4, Ordering::SeqCst);
            assert!(matches!(
                b.ingest_receipt(&db.pool, &raw, &seed().sign(&raw).to_bytes())
                    .await,
                Err(Error::UnknownState)
            ));
            assert!(matches!(
                s.request(
                    account,
                    &ActorProof(account.to_string()),
                    "termination test password",
                    "TERMINATE"
                )
                .await,
                Err(Error::UnknownState)
            ));
            projection.projection_epoch = "4".into();
            projection.projection_revision = "1".into();
            let bytes = serde_json::to_vec(&projection)?;
            b.ingest_projection(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
                .await?;
            watermark.projection_epoch = "4".into();
            let bytes = serde_json::to_vec(&watermark)?;
            b.ingest_watermark(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
                .await?;
        }
        b.ingest_receipt(&db.pool, &raw, &seed().sign(&raw).to_bytes())
            .await?;

        let next = request(&s, account).await;
        let generation: i64 =
            sqlx::query_scalar("SELECT generation FROM plat3_closure_work WHERE termination_id=$1")
                .bind(next.id)
                .fetch_one(&db.pool)
                .await?;
        assert!(generation > wire::number(&resolution.lifecycle_generation, true)? as i64);
        s.cancel(
            account,
            &ActorProof(account.to_string()),
            "termination test password",
        )
        .await?;
    }
    db.close().await
}
#[tokio::test]
async fn postgres_cancel_worker_race_has_one_resolution_and_generation() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (t, intent) = issue(&db, &s, account).await;
    publish(&db, &b, &intent, true).await;
    let proof = ActorProof(account.to_string());
    let (cancel, worker) = tokio::join!(
        s.cancel(account, &proof, "termination test password"),
        s.run_worker(100)
    );
    let worker = worker?;
    assert!(cancel.is_ok() || worker.finalized == 1);
    let (cancelled,finalized):(bool,bool)=sqlx::query_as("SELECT cancelled_at IS NOT NULL,finalized_at IS NOT NULL FROM account_terminations WHERE id=$1").bind(t.id).fetch_one(&db.pool).await?;
    assert_ne!(cancelled, finalized);
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM plat3_closure_commands WHERE termination_id=$1 AND command='ResolveAccountClosure'").bind(t.id).fetch_one(&db.pool).await?;
    assert_eq!(count, 1);
    db.close().await
}
#[tokio::test]
async fn postgres_projection_conflict_quarantines_and_higher_epoch_withdraws_proof() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (_, intent) = issue(&db, &s, account).await;
    let (_, mut projection) = publish(&db, &b, &intent, true).await;
    projection.closures.clear();
    let bytes = serde_json::to_vec(&projection)?;
    assert!(
        b.ingest_projection(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
            .await
            .is_err()
    );
    assert_eq!(s.run_worker(100).await?.blocked, 1);
    projection.projection_epoch = "4".into();
    let bytes = serde_json::to_vec(&projection)?;
    assert!(
        b.ingest_projection(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
            .await
            .is_err()
    );
    assert_eq!(s.run_worker(100).await?.blocked, 1);
    db.close().await
}

#[tokio::test]
async fn postgres_terminal_stale_generation_retries_fresh_bytes_and_rescan_keeps_unacknowledged_intents()
-> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery.clone());
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (t, intent) = issue(&db, &s, account).await;
    let pending = b.pending_intents(&db.pool, 0, 40).await?;
    assert_eq!(pending.len(), 1);
    assert_eq!(
        b.read_intent(&db.pool, wire::id(&intent.operation_id)?)
            .await?,
        Some(pending[0].clone())
    );
    let mut receipt = Receipt::parse(&vectors().remove(1).1)?;
    receipt.operation_id = intent.operation_id.clone();
    receipt.outcome = "REJECTED".into();
    receipt.result_code = "CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION".into();
    receipt.recovery_generation = "4".into();
    recovery.0.store(4, Ordering::SeqCst);
    receipt.result_data = None;
    receipt.decided_at = intent.issued_at_source.clone();
    let bytes = serde_json::to_vec(&receipt)?;
    b.ingest_receipt(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
        .await?;
    let status = s.latest_status(account).await?.ok_or("missing closure")?;
    assert_eq!(status.platform, PlatformState::Pending);
    assert_eq!(status.game, GameState::Refused);
    assert_eq!(s.run_worker(100).await?.blocked, 1);
    let status = s.latest_status(account).await?.ok_or("missing closure")?;
    assert_eq!(status.game, GameState::Unavailable);
    let pending = b.pending_intents(&db.pool, 0, 40).await?;
    assert_eq!(pending.len(), 1);
    let fresh = Intent::parse(&pending[0])?;
    assert_ne!(fresh.operation_id, intent.operation_id);
    assert_eq!(fresh.lifecycle_generation, intent.lifecycle_generation);
    assert_eq!(fresh.scheduled_for, intent.scheduled_for);
    assert!(
        wire::number(&fresh.source_revision, true)? > wire::number(&intent.source_revision, true)?
    );
    s.cancel(
        account,
        &ActorProof(account.to_string()),
        "termination test password",
    )
    .await?;
    let pending = b.pending_intents(&db.pool, 0, 40).await?;
    assert_eq!(pending.len(), 2);
    let mut cancel = Intent::parse(pending.last().ok_or("missing CANCEL")?)?;
    assert_eq!(cancel.decision.as_deref(), Some("CANCEL"));
    assert_eq!(cancel.close_operation_id, Some(fresh.operation_id));
    let bytes = cancel.bytes()?;
    assert_eq!(
        b.read_intent(&db.pool, wire::id(&cancel.operation_id)?)
            .await?,
        Some(bytes.clone())
    );
    cancel.decision = Some("FINALIZE".into());
    assert_ne!(cancel.bytes()?, bytes);
    let resolution: String =
        sqlx::query_scalar("SELECT resolution FROM plat3_closure_work WHERE termination_id=$1")
            .bind(t.id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(resolution, "CANCEL");
    db.close().await
}
#[tokio::test]
async fn postgres_flag_off_and_request_time_characters_are_still_blockers() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let b = boundary(Settings::default(), Arc::new(Recovery(AtomicU64::new(3))));
    let s = service(&db, b.clone());
    assert!(
        s.request(
            account,
            &ActorProof(account.to_string()),
            "termination test password",
            "TERMINATE"
        )
        .await
        .is_err()
    );
    assert!(b.pending_intents(&db.pool, 0, 1).await.is_err());
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Fixture','AVAILABLE')").bind(account).bind(Uuid::now_v7()).bind(Uuid::now_v7()).execute(&db.pool).await?;
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let s = service(&db, b);
    assert!(
        s.request(
            account,
            &ActorProof(account.to_string()),
            "termination test password",
            "TERMINATE"
        )
        .await
        .is_err()
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM plat3_closure_work")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    db.close().await
}

#[tokio::test]
async fn postgres_conflicting_terminal_receipt_quarantines_retry_issuance() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery.clone());
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (t, intent) = issue(&db, &s, account).await;
    let mut receipt = Receipt::parse(&vectors().remove(1).1)?;
    receipt.operation_id = intent.operation_id.clone();
    receipt.outcome = "REJECTED".into();
    receipt.result_code = "CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION".into();
    receipt.recovery_generation = "4".into();
    recovery.0.store(4, Ordering::SeqCst);
    receipt.result_data = None;
    receipt.decided_at = intent.issued_at_source.clone();
    let raw = serde_json::to_vec(&receipt)?;
    b.ingest_receipt(&db.pool, &raw, &seed().sign(&raw).to_bytes())
        .await?;
    receipt.result_code = "CHAR_CMD_ACCOUNT_CLOSE_OBLIGATION".into();
    let raw = serde_json::to_vec(&receipt)?;
    assert!(
        b.ingest_receipt(&db.pool, &raw, &seed().sign(&raw).to_bytes())
            .await
            .is_err()
    );
    assert_eq!(s.run_worker(100).await?.blocked, 1);
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM plat3_closure_commands WHERE termination_id=$1")
            .bind(t.id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(count, 1);
    db.close().await
}

#[tokio::test]
async fn postgres_higher_watermark_epoch_withdraws_previously_usable_proof() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (_, intent) = issue(&db, &s, account).await;
    publish(&db, &b, &intent, true).await;
    let now: i64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
        .fetch_one(&db.pool)
        .await?;
    let watermark = Watermark {
        contract_version: 2,
        operation: "PublishProjectionWatermarkV1".into(),
        source_authority: b.authority.clone(),
        family: "account_closure".into(),
        projection_epoch: "4".into(),
        complete_through: now.to_string(),
        observed_at: now.to_string(),
    };
    let raw = serde_json::to_vec(&watermark)?;
    assert!(
        b.ingest_watermark(&db.pool, &raw, &seed().sign(&raw).to_bytes())
            .await
            .is_err()
    );
    let (epoch, withdrawn): (String, bool) =
        sqlx::query_as("SELECT highest_epoch,watermark IS NULL FROM plat3_closure_feed WHERE id=1")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(epoch, "4");
    assert!(withdrawn);
    assert_eq!(s.run_worker(100).await?.blocked, 1);
    db.close().await
}

#[test]
fn committed_resumable_close_can_complete_after_attempt_ttl() {
    let intent = Intent::parse(&vectors().remove(0).1).unwrap();
    let mut receipt = Receipt::parse(&vectors().remove(1).1).unwrap();
    receipt.decided_at =
        (wire::number(&intent.expires_at_source, true).unwrap() + 3600).to_string();
    let raw = serde_json::to_vec(&receipt).unwrap();
    Receipt::parse(&raw).unwrap().bind(&intent, 3).unwrap();
    assert!(Receipt::parse(&raw).unwrap().bind(&intent, 4).is_err());
}

fn runtime_config(enabled: bool) -> runtime::Config {
    runtime::Config::load(|key| match key {
        "PORTAL_ACCOUNT_CLOSURE_ENABLED" => Some(enabled.to_string()),
        "PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION" => Some("3".into()),
        _ => None,
    })
    .unwrap()
}
#[test]
fn production_owner_defaults_use_one_feature_switch_and_require_real_trust() {
    let off = runtime::Config::load(|_| None).unwrap();
    assert!(!off.enabled);
    assert!(off.boundary(Arc::new(Local), true).unwrap().is_none());
    assert!(
        runtime::Config::load(
            |key| (key == "PORTAL_ACCOUNT_CLOSURE_ENABLED").then(|| "true".into())
        )
        .is_err()
    );
    let config = runtime_config(true);
    assert_eq!(config.worker_interval_seconds, 5);
    assert_eq!(config.limits.ttl_seconds, 300);
    assert_eq!(config.limits.max_pending, 40);
    assert_eq!(config.limits.stale_seconds, 30);
    assert!(config.boundary(Arc::new(Local), false).unwrap().is_none());
    assert!(config.boundary(Arc::new(Local), true).unwrap().is_some());
    for limits in [
        Limits {
            ttl_seconds: 301,
            ..Limits::default()
        },
        Limits {
            max_pending: 41,
            ..Limits::default()
        },
        Limits {
            stale_seconds: 31,
            ..Limits::default()
        },
    ] {
        assert!(limits.validate().is_err());
    }
}
#[tokio::test]
async fn postgres_production_factory_and_guarded_http_pull_read_signed_receipt() -> TestResult {
    let started = std::time::Instant::now();
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
    use tower::ServiceExt;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let config = runtime_config(true);
    let b = config
        .boundary(Arc::new(Local), true)?
        .ok_or("missing enabled boundary")?;
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (_, intent) = issue(&db, &s, account).await;
    let identity = Identity::san("test-character-command")?;
    let identities = Arc::new(IdentityMap::new(vec![Binding {
        identity: identity.clone(),
        group: http::GROUP.into(),
    }])?);
    let app = http::router(
        db.pool.clone(),
        b.clone(),
        "closure-test".into(),
        identities,
    );
    let pending = include_bytes!("../fixtures/pending.json");
    let path = "/internal/v1/game-auth/character-commands/pending";
    let raw_request = |path: &str, raw: &[u8]| {
        Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(raw.to_vec()))
            .unwrap()
    };
    assert_eq!(
        app.clone()
            .oneshot(raw_request(path, pending))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let lifecycle_path = "/internal/v1/game-auth/account-closure/lifecycle/read";
    let lifecycle_raw = serde_json::to_vec(&wire::LifecycleRequest {
        contract_version: 2,
        operation: "ReadAccountClosureLifecycleV1".into(),
        source_authority: "oteryn:character-authority:primary".into(),
        account_id: account.to_string(),
        termination_id: intent.termination_id.clone(),
        recovery_generation: "3".into(),
        audience: "OTERYN_PLATFORM_CHARACTER_AUTHORITY".into(),
    })?;
    let mut wrong_identity = raw_request(lifecycle_path, &lifecycle_raw);
    wrong_identity
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(Identity::san(
            "wrong-character",
        )?));
    assert_eq!(
        app.clone().oneshot(wrong_identity).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    let mut lifecycle_request = raw_request(lifecycle_path, &lifecycle_raw);
    lifecycle_request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(identity.clone()));
    let lifecycle_response = app.clone().oneshot(lifecycle_request).await?;
    assert_eq!(lifecycle_response.status(), StatusCode::OK);
    assert!(
        lifecycle_response.headers()["cache-control"]
            .to_str()?
            .contains("no-store")
    );
    let mut request = raw_request(path, pending);
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(identity.clone()));
    let response = app.clone().oneshot(request).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 8192).await?;
    let value: Value = serde_json::from_slice(&body)?;
    assert_eq!(value["pending"][0]["operation_id"], intent.operation_id);
    assert_eq!(value["contract_version"], 1);
    let read_raw = include_str!("../fixtures/read.json")
        .replace("CreateCharacter", "CloseAccount")
        .replace("0192a000-0000-7000-8000-000000000001", &intent.operation_id);
    let mut request = raw_request(
        "/internal/v1/game-auth/character-commands/read",
        read_raw.as_bytes(),
    );
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(identity.clone()));
    let response = app.clone().oneshot(request).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 4096)
            .await?
            .as_ref(),
        intent.bytes()?
    );
    let mismatched = read_raw.replace(
        "\"command\":\"CloseAccount\"",
        "\"command\":\"ResolveAccountClosure\"",
    );
    let mut request = raw_request(
        "/internal/v1/game-auth/character-commands/read",
        mismatched.as_bytes(),
    );
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(identity.clone()));
    assert_eq!(
        app.clone().oneshot(request).await?.status(),
        StatusCode::CONFLICT
    );
    let read = serde_json::to_vec(&serde_json::json!({}))?; // Malformed protocol members fail before a read effect.
    let mut request = raw_request("/internal/v1/game-auth/character-commands/read", &read);
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(identity.clone()));
    assert_eq!(
        app.clone().oneshot(request).await?.status(),
        StatusCode::BAD_REQUEST
    );

    // Signed permanent conflicts and invalid echoes must never masquerade as outages.
    for (generation, command, expected) in [
        ("2", "CloseAccount", StatusCode::CONFLICT),
        ("3", "ResolveAccountClosure", StatusCode::BAD_REQUEST),
        ("3", "CloseAccount", StatusCode::BAD_REQUEST),
    ] {
        let mut receipt = Receipt::parse(&vectors().remove(1).1)?;
        receipt.command = command.into();
        receipt.operation_id = intent.operation_id.clone();
        receipt.recovery_generation = generation.into();
        receipt.outcome = "REJECTED".into();
        receipt.result_code = "CHAR_CMD_INTENT_EXPIRED".into();
        receipt.result_data = None;
        receipt.decided_at = intent.issued_at_source.clone();
        if command == "CloseAccount" {
            let mut result = Receipt::parse(&vectors().remove(1).1)?
                .result_data
                .ok_or("committed fixture")?;
            result.account_id = if expected == StatusCode::BAD_REQUEST {
                Uuid::now_v7().to_string()
            } else {
                intent.account_id.clone()
            };
            result.termination_id = intent.termination_id.clone();
            result.lifecycle_generation = intent.lifecycle_generation.clone();
            let bytes = serde_json::to_vec(&result)?;
            let marker = b",\"proof_sha256\":";
            let pos = bytes
                .windows(marker.len())
                .position(|w| w == marker)
                .ok_or("proof field")?;
            let mut proof = bytes[..pos].to_vec();
            proof.push(b'}');
            result.proof_sha256 = wire::hex(&digest(&proof));
            receipt.outcome = "COMMITTED".into();
            receipt.result_code = "CHAR_CMD_OK".into();
            receipt.result_data = Some(result);
        }
        let raw = serde_json::to_vec(&receipt)?;
        let mut request = raw_request("/internal/v1/game-auth/character-commands/receipt", &raw);
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(identity.clone()));
        request
            .headers_mut()
            .insert("x-oteryn-key-id", "closure-test".parse()?);
        request.headers_mut().insert(
            "x-oteryn-signature",
            wire::hex(&seed().sign(&raw).to_bytes()).parse()?,
        );
        assert_eq!(app.clone().oneshot(request).await?.status(), expected);
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM plat3_closure_receipts WHERE operation_id=$1")
                .bind(wire::id(&intent.operation_id)?)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(count, 0);
    }
    let now: i64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
        .fetch_one(&db.pool)
        .await?;
    let (raw, snapshot, watermark) = publications(&intent, now, &b.authority);
    for (path, body) in [
        (
            "/internal/v1/game-auth/character-commands/receipt",
            raw.clone(),
        ),
        (
            "/internal/v1/game-auth/account-closure",
            serde_json::to_vec(&snapshot)?,
        ),
        (
            "/internal/v1/game-auth/account-closure/watermark",
            serde_json::to_vec(&watermark)?,
        ),
    ] {
        let mut request = raw_request(path, &body);
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(identity.clone()));
        assert_eq!(
            app.clone().oneshot(request).await?.status(),
            StatusCode::OK,
            "{path}"
        );
    }
    publish_empty_portfolio(&db, &b, &intent, now).await;
    let receipt = raw;
    let path = "/internal/v1/game-auth/character-commands/receipt";
    let request = raw_request(path, &receipt);
    assert_eq!(
        app.clone().oneshot(request).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    let mut request = raw_request(path, &receipt);
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(identity));
    assert_eq!(app.oneshot(request).await?.status(), StatusCode::OK);
    assert_eq!(s.run_worker(100).await?.finalized, 1);
    let mut tx = db.pool.begin().await?;
    assert!(
        runtime::DurableRecoveryFence { generation: 2 }
            .current(&mut tx)
            .await
            .is_err()
    );
    tx.rollback().await?;
    eprintln!(
        "postgres_production_factory_and_guarded_http_pull_read_signed_receipt duration: {:?}",
        started.elapsed()
    );
    db.close().await
}

#[tokio::test]
async fn postgres_owner_hold_policy_keeps_verified_closure_pending_and_cancellable() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let mut config = runtime_config(true);
    config.final_disposition = FinalDisposition::Hold;
    config.public_key = Some(seed().verifying_key());
    let b = config
        .boundary(Arc::new(Local), true)?
        .ok_or("missing configured boundary")?;
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (_, intent) = issue(&db, &s, account).await;
    publish(&db, &b, &intent, true).await;
    assert_eq!(s.run_worker(100).await?.blocked, 1);
    s.cancel(
        account,
        &ActorProof(account.to_string()),
        "termination test password",
    )
    .await?;
    assert_eq!(s.run_worker(100).await?, WorkerResult::default());
    db.close().await
}

#[tokio::test]
async fn postgres_source_revision_behind_committed_cursor_stays_pending() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let s = service(&db, b);
    let first = db.account().await?;
    let (termination, _) = issue(&db, &s, first).await;
    sqlx::query("SELECT setval('plat3_closure_source_revision',10,true)")
        .execute(&db.pool)
        .await?;
    let second = db.account().await?;
    let next = request(&s, second).await;
    db.due(next.id).await?;
    assert_eq!(s.run_worker(100).await?.blocked, 2);
    sqlx::query("SELECT setval('plat3_closure_source_revision',1,true)")
        .execute(&db.pool)
        .await?;
    assert!(
        s.cancel(
            first,
            &ActorProof(first.to_string()),
            "termination test password"
        )
        .await
        .is_err()
    );
    let cancelled: bool =
        sqlx::query_scalar("SELECT cancelled_at IS NOT NULL FROM account_terminations WHERE id=$1")
            .bind(termination.id)
            .fetch_one(&db.pool)
            .await?;
    assert!(!cancelled);
    sqlx::query("SELECT setval('plat3_closure_source_revision',11,true)")
        .execute(&db.pool)
        .await?;
    s.cancel(
        first,
        &ActorProof(first.to_string()),
        "termination test password",
    )
    .await?;
    s.cancel(
        second,
        &ActorProof(second.to_string()),
        "termination test password",
    )
    .await?;
    assert_eq!(s.run_worker(100).await?, WorkerResult::default());
    db.close().await
}

#[test]
fn lifecycle_exact_vectors_and_refusals() {
    let fixture: Value =
        serde_json::from_slice(include_bytes!("../fixtures/lifecycle.json")).unwrap();
    for vector in fixture["vectors"].as_array().unwrap() {
        let raw = vector["wire"].as_str().unwrap().as_bytes();
        assert_eq!(wire::hex(&digest(raw)), vector["sha256"].as_str().unwrap());
        if vector["name"] == "lifecycle_request" {
            let request =
                wire::LifecycleRequest::parse(raw, "oteryn:character-authority:primary").unwrap();
            assert_eq!(serde_json::to_vec(&request).unwrap(), raw);
            assert!(wire::LifecycleRequest::parse(raw, "wrong-identity").is_err());
            let wrong = String::from_utf8(raw.to_vec()).unwrap().replace(
                "OTERYN_PLATFORM_CHARACTER_AUTHORITY",
                "OTERYN_GAME_CHARACTER_AUTHORITY",
            );
            assert!(
                wire::LifecycleRequest::parse(
                    wrong.as_bytes(),
                    "oteryn:character-authority:primary"
                )
                .is_err()
            );
        } else {
            let observation: wire::LifecycleObservation = wire::canonical(raw, 2048).unwrap();
            let request_vector = fixture["vectors"][0]["wire"].as_str().unwrap();
            let request = wire::LifecycleRequest::parse(
                request_vector.as_bytes(),
                "oteryn:character-authority:primary",
            )
            .unwrap();
            let generated =
                runtime::lifecycle_observation(request, 8, 30, "CLOSE", true, 1_790_000_002)
                    .unwrap();
            assert_eq!(serde_json::to_vec(&generated).unwrap(), raw);
            let controlled_now = 1_790_000_002;
            assert_eq!(
                wire::number(&observation.observed_at, true).unwrap(),
                controlled_now
            );
            assert_eq!(
                wire::number(&observation.valid_until, true).unwrap(),
                controlled_now + 5
            );
            assert!(observation.financial_obligations_clear);
        }
    }
}

#[tokio::test]
async fn postgres_lifecycle_current_state_and_unknown_refusal() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let s = service(&db, b.clone());
    let t = request(&s, account).await;
    let mut req = wire::LifecycleRequest {
        contract_version: 2,
        operation: "ReadAccountClosureLifecycleV1".into(),
        source_authority: "oteryn:character-authority:primary".into(),
        account_id: account.to_string(),
        termination_id: t.id.to_string(),
        recovery_generation: "3".into(),
        audience: "OTERYN_PLATFORM_CHARACTER_AUTHORITY".into(),
    };
    let raw = serde_json::to_vec(&req)?;
    let observation: wire::LifecycleObservation =
        serde_json::from_slice(&b.read_lifecycle(&db.pool, &raw).await?)?;
    assert_eq!(observation.phase, "CLOSE");
    assert!(observation.financial_obligations_clear);
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(account)
        .execute(&db.pool)
        .await?;
    let reservation = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'reserve',$2,1)",
    )
    .bind(reservation)
    .bind(account)
    .execute(&db.pool)
    .await?;
    sqlx::query("INSERT INTO wallet_reservations(id,account_id,amount) VALUES($1,$2,1)")
        .bind(reservation)
        .bind(account)
        .execute(&db.pool)
        .await?;
    let blocked: wire::LifecycleObservation =
        serde_json::from_slice(&b.read_lifecycle(&db.pool, &raw).await?)?;
    assert!(!blocked.financial_obligations_clear);
    assert!(
        wire::number(&blocked.source_revision, true)?
            > wire::number(&observation.source_revision, true)?
    );
    req.termination_id = Uuid::now_v7().to_string();
    assert!(
        b.read_lifecycle(&db.pool, &serde_json::to_vec(&req)?)
            .await
            .is_err()
    );
    sqlx::query("UPDATE account_terminations SET cancelled_at=now() WHERE id=$1")
        .bind(t.id)
        .execute(&db.pool)
        .await?;
    assert!(b.read_lifecycle(&db.pool, &raw).await.is_err());
    sqlx::query("UPDATE account_terminations SET cancelled_at=NULL,finalized_at=now() WHERE id=$1")
        .bind(t.id)
        .execute(&db.pool)
        .await?;
    assert!(b.read_lifecycle(&db.pool, &raw).await.is_err());
    sqlx::query("UPDATE plat3_closure_work SET resolution='FINALIZE' WHERE termination_id=$1")
        .bind(t.id)
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE plat3_closure_lifecycle SET generation=generation+1 WHERE account_id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    assert!(b.read_lifecycle(&db.pool, &raw).await.is_err());
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    let finalized: wire::LifecycleObservation =
        serde_json::from_slice(&b.read_lifecycle(&db.pool, &raw).await?)?;
    assert_eq!(finalized.phase, "FINALIZE");
    assert!(!finalized.financial_obligations_clear);
    sqlx::query("UPDATE account_terminations SET finalized_at=NULL,cancelled_at=now() WHERE id=$1")
        .bind(t.id)
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE plat3_closure_work SET resolution='CANCEL' WHERE termination_id=$1")
        .bind(t.id)
        .execute(&db.pool)
        .await?;
    assert!(b.read_lifecycle(&db.pool, &raw).await.is_err());
    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    let cancelled: wire::LifecycleObservation =
        serde_json::from_slice(&b.read_lifecycle(&db.pool, &raw).await?)?;
    assert_eq!(cancelled.phase, "CANCEL");
    assert!(!cancelled.financial_obligations_clear);
    req.termination_id = t.id.to_string();
    req.recovery_generation = "4".into();
    assert!(
        b.read_lifecycle(&db.pool, &serde_json::to_vec(&req)?)
            .await
            .is_err()
    );
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn audit02_terminal_cancel_and_finalize_refusals_reconcile() -> TestResult {
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let s = service(&db, b.clone());
    for (decision, rejection) in [
        ("CANCEL", "CHAR_CMD_INTENT_EXPIRED"),
        ("CANCEL", "CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION"),
        ("FINALIZE", "CHAR_CMD_INTENT_EXPIRED"),
        ("FINALIZE", "CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION"),
    ] {
        let account = db.account().await?;
        let (_, close) = issue(&db, &s, account).await;
        if decision == "CANCEL" {
            s.cancel(
                account,
                &ActorProof(account.to_string()),
                "termination test password",
            )
            .await?;
        } else {
            publish(&db, &b, &close, true).await;
            assert!(s.finalize(account).await?);
        }
        let pending = b.pending_intents(&db.pool, 0, 40).await?;
        let intent = pending
            .iter()
            .filter_map(|raw| Intent::parse(raw).ok())
            .find(|i| {
                i.account_id == account.to_string() && i.decision.as_deref() == Some(decision)
            })
            .ok_or("resolution")?;
        let mut receipt = Receipt::parse(&vectors().remove(1).1)?;
        receipt.command = intent.command.clone();
        receipt.operation_id = intent.operation_id.clone();
        receipt.outcome = "REJECTED".into();
        receipt.result_code = rejection.into();
        receipt.result_data = None;
        receipt.recovery_generation = "3".into();
        receipt.decided_at = intent.issued_at_source.clone();
        let raw = serde_json::to_vec(&receipt)?;
        b.ingest_receipt(&db.pool, &raw, &seed().sign(&raw).to_bytes())
            .await?;
        s.run_worker(100).await?;
        let pending = b.pending_intents(&db.pool, 0, 40).await?;
        let fresh = pending
            .iter()
            .filter_map(|raw| Intent::parse(raw).ok())
            .find(|i| {
                i.account_id == account.to_string() && i.decision.as_deref() == Some(decision)
            })
            .ok_or("fresh resolution")?;
        assert_ne!(fresh.operation_id, intent.operation_id);
        assert_eq!(fresh.decision, intent.decision);
        assert_eq!(fresh.close_operation_id, intent.close_operation_id);
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
        use tower::ServiceExt;
        let identity = Identity::san("audit-resolution-lifecycle")?;
        let identities = Arc::new(IdentityMap::new(vec![Binding {
            identity: identity.clone(),
            group: http::GROUP.into(),
        }])?);
        let app = http::router(db.pool.clone(), b.clone(), "audit-key".into(), identities);
        let raw = serde_json::to_vec(&wire::LifecycleRequest {
            contract_version: 2,
            operation: "ReadAccountClosureLifecycleV1".into(),
            source_authority: "oteryn:character-authority:primary".into(),
            account_id: account.to_string(),
            termination_id: fresh.termination_id.clone(),
            recovery_generation: "3".into(),
            audience: "OTERYN_PLATFORM_CHARACTER_AUTHORITY".into(),
        })?;
        let response = app
            .oneshot(
                Request::post("/internal/v1/game-auth/account-closure/lifecycle/read")
                    .header("content-type", "application/json")
                    .extension(VerifiedClient::from_verified_tls13_http11(identity))
                    .body(Body::from(raw))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let observation: Value =
            serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 8192).await?)?;
        assert_eq!(
            observation["lifecycle_generation"],
            fresh.lifecycle_generation
        );
        assert_eq!(observation["phase"], decision);

        assert!(
            wire::number(&fresh.source_revision, true)?
                > wire::number(&intent.source_revision, true)?
        );
    }
    eprintln!(
        "audit02_terminal_cancel_and_finalize_refusals_reconcile duration: {:?}",
        started.elapsed()
    );
    db.close().await
}

#[tokio::test]
async fn audit02_private_closure_throttling_supplies_retry_after() -> TestResult {
    use axum::{
        body::Body,
        http::{Request, StatusCode, header},
    };
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
    use tower::ServiceExt;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let identity = Identity::san("audit-closure-client")?;
    let identities = Arc::new(IdentityMap::new(vec![Binding {
        identity: identity.clone(),
        group: http::GROUP.into(),
    }])?);
    let app = http::router(
        db.pool.clone(),
        boundary(settings(), Arc::new(Recovery(AtomicU64::new(3)))),
        "audit-key".into(),
        identities,
    );
    for n in 0..601 {
        let response = app
            .clone()
            .oneshot(
                Request::post("/internal/v1/game-auth/character-commands/pending")
                    .header("content-type", "application/json")
                    .extension(VerifiedClient::from_verified_tls13_http11(identity.clone()))
                    .body(Body::from("{}"))?,
            )
            .await?;
        if n < 600 {
            assert_ne!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        } else {
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            assert!(
                response
                    .headers()
                    .get(header::RETRY_AFTER)
                    .ok_or("retry")?
                    .to_str()?
                    .parse::<u64>()?
                    > 0
            );
        }
    }
    db.close().await
}

#[tokio::test]
async fn r7_cancel_at_capacity() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let mut b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    Arc::get_mut(&mut b).unwrap().limits.max_pending = 1;
    let s = service(&db, b);
    let account = db.account().await?;
    issue(&db, &s, account).await;
    assert!(
        s.cancel(
            account,
            &ActorProof(account.to_string()),
            "termination test password"
        )
        .await
        .is_ok(),
        "full queue blocked cancellation"
    );
    db.close().await
}

#[tokio::test]
async fn r9_receipt_retry_after_recovery_advances() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery.clone());
    let s = service(&db, b.clone());
    let (_, intent) = issue(&db, &s, db.account().await?).await;
    let (raw, _) = publish(&db, &b, &intent, true).await;
    recovery.0.store(4, Ordering::SeqCst);
    let retry = b
        .ingest_receipt(&db.pool, &raw, &seed().sign(&raw).to_bytes())
        .await;
    assert!(retry.is_ok(), "exact receipt retry returned {retry:?}");
    db.close().await
}

#[tokio::test]
async fn r9_audit_cleanup_commits_one_batch() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let s = service(&db, b.clone());
    let (t, intent) = issue(&db, &s, db.account().await?).await;
    publish(&db, &b, &intent, true).await;
    // Keep the original audit copy live alongside 101 expired copies.
    sqlx::query(
        "WITH commands AS (
            INSERT INTO plat3_closure_commands(operation_id,termination_id,source_revision,command,intent,intent_sha256)
            SELECT gen_random_uuid(),termination_id,nextval('plat3_closure_source_revision'),command,intent,intent_sha256
            FROM plat3_closure_commands CROSS JOIN generate_series(1,101) WHERE termination_id=$1
            RETURNING operation_id
        ), receipts AS (
            INSERT INTO plat3_closure_receipts(operation_id,receipt,signature,receipt_sha256,recovery_generation)
            SELECT c.operation_id,r.receipt,r.signature,r.receipt_sha256,r.recovery_generation
            FROM commands c CROSS JOIN plat3_closure_receipts r RETURNING operation_id
        )
        INSERT INTO plat3_closure_audit_outbox(operation_id,payload,expires_at)
        SELECT r.operation_id,a.payload,now() FROM receipts r CROSS JOIN plat3_closure_audit_outbox a"
    ).bind(t.id).execute(&db.pool).await?;
    let retention = AuditRetention(db.pool.clone());
    for expected in [2_i64, 1] {
        oteryn_db::outbox::Cleanup::clean(&retention)
            .await
            .map_err(std::io::Error::other)?;
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM plat3_closure_audit_outbox")
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(remaining, expected, "audit rows remaining after cleanup");
    }
    db.close().await
}

#[tokio::test]
async fn delayed_closure_rejections_retry_under_current_generation() -> TestResult {
    for decision in [Some("CANCEL"), Some("FINALIZE"), None] {
        for rejection in [
            "CHAR_CMD_INTENT_EXPIRED",
            "CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION",
        ] {
            let Some(db) = Database::new().await? else {
                return Ok(());
            };
            let recovery = Arc::new(Recovery(AtomicU64::new(3)));
            let b = boundary(settings(), recovery.clone());
            let s = service(&db, b.clone());
            let account = db.account().await?;
            let (_, close) = issue(&db, &s, account).await;
            if decision == Some("CANCEL") {
                s.cancel(
                    account,
                    &ActorProof(account.to_string()),
                    "termination test password",
                )
                .await?;
            } else if decision == Some("FINALIZE") {
                publish(&db, &b, &close, true).await;
                assert!(s.finalize(account).await?);
            }
            let pending = b.pending_intents(&db.pool, 0, 40).await?;
            let intent = pending
                .iter()
                .filter_map(|raw| Intent::parse(raw).ok())
                .find(|i| i.account_id == account.to_string() && i.decision.as_deref() == decision)
                .ok_or("resolution")?;
            let mut receipt = Receipt::parse(&vectors().remove(1).1)?;
            receipt.command = intent.command.clone();
            receipt.operation_id = intent.operation_id.clone();
            receipt.outcome = "REJECTED".into();
            receipt.result_code = rejection.into();
            receipt.result_data = None;
            receipt.recovery_generation = "3".into();
            receipt.decided_at = intent.issued_at_source.clone();
            let raw = serde_json::to_vec(&receipt)?;
            recovery.0.store(4, Ordering::SeqCst);
            let result = b
                .ingest_receipt(&db.pool, &raw, &seed().sign(&raw).to_bytes())
                .await;
            assert!(result.is_ok(), "delayed rejection: {result:?}");
            s.run_worker(100).await?;
            let pending = b.pending_intents(&db.pool, 0, 40).await?;
            let fresh = pending
                .iter()
                .filter_map(|raw| Intent::parse(raw).ok())
                .find(|i| i.account_id == account.to_string() && i.decision.as_deref() == decision)
                .ok_or("fresh resolution")?;
            assert_ne!(fresh.operation_id, intent.operation_id);
            assert_eq!(fresh.decision, intent.decision);
            assert_eq!(fresh.close_operation_id, intent.close_operation_id);
            assert_eq!(fresh.expected_recovery_generation, "4");
            db.close().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn delayed_cancel_resolution_conflict_allows_new_closure() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery.clone());
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (termination, close) = issue(&db, &s, account).await;
    s.cancel(
        account,
        &ActorProof(account.to_string()),
        "termination test password",
    )
    .await?;
    let cancel_raw: Vec<u8> = sqlx::query_scalar(
        "SELECT intent FROM plat3_closure_commands
         WHERE termination_id=$1 AND command='ResolveAccountClosure'",
    )
    .bind(termination.id)
    .fetch_one(&db.pool)
    .await?;
    let cancel = Intent::parse(&cancel_raw)?;
    assert_eq!(cancel.decision.as_deref(), Some("CANCEL"));
    assert_eq!(cancel.expected_recovery_generation, "3");

    let mut receipt = Receipt::parse(&vectors().remove(1).1)?;
    receipt.command = cancel.command;
    receipt.operation_id = cancel.operation_id;
    receipt.outcome = "REJECTED".into();
    receipt.result_code = "CHAR_CMD_ACCOUNT_CLOSE_RESOLUTION_CONFLICT".into();
    receipt.result_data = None;
    receipt.recovery_generation = "3".into();
    receipt.decided_at = cancel.issued_at_source;
    let raw = serde_json::to_vec(&receipt)?;
    recovery.0.store(4, Ordering::SeqCst);
    let result = b
        .ingest_receipt(&db.pool, &raw, &seed().sign(&raw).to_bytes())
        .await;
    assert!(result.is_ok(), "delayed CANCEL rejection: {result:?}");
    let stored: Vec<u8> =
        sqlx::query_scalar("SELECT receipt FROM plat3_closure_receipts WHERE operation_id=$1")
            .bind(wire::id(&receipt.operation_id)?)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(stored, raw);

    let (next, fresh) = issue(&db, &s, account).await;
    assert_ne!(next.id, termination.id);
    assert_ne!(fresh.operation_id, close.operation_id);
    assert_eq!(fresh.command, "CloseAccount");
    assert_eq!(fresh.expected_recovery_generation, "4");
    db.close().await
}

#[test]
fn game_closure_watermark_wire() {
    let raw = include_bytes!("../fixtures/watermark.json");
    let watermark = Watermark::parse(raw).unwrap();
    assert_eq!(serde_json::to_vec(&watermark).unwrap(), raw);
}

#[tokio::test]
async fn character_mtls_publications_reach_decoder_without_headers() -> TestResult {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
    use tower::ServiceExt;
    let identity = Identity::san("closure-character")?;
    let identities = Arc::new(IdentityMap::new(vec![Binding {
        identity: identity.clone(),
        group: http::GROUP.into(),
    }])?);
    let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/test")?;
    let app = http::router(
        pool,
        boundary(settings(), Arc::new(Recovery(AtomicU64::new(3)))),
        String::new(),
        identities,
    );
    for path in [
        "character-commands/receipt",
        "account-closure",
        "account-closure/watermark",
    ] {
        let request = Request::post(format!("/internal/v1/game-auth/{path}"))
            .header("content-type", "application/json")
            .extension(VerifiedClient::from_verified_tls13_http11(identity.clone()))
            .body(Body::from("{}"))?;
        assert_eq!(
            app.clone().oneshot(request).await?.status(),
            StatusCode::BAD_REQUEST,
            "{path}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn delayed_finalize_commit_resolves_original_command() -> TestResult {
    delayed_resolution_commit_resolves_original_command(true).await
}

#[tokio::test]
async fn delayed_cancel_commit_resolves_original_command() -> TestResult {
    delayed_resolution_commit_resolves_original_command(false).await
}

fn resolution_publications(
    resolution: &Intent,
    mut projection: Projection,
    closure_state: &str,
) -> std::result::Result<(Receipt, Vec<u8>, Projection), Box<dyn std::error::Error>> {
    let mut receipt = Receipt::parse(&vectors().remove(1).1)?;
    receipt.command = resolution.command.clone();
    receipt.operation_id = resolution.operation_id.clone();
    receipt.decided_at = resolution.issued_at_source.clone();
    receipt.recovery_generation = resolution.expected_recovery_generation.clone();

    let result = receipt.result_data.as_mut().ok_or("receipt result")?;
    result.account_id = resolution.account_id.clone();
    result.termination_id = resolution.termination_id.clone();
    result.lifecycle_generation = resolution.lifecycle_generation.clone();
    result.closure_state = closure_state.into();
    result
        .projection_epoch
        .clone_from(&projection.projection_epoch);
    projection.projection_revision =
        (wire::number(&projection.projection_revision, true)? + 1).to_string();
    result
        .projection_revision
        .clone_from(&projection.projection_revision);
    let bytes = serde_json::to_vec(result)?;
    let marker = b",\"proof_sha256\":";
    let end = bytes
        .windows(marker.len())
        .position(|w| w == marker)
        .ok_or("proof")?;
    let mut body = bytes[..end].to_vec();
    body.push(b'}');
    result.proof_sha256 = wire::hex(&digest(&body));

    let record = projection
        .closures
        .first_mut()
        .ok_or("missing projection record")?;
    record.operation_id.clone_from(&resolution.operation_id);
    record
        .lifecycle_generation
        .clone_from(&result.lifecycle_generation);
    record.closure_state.clone_from(&result.closure_state);
    record.proof_sha256.clone_from(&result.proof_sha256);
    projection
        .source_observed_at
        .clone_from(&receipt.decided_at);
    let raw = serde_json::to_vec(&receipt)?;
    record.receipt_digest = wire::hex(&digest(&raw));
    Ok((receipt, raw, projection))
}

#[derive(askama::Template)]
#[template(
    path = "account/lifecycle/status.html",
    config = "../../templates/account/lifecycle/askama.toml"
)]
struct RenderedClosureStatus<'a> {
    closure: Option<&'a super::super::status::ClosureStatus>,
    messages: fluent_bundle::FluentBundle<fluent_bundle::FluentResource>,
}

impl RenderedClosureStatus<'_> {
    fn text(&self, key: &str) -> String {
        let message = self.messages.get_message(key).unwrap();
        self.messages
            .format_pattern(message.value().unwrap(), None, &mut vec![])
            .into_owned()
    }
}

fn assert_closure_status_messages(
    status: &super::super::status::ClosureStatus,
    expected: [&str; 2],
) -> TestResult {
    use askama::Template;
    for ((lang, resource), expected) in [
        ("pl", include_str!("../../account_lifecycle_pl.ftl")),
        ("en", include_str!("../../account_lifecycle_en.ftl")),
    ]
    .into_iter()
    .zip(expected)
    {
        let resource = fluent_bundle::FluentResource::try_new(resource.to_owned()).unwrap();
        let mut messages = fluent_bundle::FluentBundle::new(vec![lang.parse()?]);
        messages.add_resource(resource).unwrap();
        let html = RenderedClosureStatus {
            closure: Some(status),
            messages,
        }
        .render()?;
        assert!(html.contains(expected), "missing {lang} status: {html}");
    }
    Ok(())
}

async fn delayed_resolution_commit_resolves_original_command(finalize: bool) -> TestResult {
    use axum::http::StatusCode;

    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let b = durable_boundary(settings(), 3);
    let account = db.account().await?;
    let (t, close) = issue(&db, &service(&db, b.clone()), account).await;
    let (_, mut projection) = publish(&db, &b, &close, true).await;
    projection.projection_epoch = "4".into();
    let app = ClosureHttp::new(&db, b.clone());
    assert_eq!(
        app.status(PROJECTION_PATH, &serde_json::to_vec(&projection)?)
            .await,
        StatusCode::OK
    );
    let now = wire::time(&close.issued_at_source)?;
    let (_, _, mut watermark) = publications(&close, now, &b.authority);
    watermark.projection_epoch = "4".into();
    assert_eq!(
        app.status(WATERMARK_PATH, &serde_json::to_vec(&watermark)?)
            .await,
        StatusCode::OK
    );
    advance_portfolio_epoch(&db, account, "4").await?;
    let s = service(&db, durable_boundary(settings(), 4));
    let (platform_state, closure_state) = if finalize {
        assert!(s.finalize(account).await?);
        (PlatformState::Finalized, "FINALIZED")
    } else {
        s.cancel(
            account,
            &ActorProof(account.to_string()),
            "termination test password",
        )
        .await?;
        (PlatformState::Cancelled, "CANCELLED")
    };
    let raw:Vec<u8>=sqlx::query_scalar("SELECT intent FROM plat3_closure_commands WHERE termination_id=$1 AND command='ResolveAccountClosure'").bind(t.id).fetch_one(&db.pool).await?;
    let resolution = Intent::parse(&raw)?;
    let (receipt, raw, mut projection) =
        resolution_publications(&resolution, projection, closure_state)?;
    acknowledged_restore(&db, &b.authority, 4, 5).await;
    let restored = durable_boundary(settings(), 5);
    let app = ClosureHttp::new(&db, restored.clone());
    assert_eq!(
        app.status(RECEIPT_PATH, &raw).await,
        StatusCode::SERVICE_UNAVAILABLE,
    );
    assert!(app.pending().await.contains(&resolution.operation_id));
    let status = operator_status(&db.pool, &t.id.to_string())
        .await?
        .ok_or("missing closure")?;
    assert_eq!(status.game, GameState::Unavailable);
    assert_eq!(s.latest_status(account).await?.as_ref(), Some(&status));
    assert_closure_status_messages(
        &status,
        if finalize {
            [
                "Stan konta w grze jest obecnie niedostępny.",
                "Game status is currently unavailable.",
            ]
        } else {
            [
                "Przywracanie konta w grze trwa",
                "Game restoration is pending",
            ]
        },
    )?;
    let publish_projection = |body: Vec<u8>| {
        let app = &app;
        async move { Ok::<_, Error>(app.status(PROJECTION_PATH, &body).await) }
    };
    assert_eq!(
        publish_projection(serde_json::to_vec(&projection)?).await?,
        StatusCode::OK,
    );
    assert_eq!(
        app.status(RECEIPT_PATH, &raw).await,
        StatusCode::SERVICE_UNAVAILABLE,
        "a delayed projection in the decision epoch cannot corroborate survival",
    );
    projection.projection_epoch = "5".into();
    projection.projection_revision = "1".into();
    let snapshot = serde_json::to_vec(&projection)?;
    assert_eq!(publish_projection(snapshot.clone()).await?, StatusCode::OK);
    assert_eq!(
        app.status(RECEIPT_PATH, &raw).await,
        StatusCode::SERVICE_UNAVAILABLE,
        "a newer snapshot must also be covered by a watermark",
    );
    let mut fresh = Watermark::parse(include_bytes!("../fixtures/watermark.json"))?;
    fresh.source_authority.clone_from(&b.authority);
    fresh
        .projection_epoch
        .clone_from(&projection.projection_epoch);
    fresh.complete_through.clone_from(&receipt.decided_at);
    fresh.observed_at.clone_from(&receipt.decided_at);
    assert_eq!(
        app.status(WATERMARK_PATH, &serde_json::to_vec(&fresh)?)
            .await,
        StatusCode::OK,
    );
    for _ in 0..2 {
        assert_eq!(app.status(RECEIPT_PATH, &raw).await, StatusCode::OK);
    }
    assert!(!app.pending().await.contains(&resolution.operation_id));
    let status = operator_status(&db.pool, &t.id.to_string())
        .await?
        .ok_or("missing closure")?;
    assert_eq!(status.platform, platform_state);
    assert_eq!(status.game, GameState::Confirmed);
    assert_eq!(s.latest_status(account).await?.as_ref(), Some(&status));
    assert_closure_status_messages(
        &status,
        if finalize {
            [
                "Gra potwierdziła decyzję o zamknięciu konta.",
                "Game confirmed the final closure decision.",
            ]
        } else {
            [
                "Gra potwierdziła przywrócenie konta.",
                "Game confirmed restoration.",
            ]
        },
    )?;
    // A newer authenticated epoch withdraws the old proof. Game can publish
    // the same terminal decision again without issuing another resolution.
    let mut watermark = Watermark::parse(include_bytes!("../fixtures/watermark.json"))?;
    watermark.source_authority.clone_from(&b.authority);
    watermark.projection_epoch = "6".into();
    watermark.complete_through.clone_from(&receipt.decided_at);
    watermark.observed_at.clone_from(&receipt.decided_at);
    let bytes = serde_json::to_vec(&watermark)?;
    assert!(matches!(
        restored
            .ingest_watermark(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
            .await,
        Err(Error::UnknownState)
    ));
    assert_eq!(
        s.latest_status(account)
            .await?
            .ok_or("missing closure")?
            .game,
        GameState::Unavailable
    );

    // Game retries after losing the original acknowledgement. Compare the row
    // versions as well as contents to detect any update on the replay path.
    let publication_state = || {
        sqlx::query_as::<_, (String, Value, String, Value)>(
            "SELECT s.xmin::text, to_jsonb(s), f.xmin::text, to_jsonb(f)
             FROM plat3_closure_snapshots s CROSS JOIN plat3_closure_feed f
             WHERE s.account_id=$1 AND f.id=1",
        )
        .bind(account)
        .fetch_one(&db.pool)
    };
    let before_replay = publication_state().await?;
    assert_eq!(
        publish_projection(snapshot.clone()).await?,
        StatusCode::OK,
        "retry of the retained terminal projection after watermark advance"
    );
    restored
        .ingest_projection(&db.pool, &snapshot, &seed().sign(&snapshot).to_bytes())
        .await?;
    let mut stale = projection.clone();
    stale.source_observed_at = (wire::number(&stale.source_observed_at, true)? - 1).to_string();
    assert_eq!(
        publish_projection(serde_json::to_vec(&stale)?).await?,
        StatusCode::SERVICE_UNAVAILABLE,
        "the same epoch and revision with different bytes is not a replay"
    );
    assert_eq!(publication_state().await?, before_replay);
    assert_eq!(
        s.latest_status(account)
            .await?
            .ok_or("missing closure")?
            .game,
        GameState::Unavailable
    );
    assert_eq!(
        operator_status(&db.pool, &t.id.to_string())
            .await?
            .ok_or("missing closure")?
            .game,
        GameState::Unavailable
    );

    projection.projection_epoch = watermark.projection_epoch;
    projection.projection_revision = "1".into();
    let mut conflicting = projection.clone();
    conflicting.closures[0].proof_sha256 = wire::hex(&digest(b"other terminal proof"));
    let bytes = serde_json::to_vec(&conflicting)?;
    assert!(matches!(
        restored
            .ingest_projection(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
            .await,
        Err(Error::NoPending)
    ));
    let bytes = serde_json::to_vec(&projection)?;
    for _ in 0..2 {
        let refreshed = restored
            .ingest_projection(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
            .await;
        assert!(
            refreshed.is_ok(),
            "current terminal projection: {refreshed:?}"
        );
    }
    assert_eq!(s.latest_status(account).await?.as_ref(), Some(&status));
    assert_eq!(
        operator_status(&db.pool, &t.id.to_string()).await?.as_ref(),
        Some(&status)
    );
    // The snapshot may also announce the next epoch before its watermark.
    projection.projection_epoch = "7".into();
    let bytes = serde_json::to_vec(&projection)?;
    restored
        .ingest_projection(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
        .await?;
    assert_eq!(s.latest_status(account).await?.as_ref(), Some(&status));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM plat3_closure_commands WHERE termination_id=$1 AND command='ResolveAccountClosure'")
            .bind(t.id).fetch_one(&db.pool).await?,
        1
    );
    db.close().await
}

#[tokio::test]
async fn postgres_lifecycle_waits_for_gold_release_to_previous_leader() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let (account, seller, leader) = (
        db.account().await?,
        db.account().await?,
        db.account().await?,
    );
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let t = request(&service(&db, b.clone()), account).await;
    let request = serde_json::to_vec(&wire::LifecycleRequest {
        contract_version: 2,
        operation: "ReadAccountClosureLifecycleV1".into(),
        source_authority: "oteryn:character-authority:primary".into(),
        account_id: account.to_string(),
        termination_id: t.id.to_string(),
        recovery_generation: "3".into(),
        audience: "OTERYN_PLATFORM_CHARACTER_AUTHORITY".into(),
    })?;
    let listing = Uuid::now_v7();
    let (previous_hold, new_hold, release) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    // State committed by the bid worker after the leader changes to B and
    // before it consumes the audited release receipt for A.
    let mut tx = db.pool.begin().await?;
    sqlx::query("INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at,leader,leader_max,reservation)
                 VALUES($1,$2,'item','auction','gold',20,false,'active',now()+interval '1 day',$3,30,$1)")
        .bind(listing).bind(seller).bind(leader).execute(&mut *tx).await?;
    for (operation, command, buyer, revision) in [
        (previous_hold, "HoldBazaarGold", account, 1_i64),
        (new_hold, "HoldBazaarGold", leader, 2),
        (release, "ReleaseBazaarGold", account, 3),
    ] {
        sqlx::query("INSERT INTO bazaar_game_outbox(operation_id,issuance_key,listing_id,actor_id,command,source_revision,intent,binding_digest,projection_epoch,recovery_generation)
                     VALUES($1,$1::uuid::text,$2,$3,$4,$5,jsonb_build_object('buyer_account_id',$6::uuid::text)::text,repeat('a',64),3,3)")
            .bind(operation).bind(listing).bind(seller).bind(command).bind(revision).bind(buyer)
            .execute(&mut *tx).await?;
    }
    sqlx::query("INSERT INTO bazaar_authority_gold_bids(request_id,listing_id,buyer,character_id,maximum,hold_operation_id,phase,release_operation_id,release_accepted)
                 VALUES($2,$1,$3,uuidv7(),20,$2,'accepted',NULL,false),
                       ($4,$1,$5,uuidv7(),30,$4,'releasing',$6,true)")
        .bind(listing).bind(previous_hold).bind(account).bind(new_hold).bind(leader).bind(release)
        .execute(&mut *tx).await?;
    tx.commit().await?;
    let pending: wire::LifecycleObservation =
        serde_json::from_slice(&b.read_lifecycle(&db.pool, &request).await?)?;
    assert!(
        !pending.financial_obligations_clear,
        "Game still holds the previous leader's gold"
    );

    // The bid remains releasing until the worker accepts committed evidence.
    let mut tx = db.pool.begin().await?;
    sqlx::query("INSERT INTO bazaar_authority_receipts(operation_id,recovery_generation,source_authority,intent_digest,receipt_digest,receipt,outcome)
                 VALUES($1,3,'oteryn:character-authority:primary',repeat('a',64),repeat('b',64),
                        '{\"result_data\":{\"remaining_held\":\"0\",\"hold_state\":\"RELEASED\"}}','COMMITTED')")
        .bind(release).execute(&mut *tx).await?;
    sqlx::query("UPDATE bazaar_authority_gold_bids SET phase='accepted' WHERE request_id=$1")
        .bind(new_hold)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let released: wire::LifecycleObservation =
        serde_json::from_slice(&b.read_lifecycle(&db.pool, &request).await?)?;
    assert!(released.financial_obligations_clear);
    db.close().await
}

#[tokio::test]
async fn postgres_operator_reconciles_retained_close_only_with_fresh_restore_evidence() -> TestResult
{
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery.clone());
    let s = service(&db, b.clone());
    let actor = db.account().await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(actor).execute(&db.pool).await?;
    let account = db.account().await?;
    let (termination, intent) = issue(&db, &s, account).await;
    let (original, mut projection) = publish(&db, &b, &intent, true).await;

    let mut conflict = Receipt::parse(&original)?;
    conflict.outcome = "REJECTED".into();
    conflict.result_code = "CHAR_CMD_ACCOUNT_CLOSE_OBLIGATION".into();
    conflict.result_data = None;
    let conflict = serde_json::to_vec(&conflict)?;
    assert!(matches!(
        b.ingest_receipt(&db.pool, &conflict, &seed().sign(&conflict).to_bytes())
            .await,
        Err(Error::Conflict)
    ));
    recovery.0.store(5, Ordering::SeqCst);

    // A higher revision within the old epoch would supersede the archived
    // snapshot, but cannot attest that the receipt survived the restore.
    projection.projection_revision =
        (wire::number(&projection.projection_revision, true)? + 1).to_string();
    let old_epoch = serde_json::to_vec(&projection)?;
    b.ingest_projection(&db.pool, &old_epoch, &seed().sign(&old_epoch).to_bytes())
        .await?;
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, actor, termination.id, &digest(&old_epoch))
            .await,
        Err(Error::UnknownState | Error::Conflict)
    ));

    let now: i64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
        .fetch_one(&db.pool)
        .await?;
    let (_, _, mut watermark) = publications(&intent, now, &b.authority);
    projection.projection_epoch = "4".into();
    projection.source_observed_at = now.to_string();
    let fresh = serde_json::to_vec(&projection)?;
    b.ingest_projection(&db.pool, &fresh, &seed().sign(&fresh).to_bytes())
        .await?;
    watermark.projection_epoch = projection.projection_epoch.clone();
    let watermark = serde_json::to_vec(&watermark)?;
    b.ingest_watermark(&db.pool, &watermark, &seed().sign(&watermark).to_bytes())
        .await?;
    let hash = digest(&fresh);
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, actor, termination.id, &hash)
            .await,
        Err(Error::UnknownState | Error::Conflict)
    ));

    sqlx::query("UPDATE account_character_feed SET highest_epoch='4',watermark_epoch='4',complete_through=$1,observed_at=$1 WHERE id=1")
        .bind(now).execute(&db.pool).await?;
    sqlx::query("UPDATE account_character_snapshots SET projection_epoch='4',projection_revision='1',source_observed_at=$2 WHERE account_id=$1")
        .bind(account).bind(now).execute(&db.pool).await?;
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, actor, termination.id, &digest(&old_epoch))
            .await,
        Err(Error::UnknownState | Error::Conflict)
    ));
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, account, termination.id, &hash)
            .await,
        Err(Error::Unauthorized)
    ));
    assert_eq!(
        b.inspect_quarantine(&db.pool, actor, termination.id)
            .await?
            .ok_or("quarantine missing")?
            .receipt_sha256,
        Some(wire::hex(&digest(&original)))
    );
    assert!(
        b.reconcile_quarantine(&db.pool, actor, termination.id, &hash)
            .await?
    );
    assert!(
        b.inspect_quarantine(&db.pool, actor, termination.id)
            .await?
            .is_none()
    );
    assert_eq!(s.run_worker(100).await?.finalized, 1);
    db.close().await
}

#[tokio::test]
async fn postgres_operator_reconciles_only_matching_current_closure_evidence() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery.clone());
    let s = service(&db, b.clone());
    let actor = db.account().await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(actor).execute(&db.pool).await?;

    let account = db.account().await?;
    let (t, intent) = issue(&db, &s, account).await;
    let (original, mut projection) = publish(&db, &b, &intent, true).await;
    let original_snapshot = serde_json::to_vec(&projection)?;
    let mut conflicting_receipt = Receipt::parse(&original)?;
    conflicting_receipt.outcome = "REJECTED".into();
    conflicting_receipt.result_code = "CHAR_CMD_ACCOUNT_CLOSE_OBLIGATION".into();
    conflicting_receipt.result_data = None;
    let alternative = serde_json::to_vec(&conflicting_receipt)?;
    assert!(matches!(
        b.ingest_receipt(
            &db.pool,
            &alternative,
            &seed().sign(&alternative).to_bytes()
        )
        .await,
        Err(Error::Conflict)
    ));
    let mut conflicting_projection = projection.clone();
    conflicting_projection.closures.clear();
    let conflicting_snapshot = serde_json::to_vec(&conflicting_projection)?;
    assert!(matches!(
        b.ingest_projection(
            &db.pool,
            &conflicting_snapshot,
            &seed().sign(&conflicting_snapshot).to_bytes()
        )
        .await,
        Err(Error::Conflict)
    ));

    assert!(matches!(
        b.inspect_quarantine(&db.pool, account, t.id).await,
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        boundary(Settings::default(), recovery.clone())
            .inspect_quarantine(&db.pool, actor, t.id)
            .await,
        Err(Error::Disabled)
    ));
    let initial = b
        .inspect_quarantine(&db.pool, actor, t.id)
        .await?
        .ok_or("quarantine missing")?;
    assert!(initial.receipt_quarantined && initial.projection_quarantined);
    assert_eq!(initial.receipt_sha256, Some(wire::hex(&digest(&original))));
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, actor, t.id, &digest(&original_snapshot))
            .await,
        Err(Error::UnknownState)
    ));

    // The new revision is authentic but contradicts the retained receipt.
    conflicting_projection
        .closures
        .clone_from(&projection.closures);
    conflicting_projection.closures[0].proof_sha256 = wire::hex(&digest(b"other proof"));
    conflicting_projection.projection_revision =
        (wire::number(&projection.projection_revision, true)? + 1).to_string();
    let ambiguous = serde_json::to_vec(&conflicting_projection)?;
    assert!(matches!(
        b.ingest_projection(&db.pool, &ambiguous, &seed().sign(&ambiguous).to_bytes())
            .await,
        Err(Error::UnknownState)
    ));
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, actor, t.id, &digest(&ambiguous))
            .await,
        Err(Error::UnknownState)
    ));

    projection.projection_revision =
        (wire::number(&projection.projection_revision, true)? + 2).to_string();
    let matching = serde_json::to_vec(&projection)?;
    assert!(matches!(
        b.ingest_projection(&db.pool, &matching, &seed().sign(&matching).to_bytes())
            .await,
        Err(Error::UnknownState)
    ));
    let mut stale_config = runtime_config(true);
    stale_config.recovery_generation = Some(2);
    let stale = stale_config
        .boundary(Arc::new(Local), true)?
        .ok_or("disabled")?;
    assert!(matches!(
        stale
            .reconcile_quarantine(&db.pool, actor, t.id, &digest(&matching))
            .await,
        Err(Error::UnknownState)
    ));
    recovery.0.store(4, Ordering::SeqCst);
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, actor, t.id, &digest(&matching))
            .await,
        Err(Error::UnknownState | Error::Conflict)
    ));
    recovery.0.store(3, Ordering::SeqCst);
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, actor, t.id, &digest(&ambiguous))
            .await,
        Err(Error::UnknownState)
    ));
    assert_eq!(s.run_worker(100).await?.blocked, 1);
    let still_quarantined = b
        .inspect_quarantine(&db.pool, actor, t.id)
        .await?
        .ok_or("quarantine cleared")?;
    assert!(still_quarantined.receipt_quarantined && still_quarantined.projection_quarantined);
    assert_eq!(still_quarantined.receipt_sha256, initial.receipt_sha256);

    let result = Receipt::parse(&original)?
        .result_data
        .ok_or("closure result missing")?;
    sqlx::query(
        "UPDATE account_character_snapshots SET projection_revision='1' WHERE account_id=$1",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, actor, t.id, &digest(&matching))
            .await,
        Err(Error::UnknownState)
    ));
    sqlx::query(
        "UPDATE account_character_snapshots SET projection_revision=$2 WHERE account_id=$1",
    )
    .bind(account)
    .bind(result.projection_revision)
    .execute(&db.pool)
    .await?;
    let hash = digest(&matching);
    let (first, second) = tokio::join!(
        b.reconcile_quarantine(&db.pool, actor, t.id, &hash),
        b.reconcile_quarantine(&db.pool, actor, t.id, &hash),
    );
    assert_ne!(
        first?, second?,
        "only one operator may release the quarantine"
    );
    assert!(b.inspect_quarantine(&db.pool, actor, t.id).await?.is_none());

    let operation = wire::id(&intent.operation_id)?;
    let retained: Vec<u8> =
        sqlx::query_scalar("SELECT receipt FROM plat3_closure_receipts WHERE operation_id=$1")
            .bind(operation)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(retained, original);
    let rejected: Vec<u8> = sqlx::query_scalar(
        "SELECT receipt FROM plat3_closure_receipt_conflicts WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(rejected, alternative);
    for bytes in [&original_snapshot, &conflicting_snapshot] {
        let archived: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM plat3_closure_projection_evidence WHERE account_id=$1 AND snapshot=$2)")
            .bind(account).bind(bytes).fetch_one(&db.pool).await?;
        assert!(archived);
    }
    let decisions: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='account.closure.reconciled' AND target=$1 AND actor=$2")
        .bind(t.id.to_string()).bind(actor).fetch_one(&db.pool).await?;
    assert_eq!(decisions, 1);
    // Delivery may repeat the contradictory publication after adjudication.
    assert!(matches!(
        b.ingest_receipt(
            &db.pool,
            &alternative,
            &seed().sign(&alternative).to_bytes()
        )
        .await,
        Err(Error::Conflict)
    ));
    assert!(b.inspect_quarantine(&db.pool, actor, t.id).await?.is_none());
    assert!(s.finalize(account).await?);
    assert!(!s.finalize(account).await?);
    db.close().await
}

#[tokio::test]
async fn postgres_http_first_close_receipt_after_restore_finalizes_from_surviving_bytes()
-> TestResult {
    first_close_receipt_after_restore(false).await
}

#[tokio::test]
async fn postgres_http_first_close_receipt_recovers_quarantined_projection() -> TestResult {
    first_close_receipt_after_restore(true).await
}

async fn first_close_receipt_after_restore(quarantined: bool) -> TestResult {
    use axum::http::StatusCode;

    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let original = durable_boundary(settings(), 3);
    let account = db.account().await?;
    let (termination, intent) = issue(&db, &service(&db, original.clone()), account).await;
    let timestamp = wire::time(&intent.issued_at_source)?;
    let (raw, mut projection, mut watermark) =
        publications(&intent, timestamp, &original.authority);
    acknowledged_restore(&db, &original.authority, 4, 5).await;
    let restored = durable_boundary(settings(), 5);
    let app = ClosureHttp::new(&db, restored.clone());
    let disabled = ClosureHttp::new(&db, durable_boundary(Settings::default(), 5));
    assert_eq!(
        disabled.status(RECEIPT_PATH, &raw).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        app.post(RECEIPT_PATH, &raw, false).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.status(RECEIPT_PATH, b"{}").await,
        StatusCode::BAD_REQUEST
    );
    assert!(!app.status(RECEIPT_PATH, &raw).await.is_success());
    assert_eq!(app.pending().await, vec![intent.operation_id.clone()]);

    projection.projection_epoch = "4".into();
    watermark
        .projection_epoch
        .clone_from(&projection.projection_epoch);
    // A newer complete feed that names another digest cannot qualify the receipt.
    let mut wrong = projection.clone();
    wrong.closures[0].receipt_digest = wire::hex(&digest(b"other receipt"));
    assert_eq!(
        app.status(PROJECTION_PATH, &serde_json::to_vec(&wrong)?)
            .await,
        StatusCode::OK
    );
    assert_eq!(
        app.status(WATERMARK_PATH, &serde_json::to_vec(&watermark)?)
            .await,
        StatusCode::OK
    );
    publish_empty_portfolio(&db, &restored, &intent, timestamp).await;
    assert!(!app.status(RECEIPT_PATH, &raw).await.is_success());
    if quarantined {
        assert_eq!(
            app.status(PROJECTION_PATH, &serde_json::to_vec(&projection)?)
                .await,
            StatusCode::CONFLICT
        );
        assert!(!app.status(RECEIPT_PATH, &raw).await.is_success());
    }
    projection.projection_revision = "2".into();
    assert_eq!(
        app.status(PROJECTION_PATH, &serde_json::to_vec(&projection)?)
            .await,
        if quarantined {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::OK
        }
    );
    assert!(
        !app.status(RECEIPT_PATH, &raw).await.is_success(),
        "the older portfolio is insufficient"
    );

    advance_portfolio_epoch(&db, account, "4").await?;
    let worker = service(&db, durable_boundary(settings(), 5));
    assert_eq!(worker.run_worker(100).await?.blocked, 1);
    let (first, duplicate) = tokio::join!(
        app.status(RECEIPT_PATH, &raw),
        app.status(RECEIPT_PATH, &raw)
    );
    assert_eq!((first, duplicate), (StatusCode::OK, StatusCode::OK));
    assert!(app.pending().await.is_empty());
    assert_eq!(
        ClosureHttp::new(&db, durable_boundary(settings(), 5))
            .status(RECEIPT_PATH, &raw)
            .await,
        StatusCode::OK
    );
    let (retained, payload): (Vec<u8>, Vec<u8>) = sqlx::query_as(
        "SELECT r.receipt,a.payload FROM plat3_closure_receipts r JOIN plat3_closure_audit_outbox a USING(operation_id) WHERE r.operation_id=$1",
    )
    .bind(wire::id(&intent.operation_id)?)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(retained, raw);
    let payload = AccountClosureDecisionV1::decode(payload.as_slice())?;
    assert_eq!(payload.receipt, raw);
    assert_eq!(payload.recovery_generation, 3);
    if quarantined {
        assert_eq!(worker.run_worker(100).await?.blocked, 1);
        let actor = db.account().await?;
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
            .bind(actor).execute(&db.pool).await?;
        let hash = digest(&serde_json::to_vec(&projection)?);
        assert!(
            restored
                .reconcile_quarantine(&db.pool, actor, termination.id, &hash)
                .await?
        );
    }
    assert_eq!(worker.run_worker(100).await?.finalized, 1);
    assert_eq!(worker.run_worker(100).await?.finalized, 0);
    assert_eq!(
        worker
            .latest_status(account)
            .await?
            .ok_or("closure missing")?
            .platform,
        PlatformState::Finalized
    );
    let resolve: Vec<u8> = sqlx::query_scalar(
        "SELECT intent FROM plat3_closure_commands WHERE termination_id=$1 AND command='ResolveAccountClosure'",
    ).bind(termination.id).fetch_one(&db.pool).await?;
    assert_eq!(Intent::parse(&resolve)?.expected_recovery_generation, "5");
    db.close().await
}

#[tokio::test]
async fn postgres_operator_reconciles_surviving_cancel_receipt() -> TestResult {
    reconcile_surviving_resolution(false).await
}

#[tokio::test]
async fn postgres_operator_reconciles_surviving_finalize_receipt() -> TestResult {
    reconcile_surviving_resolution(true).await
}

async fn reconcile_surviving_resolution(finalize: bool) -> TestResult {
    use axum::http::StatusCode;

    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let b = durable_boundary(settings(), 3);
    let app = ClosureHttp::new(&db, b.clone());
    let s = service(&db, b.clone());
    let actor = db.account().await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(actor).execute(&db.pool).await?;
    let account = db.account().await?;
    let (termination, close) = issue(&db, &s, account).await;
    let (_, projection) = publish(&db, &b, &close, true).await;
    let state = if finalize {
        assert!(s.finalize(account).await?);
        "FINALIZED"
    } else {
        s.cancel(
            account,
            &ActorProof(account.to_string()),
            "termination test password",
        )
        .await?;
        "CANCELLED"
    };
    let raw: Vec<u8> = sqlx::query_scalar(
        "SELECT intent FROM plat3_closure_commands WHERE termination_id=$1 AND command='ResolveAccountClosure'",
    ).bind(termination.id).fetch_one(&db.pool).await?;
    let resolution = Intent::parse(&raw)?;
    let (mut receipt, raw, mut projection) =
        resolution_publications(&resolution, projection, state)?;
    assert_eq!(
        app.status(PROJECTION_PATH, &serde_json::to_vec(&projection)?)
            .await,
        StatusCode::OK
    );
    let mut conflict = projection.clone();
    conflict.closures[0].proof_sha256 = wire::hex(&digest(b"contradictory result"));
    assert_eq!(
        app.status(PROJECTION_PATH, &serde_json::to_vec(&conflict)?)
            .await,
        StatusCode::CONFLICT
    );
    assert_eq!(app.status(RECEIPT_PATH, &raw).await, StatusCode::OK);
    receipt.outcome = "REJECTED".into();
    receipt.result_code = "CHAR_CMD_ACCOUNT_CLOSE_RESOLUTION_CONFLICT".into();
    receipt.result_data = None;
    assert_eq!(
        app.status(RECEIPT_PATH, &serde_json::to_vec(&receipt)?)
            .await,
        StatusCode::CONFLICT
    );
    let old_quarantine = b
        .inspect_quarantine(&db.pool, actor, termination.id)
        .await?
        .ok_or("quarantine missing")?;
    assert!(old_quarantine.projection_quarantined);
    assert!(old_quarantine.receipt_quarantined);

    acknowledged_restore(&db, &b.authority, 4, 5).await;
    let restored = durable_boundary(settings(), 5);
    let restored_app = ClosureHttp::new(&db, restored.clone());
    assert_eq!(
        restored_app.status(RECEIPT_PATH, &raw).await,
        StatusCode::OK
    );
    // A same-epoch revision supersedes the archived snapshot only.
    projection.projection_revision = "3".into();
    let bytes = serde_json::to_vec(&projection)?;
    assert_eq!(
        restored_app.status(PROJECTION_PATH, &bytes).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(matches!(
        restored
            .reconcile_quarantine(&db.pool, actor, termination.id, &digest(&bytes))
            .await,
        Err(Error::UnknownState)
    ));

    projection.projection_epoch = "4".into();
    projection.projection_revision = "1".into();
    let fresh = serde_json::to_vec(&projection)?;
    assert_eq!(
        restored_app.status(PROJECTION_PATH, &fresh).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(matches!(
        restored
            .reconcile_quarantine(&db.pool, actor, termination.id, &digest(&fresh))
            .await,
        Err(Error::UnknownState)
    ));
    let mut watermark = Watermark::parse(include_bytes!("../fixtures/watermark.json"))?;
    watermark.source_authority.clone_from(&b.authority);
    watermark
        .projection_epoch
        .clone_from(&projection.projection_epoch);
    watermark
        .complete_through
        .clone_from(&projection.source_observed_at);
    watermark
        .observed_at
        .clone_from(&projection.source_observed_at);
    assert_eq!(
        restored_app
            .status(WATERMARK_PATH, &serde_json::to_vec(&watermark)?)
            .await,
        StatusCode::OK
    );

    let hash = digest(&fresh);
    assert!(matches!(
        restored
            .reconcile_quarantine(&db.pool, account, termination.id, &hash)
            .await,
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        restored
            .reconcile_quarantine(&db.pool, actor, termination.id, &digest(&bytes))
            .await,
        Err(Error::UnknownState)
    ));
    assert!(
        restored
            .reconcile_quarantine(&db.pool, actor, termination.id, &hash)
            .await?
    );
    assert!(
        !restored
            .reconcile_quarantine(&db.pool, actor, termination.id, &hash)
            .await?
    );
    assert!(
        restored
            .inspect_quarantine(&db.pool, actor, termination.id)
            .await?
            .is_none()
    );
    let status = operator_status(&db.pool, &termination.id.to_string())
        .await?
        .ok_or("status missing")?;
    assert_eq!(status.game, GameState::Confirmed);
    assert_eq!(s.latest_status(account).await?.as_ref(), Some(&status));
    let audit: Value = sqlx::query_scalar(
        "SELECT after FROM audit_log WHERE action='account.closure.reconciled' AND target=$1",
    )
    .bind(termination.id.to_string())
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(audit["recovery_generation"], 5);
    assert_eq!(audit["receipt_sha256"], wire::hex(&digest(&raw)));
    db.close().await
}

#[tokio::test]
async fn postgres_http_rolled_back_refusal_waits_for_current_generation_reply() -> TestResult {
    use axum::http::StatusCode;

    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let original = durable_boundary(settings(), 4);
    let s = service(&db, original.clone());
    let account = db.account().await?;
    let (termination, close) = issue(&db, &s, account).await;
    s.cancel(
        account,
        &ActorProof(account.to_string()),
        "termination test password",
    )
    .await?;
    let raw: Vec<u8> = sqlx::query_scalar(
        "SELECT intent FROM plat3_closure_commands WHERE termination_id=$1 AND command='ResolveAccountClosure'",
    ).bind(termination.id).fetch_one(&db.pool).await?;
    let resolution = Intent::parse(&raw)?;
    let now = wire::time(&resolution.issued_at_source)?;
    let (_, base, _) = publications(&close, now, &original.authority);
    let (mut reply, _, _) = resolution_publications(&resolution, base, "CANCELLED")?;
    reply.outcome = "REJECTED".into();
    reply.result_code = "CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION".into();
    reply.result_data = None;

    acknowledged_restore(&db, &original.authority, 4, 5).await;
    let app = ClosureHttp::new(&db, durable_boundary(settings(), 5));
    assert_eq!(
        app.status(RECEIPT_PATH, &serde_json::to_vec(&reply)?).await,
        StatusCode::CONFLICT
    );
    assert!(app.pending().await.contains(&resolution.operation_id));
    reply.recovery_generation = "5".into();
    let current = serde_json::to_vec(&reply)?;
    assert_eq!(app.status(RECEIPT_PATH, &current).await, StatusCode::OK);
    let pending = app.pending().await;
    assert!(!pending.contains(&resolution.operation_id));
    assert!(pending.contains(&close.operation_id));
    let next: Vec<u8> = sqlx::query_scalar(
        "SELECT intent FROM plat3_closure_commands WHERE termination_id=$1 AND command='ResolveAccountClosure' ORDER BY source_revision DESC LIMIT 1",
    ).bind(termination.id).fetch_one(&db.pool).await?;
    let next = Intent::parse(&next)?;
    assert!(pending.contains(&next.operation_id));
    assert_eq!(next.expected_recovery_generation, "5");
    assert_eq!(next.lifecycle_generation, resolution.lifecycle_generation);
    assert_eq!(next.decision, resolution.decision);
    assert_eq!(app.status(RECEIPT_PATH, &current).await, StatusCode::OK);
    db.close().await
}
