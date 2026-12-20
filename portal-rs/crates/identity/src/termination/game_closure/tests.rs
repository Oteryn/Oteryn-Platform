#![allow(clippy::unwrap_used, clippy::panic)]
use super::super::{
    status::{GameState, PlatformState, operator_status},
    tests::Database,
};
use super::*;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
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
// Pause a restore disposition after its exclusive fence, before its actor and
// RBAC locks. Observe the real caller waiting in PostgreSQL before continuing.
async fn during_restore<T>(
    pool: &PgPool,
    restore_actor: Uuid,
    check_rbac: bool,
    call: impl Future<Output = T>,
) -> std::result::Result<T, Box<dyn std::error::Error>> {
    let mut restore = pool.begin().await?;
    sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE")
        .execute(&mut *restore)
        .await?;
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *restore)
        .await?;
    let wait = async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                 WHERE wait_event_type='Lock' AND $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::pin!(call);
    tokio::select! {
        _ = &mut call => return Err("closure finished without waiting for restore".into()),
        waiting = tokio::time::timeout(std::time::Duration::from_secs(2), wait) => waiting??,
    }
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE NOWAIT")
        .bind(restore_actor)
        .fetch_one(&mut *restore)
        .await?;
    if check_rbac {
        let held: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory'
                AND classid=0 AND objid=71010 AND objsubid=1 AND mode='ExclusiveLock'
                AND granted AND $1=ANY(pg_blocking_pids(pid)))",
        )
        .bind(holder)
        .fetch_one(&mut *restore)
        .await?;
        assert!(
            !held,
            "closure must wait for restore before taking the exclusive RBAC fence"
        );
    }
    restore.commit().await?;
    Ok(call.await)
}

// Hold a restore disposition's fence and then its actor lock, the restore
// protocol order, for the whole sweep transaction. A sweep that takes the
// restore fence first yields there when its 50 ms lock budget expires, before
// any write. One that reached the account first would skip the share-locked
// row and return without waiting on the fence. With the fence free, the sweep
// must skip a share-locked account rather than wait on it.
async fn sweep_yields_to_restore(
    pool: &PgPool,
    sweep: &Terminations,
    account: Uuid,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
        .bind(account)
        .fetch_one(&mut *holder)
        .await?;
    let skipped = sweep.finalize(account).await;
    holder.rollback().await?;
    if !matches!(skipped, Ok(false)) {
        return Err(format!("sweep must skip a locked account, got {skipped:?}").into());
    }
    let mut restore = pool.begin().await?;
    sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE")
        .execute(&mut *restore)
        .await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
        .bind(account)
        .fetch_one(&mut *restore)
        .await?;
    let swept = sweep.finalize(account).await;
    restore.rollback().await?;
    match swept {
        Err(Error::Database(error))
            if error.as_database_error().and_then(|e| e.code()).as_deref() == Some("55P03") =>
        {
            Ok(())
        }
        other => Err(format!("sweep must wait on the restore fence first, got {other:?}").into()),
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

#[tokio::test]
async fn pre_game_requests_remain_cancellable_or_are_adopted_once_when_due() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let game = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let service = service(&db, game);
    let (cancelled, adoptable, unverified) = (
        db.account().await?,
        db.account().await?,
        db.account().await?,
    );
    let mut rows = Vec::new();
    for account in [cancelled, adoptable, unverified] {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO account_terminations(account_id,scheduled_for)
             VALUES($1,now()+interval '14 days') RETURNING id",
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
        if account != unverified {
            sqlx::query("INSERT INTO account_termination_events(termination_id,kind) VALUES($1,'requested')")
                .bind(id).execute(&db.pool).await?;
        }
        rows.push(id);
    }
    let password = "termination test password";
    assert!(matches!(
        service
            .cancel(cancelled, &ActorProof(adoptable.to_string()), password)
            .await,
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        service
            .cancel(unverified, &ActorProof(unverified.to_string()), password)
            .await,
        Err(Error::UnknownState)
    ));
    service
        .cancel(cancelled, &ActorProof(cancelled.to_string()), password)
        .await?;
    assert_eq!(
        service
            .latest_status(cancelled)
            .await?
            .ok_or("missing cancellation")?
            .platform,
        PlatformState::Cancelled
    );
    db.due(rows[1]).await?;
    db.due(rows[2]).await?;
    for _ in 0..2 {
        assert_eq!(service.run_worker(10).await?.blocked, 2);
    }
    let issued: Vec<Uuid> = sqlx::query_scalar("SELECT termination_id FROM plat3_closure_commands")
        .fetch_all(&db.pool)
        .await?;
    assert_eq!(issued, vec![rows[1]]);
    db.close().await
}

fn publications(intent: &Intent, now: i64, authority: &str) -> (Vec<u8>, Projection, Watermark) {
    let mut receipt = Receipt::parse(&vectors().remove(1).1).unwrap();
    receipt.command.clone_from(&intent.command);
    receipt.operation_id = intent.operation_id.clone();
    receipt.decided_at = intent.issued_at_source.clone();
    receipt.recovery_generation = intent.expected_recovery_generation.clone();
    let result = receipt.result_data.as_mut().unwrap();
    result.account_id = intent.account_id.clone();
    result.termination_id = intent.termination_id.clone();
    result.lifecycle_generation = intent.lifecycle_generation.clone();
    if let Some(decision) = intent.decision.as_deref() {
        result.closure_state = if decision == "CANCEL" {
            "CANCELLED"
        } else {
            "FINALIZED"
        }
        .into();
    }
    let closure_state = result.closure_state.clone();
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
    record.closure_state = closure_state;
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
async fn publish_empty_portfolio(db: &Database, b: &GameBoundary, intent: &Intent, now: i64) {
    sqlx::query("UPDATE account_character_feed SET highest_epoch='3',watermark_epoch='3',source_authority=$1,complete_through=$2,observed_at=$2 WHERE id=1").bind(&b.portfolio_authority).bind(now).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,$2,'3','12',$3,$4)").bind(wire::id(&intent.account_id).unwrap()).bind(&b.portfolio_authority).bind(now).bind(digest(b"empty test portfolio")).execute(&db.pool).await.unwrap();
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
    sqlx::query("UPDATE accounts SET display_name='Żółty Lis',profile_display_name='legacy name' WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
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
                AND a.display_name='' AND a.profile_display_name='' AND a.email='terminated+'||a.id::text AND t.finalized_at IS NOT NULL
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
async fn seed_surviving_close_restore(
    db: &Database,
    authority: &str,
    generation: u64,
    now: i64,
) -> TestResult {
    let event = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO character_restore_notices
             (restore_event_id,notice_json,new_recovery_generation,received_at,acknowledged_at)
         VALUES ($1,$2,$3,to_timestamp($4::bigint-6),to_timestamp($4::bigint-6))",
    )
    .bind(event)
    .bind(
        serde_json::json!({
            "source_authority": authority,
            "restored_generation": (generation - 1).to_string(),
        })
        .to_string(),
    )
    .bind(format!("{generation:020}"))
    .bind(now)
    .execute(&db.pool)
    .await?;
    Ok(())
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

    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(&db.pool)
            .await?;
    let (_, _, mut watermark) = publications(&intent, now, &b.authority);
    projection.projection_epoch = "4".into();
    projection.source_observed_at = now.to_string();
    let snapshot = serde_json::to_vec(&projection)?;
    b.ingest_projection(&db.pool, &snapshot, &seed().sign(&snapshot).to_bytes())
        .await?;
    watermark
        .projection_epoch
        .clone_from(&projection.projection_epoch);
    let bytes = serde_json::to_vec(&watermark)?;
    b.ingest_watermark(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
        .await?;
    assert_eq!(s.run_worker(100).await?.blocked, 1);

    let fresh = now + 1;
    seed_surviving_close_restore(&db, &b.authority, 5, fresh).await?;
    sqlx::query("UPDATE account_character_feed SET highest_epoch='4',watermark_epoch='4',complete_through=$1,observed_at=$1 WHERE id=1")
        .bind(fresh).execute(&db.pool).await?;
    sqlx::query("UPDATE account_character_snapshots SET projection_epoch='4',projection_revision='1',source_observed_at=$2 WHERE account_id=$1")
        .bind(account).bind(fresh).execute(&db.pool).await?;
    assert_eq!(
        s.run_worker(100).await?.blocked,
        1,
        "closure cut precedes the restore floor"
    );

    projection.source_observed_at = fresh.to_string();
    projection.projection_revision =
        (wire::number(&projection.projection_revision, true)? + 1).to_string();
    let snapshot = serde_json::to_vec(&projection)?;
    b.ingest_projection(&db.pool, &snapshot, &seed().sign(&snapshot).to_bytes())
        .await?;
    watermark.complete_through = fresh.to_string();
    watermark.observed_at = fresh.to_string();
    let bytes = serde_json::to_vec(&watermark)?;
    b.ingest_watermark(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
        .await?;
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
async fn r2_first_historical_close_receipt_requires_fresh_independent_portfolio() -> TestResult {
    first_historical_close_with_restore_authority(None).await
}

#[tokio::test]
async fn postgres_historical_close_finalizes_with_distinct_restore_notice_authority() -> TestResult
{
    first_historical_close_with_restore_authority(Some("oteryn:restore-notices:primary")).await
}

async fn first_historical_close_with_restore_authority(
    restore_authority: Option<&str>,
) -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let portfolio_authority = "oteryn:portfolio-authority";
    let boundary_at = |generation: &str| -> Result<Arc<GameBoundary>> {
        runtime::Config::load(|key| match key {
            "PORTAL_ACCOUNT_CLOSURE_ENABLED" => Some("true".into()),
            "PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION" => Some(generation.into()),
            "PORTAL_ACCOUNT_CLOSURE_PUBLIC_KEY_HEX" => {
                Some(wire::hex(seed().verifying_key().as_bytes()))
            }
            "OTERYN_LCFA_SOURCE_AUTHORITY" => Some(portfolio_authority.into()),
            "PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY" => restore_authority.map(str::to_owned),
            _ => None,
        })?
        .boundary(Arc::new(Local), true)?
        .ok_or(Error::Disabled)
    };
    let b = boundary_at("3")?;
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (_, intent) = issue(&db, &s, account).await;
    let now: i64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
        .fetch_one(&db.pool)
        .await?;
    let (receipt, mut projection, mut watermark) = publications(&intent, now, &b.authority);
    publish_empty_portfolio(&db, &b, &intent, now).await;

    seed_surviving_close_restore(&db, restore_authority.unwrap_or(&b.authority), 5, now).await?;
    let b = boundary_at("5")?;
    let s = service(&db, b.clone());
    // Receipt refusals release their transaction on drop. Wait for the
    // account row before a sweep that skips locked accounts.
    let wait_for_receipt_rollback = || {
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(account)
            .execute(&db.pool)
    };
    assert!(matches!(
        b.ingest_receipt(&db.pool, &receipt, &[0; 64]).await,
        Err(Error::Unauthorized)
    ));
    for generation in ["4", "6"] {
        let mut wrong_generation = Receipt::parse(&receipt)?;
        wrong_generation.recovery_generation = generation.into();
        let raw = serde_json::to_vec(&wrong_generation)?;
        assert!(matches!(
            b.ingest_receipt(&db.pool, &raw, &seed().sign(&raw).to_bytes())
                .await,
            Err(Error::Conflict)
        ));
    }
    let signature = seed().sign(&receipt).to_bytes();
    assert!(matches!(
        b.ingest_receipt(&db.pool, &receipt, &signature).await,
        Err(Error::UnknownState)
    ));
    wait_for_receipt_rollback().await?;
    assert_eq!(s.run_worker(100).await?.blocked, 1);

    let now: i64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
        .fetch_one(&db.pool)
        .await?;
    watermark.observed_at = now.to_string();
    watermark.complete_through = now.to_string();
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

    assert!(matches!(
        b.ingest_receipt(&db.pool, &receipt, &signature).await,
        Err(Error::UnknownState)
    ));
    sqlx::query("UPDATE account_character_feed SET highest_epoch='4',watermark_epoch='4',complete_through=$1,observed_at=$1 WHERE id=1")
        .bind(now).execute(&db.pool).await?;
    sqlx::query("UPDATE account_character_snapshots SET projection_epoch='4',projection_revision='1',source_observed_at=$2 WHERE account_id=$1")
        .bind(account).bind(now).execute(&db.pool).await?;
    sqlx::query("UPDATE account_character_feed SET source_authority=$1 WHERE id=1")
        .bind(&b.authority)
        .execute(&db.pool)
        .await?;
    assert!(
        matches!(
            b.ingest_receipt(&db.pool, &receipt, &signature).await,
            Err(Error::UnknownState)
        ),
        "wrong feed authority"
    );
    wait_for_receipt_rollback().await?;
    assert_eq!(s.run_worker(100).await?.blocked, 1, "wrong feed authority");
    sqlx::query("UPDATE account_character_feed SET source_authority=$1 WHERE id=1")
        .bind(&b.portfolio_authority)
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE account_character_snapshots SET source_authority=$2 WHERE account_id=$1")
        .bind(account)
        .bind(&b.authority)
        .execute(&db.pool)
        .await?;
    assert!(
        matches!(
            b.ingest_receipt(&db.pool, &receipt, &signature).await,
            Err(Error::UnknownState)
        ),
        "wrong snapshot authority"
    );
    wait_for_receipt_rollback().await?;
    assert_eq!(
        s.run_worker(100).await?.blocked,
        1,
        "wrong snapshot authority"
    );
    sqlx::query("UPDATE account_character_snapshots SET source_authority=$2 WHERE account_id=$1")
        .bind(account)
        .bind(&b.portfolio_authority)
        .execute(&db.pool)
        .await?;
    b.ingest_receipt(&db.pool, &receipt, &signature).await?;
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
async fn postgres_first_historical_close_receipt_can_be_reviewed_after_projection_conflict()
-> TestResult {
    use axum::http::StatusCode;

    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery.clone());
    let account = db.account().await?;
    let actor = r5_operator(&db).await?;
    let (termination, intent) = issue(&db, &service(&db, b.clone()), account).await;
    let now = r5_now(&db).await?;
    let (receipt, mut projection, mut watermark) = publications(&intent, now, &b.authority);
    seed_surviving_close_restore(&db, &b.authority, 5, now).await?;
    recovery.0.store(5, Ordering::SeqCst);

    let post = |path, bytes| r5_ingest(&db, b.clone(), path, bytes, true);
    let send_receipt = || post("character-commands/receipt", receipt.clone());
    assert_eq!(send_receipt().await?, StatusCode::SERVICE_UNAVAILABLE);
    let pending = b.pending_intents(&db.pool, 0, 10).await?;
    assert_eq!(pending.len(), 1);
    assert_eq!(
        Intent::parse(&pending[0])?.operation_id,
        intent.operation_id
    );

    projection.source_observed_at = now.to_string();
    projection.projection_epoch = "4".into();
    watermark
        .projection_epoch
        .clone_from(&projection.projection_epoch);
    let mut wrong = projection.clone();
    wrong.closures[0].receipt_digest = wire::hex(&digest(b"unrelated receipt"));
    assert_eq!(
        post("account-closure", serde_json::to_vec(&wrong)?).await?,
        StatusCode::OK
    );
    assert_eq!(
        post("account-closure/watermark", serde_json::to_vec(&watermark)?).await?,
        StatusCode::OK
    );
    publish_empty_portfolio(&db, &b, &intent, now).await;
    sqlx::query(
        "UPDATE account_character_feed SET highest_epoch='4',watermark_epoch='4' WHERE id=1",
    )
    .execute(&db.pool)
    .await?;
    sqlx::query("UPDATE account_character_snapshots SET projection_epoch='4',projection_revision='1' WHERE account_id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    assert_eq!(send_receipt().await?, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        post("account-closure", serde_json::to_vec(&projection)?).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(send_receipt().await?, StatusCode::SERVICE_UNAVAILABLE);

    projection.projection_revision =
        (wire::number(&projection.projection_revision, true)? + 1).to_string();
    let snapshot = serde_json::to_vec(&projection)?;
    assert_eq!(
        post("account-closure", snapshot.clone()).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );

    let (first, replay) = tokio::join!(send_receipt(), send_receipt());
    assert_eq!((first?, replay?), (StatusCode::OK, StatusCode::OK));
    assert!(b.pending_intents(&db.pool, 0, 10).await?.is_empty());
    let restarted = boundary(settings(), Arc::new(Recovery(AtomicU64::new(5))));
    assert_eq!(
        r5_ingest(
            &db,
            restarted.clone(),
            "character-commands/receipt",
            receipt.clone(),
            true
        )
        .await?,
        StatusCode::OK
    );
    let (retained, payload): (Vec<u8>, Vec<u8>) = sqlx::query_as(
        "SELECT r.receipt,a.payload FROM plat3_closure_receipts r
         JOIN plat3_closure_audit_outbox a USING(operation_id) WHERE r.operation_id=$1",
    )
    .bind(wire::id(&intent.operation_id)?)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(retained, receipt);
    let payload = AccountClosureDecisionV1::decode(payload.as_slice())?;
    assert_eq!(payload.receipt, receipt);
    assert_eq!(payload.recovery_generation, 3);

    let worker = service(&db, restarted.clone());
    assert_eq!(worker.run_worker(100).await?.blocked, 1);
    assert!(
        restarted
            .reconcile_quarantine(&db.pool, actor, termination.id, &digest(&snapshot))
            .await?
    );
    assert_eq!(worker.run_worker(100).await?.finalized, 1);
    assert_eq!(worker.run_worker(100).await?.finalized, 0);
    db.close().await
}

#[tokio::test]
async fn historical_close_replies_advertise_the_restore_proof_floor() -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
    use tower::ServiceExt;
    const FLOOR: &str = "oteryn-closure-proof-not-before";
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let boundary_at = |generation: &str| -> Result<Arc<GameBoundary>> {
        runtime::Config::load(|key| match key {
            "PORTAL_ACCOUNT_CLOSURE_ENABLED" => Some("true".into()),
            "PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION" => Some(generation.into()),
            "PORTAL_ACCOUNT_CLOSURE_PUBLIC_KEY_HEX" => {
                Some(wire::hex(seed().verifying_key().as_bytes()))
            }
            "OTERYN_LCFA_SOURCE_AUTHORITY" => Some("oteryn:portfolio-authority".into()),
            _ => None,
        })?
        .boundary(Arc::new(Local), true)?
        .ok_or(Error::Disabled)
    };
    let b = boundary_at("3")?;
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (_, intent) = issue(&db, &s, account).await;
    let now: i64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
        .fetch_one(&db.pool)
        .await?;
    let (receipt, mut projection, _) = publications(&intent, now, &b.authority);
    let identity = Identity::san("test-character-command")?;
    let identities = Arc::new(IdentityMap::new(vec![Binding {
        identity: identity.clone(),
        group: http::GROUP.into(),
    }])?);
    let app = http::router(
        db.pool.clone(),
        boundary_at("5")?,
        "closure-test".into(),
        identities,
    );
    let post = |path: &str, raw: &[u8]| {
        Request::post(format!("/internal/v1/game-auth/{path}"))
            .header("content-type", "application/json")
            .extension(VerifiedClient::from_verified_tls13_http11(identity.clone()))
            .body(Body::from(raw.to_vec()))
    };
    let accepted = b"{\"contract_version\":2,\"result\":\"accepted\"}".as_slice();
    // Without an acknowledged restore the reply is the unchanged acknowledgement.
    let first = app
        .clone()
        .oneshot(post("character-commands/receipt", &receipt)?)
        .await?;
    assert_eq!(first.status(), StatusCode::OK);
    assert!(!first.headers().contains_key(FLOOR));
    assert_eq!(to_bytes(first.into_body(), 4096).await?, accepted);

    let acknowledged_at = now + 1;
    sqlx::query(
        "INSERT INTO character_restore_notices
             (restore_event_id,notice_json,new_recovery_generation,received_at,acknowledged_at)
         VALUES ($1,$4,$2,to_timestamp($3),to_timestamp($3))",
    )
    .bind(Uuid::now_v7())
    .bind(format!("{:020}", 5))
    .bind(acknowledged_at)
    .bind(
        serde_json::json!({"source_authority": b.authority, "restored_generation": "4"})
            .to_string(),
    )
    .execute(&db.pool)
    .await?;
    let expected = (acknowledged_at + 6).to_string();
    let replay = app
        .clone()
        .oneshot(post("character-commands/receipt", &receipt)?)
        .await?;
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(replay.headers()[FLOOR], expected.as_str());
    assert_eq!(to_bytes(replay.into_body(), 4096).await?, accepted);

    projection.projection_epoch = "4".into();
    let snapshot = serde_json::to_vec(&projection)?;
    let published = app
        .clone()
        .oneshot(post("account-closure", &snapshot)?)
        .await?;
    assert_eq!(published.status(), StatusCode::OK);
    assert_eq!(published.headers()[FLOOR], expected.as_str());
    assert_eq!(to_bytes(published.into_body(), 4096).await?, accepted);

    // A refusal keeps its unchanged failure reply.
    let refused = app.oneshot(post("account-closure", b"{}")?).await?;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert!(!refused.headers().contains_key(FLOOR));
    db.close().await
}

#[tokio::test]
async fn r2_operator_releases_historical_close_only_with_fresh_matching_proof() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery.clone());
    let s = service(&db, b.clone());
    let actor = db.account().await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(actor).execute(&db.pool).await?;
    let account = db.account().await?;
    let (termination, intent) = issue(&db, &s, account).await;
    let (_, mut projection) = publish(&db, &b, &intent, true).await;
    let archived = serde_json::to_vec(&projection)?;
    let mut conflict = projection.clone();
    conflict.closures.clear();
    let raw = serde_json::to_vec(&conflict)?;
    assert!(matches!(
        b.ingest_projection(&db.pool, &raw, &seed().sign(&raw).to_bytes())
            .await,
        Err(Error::Conflict)
    ));

    recovery.0.store(5, Ordering::SeqCst);
    assert!(
        b.reconcile_quarantine(&db.pool, actor, termination.id, &digest(&archived))
            .await
            .is_err()
    );
    let now: i64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
        .fetch_one(&db.pool)
        .await?;
    let (_, _, mut watermark) = publications(&intent, now, &b.authority);
    projection.projection_epoch = "4".into();
    projection.source_observed_at = now.to_string();
    let raw = serde_json::to_vec(&projection)?;
    assert!(matches!(
        b.ingest_projection(&db.pool, &raw, &seed().sign(&raw).to_bytes())
            .await,
        Err(Error::UnknownState)
    ));
    watermark.projection_epoch = "4".into();
    let wm = serde_json::to_vec(&watermark)?;
    b.ingest_watermark(&db.pool, &wm, &seed().sign(&wm).to_bytes())
        .await?;
    let hash = digest(&raw);
    assert!(
        b.reconcile_quarantine(&db.pool, actor, termination.id, &hash)
            .await
            .is_err()
    );
    sqlx::query("UPDATE account_character_feed SET highest_epoch='4',watermark_epoch='4',complete_through=$1,observed_at=$1 WHERE id=1")
        .bind(now).execute(&db.pool).await?;
    sqlx::query("UPDATE account_character_snapshots SET projection_epoch='4',projection_revision='1',source_observed_at=$2 WHERE account_id=$1")
        .bind(account).bind(now).execute(&db.pool).await?;
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, account, termination.id, &hash)
            .await,
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, actor, termination.id, &digest(&archived))
            .await,
        Err(Error::UnknownState)
    ));
    seed_surviving_close_restore(&db, &b.authority, 5, now).await?;
    assert!(
        b.reconcile_quarantine(&db.pool, actor, termination.id, &hash)
            .await?
    );
    assert_eq!(s.run_worker(100).await?.finalized, 1);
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
        assert_eq!(resolution.close_operation_id, Some(intent.operation_id));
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

        let mut receipt = Receipt::parse(&vectors().remove(1).1)?;
        receipt.command = resolution.command.clone();
        receipt.operation_id = resolution.operation_id.clone();
        receipt.decided_at = resolution.issued_at_source.clone();
        if terminal_reject {
            // A terminal rejection is not re-issued, so it must not hold the
            // generation and block every later termination request.
            receipt.outcome = "REJECTED".into();
            receipt.result_code = "CHAR_CMD_ACCOUNT_CLOSE_RESOLUTION_CONFLICT".into();
            receipt.result_data = None;
        } else {
            let result = receipt.result_data.as_mut().ok_or("receipt result")?;
            result.account_id = resolution.account_id.clone();
            result.termination_id = resolution.termination_id.clone();
            result.lifecycle_generation = resolution.lifecycle_generation.clone();
            result.closure_state = "CANCELLED".into();
            let bytes = serde_json::to_vec(result)?;
            let marker = b",\"proof_sha256\":";
            let end = bytes
                .windows(marker.len())
                .position(|w| w == marker)
                .ok_or("proof")?;
            let mut body = bytes[..end].to_vec();
            body.push(b'}');
            result.proof_sha256 = wire::hex(&digest(&body));
        }
        let raw = serde_json::to_vec(&receipt)?;
        if delayed {
            recovery.0.store(4, Ordering::SeqCst);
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
        "OTERYN_LCFA_SOURCE_AUTHORITY" => Some("oteryn:portfolio-authority".into()),
        _ => None,
    })
    .unwrap()
}

#[test]
fn disabled_closure_ignores_stale_game_settings() {
    let config = |enabled| {
        runtime::Config::load(|key| {
            match key {
                "PORTAL_ACCOUNT_CLOSURE_ENABLED" => Some(enabled),
                "PORTAL_ACCOUNT_CLOSURE_WORKER_INTERVAL_SECONDS" => Some("0"),
                "PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION" => Some("3"),
                _ => None,
            }
            .map(str::to_owned)
        })
    };
    let disabled = config("false").unwrap();
    assert_eq!(disabled.worker_interval_seconds, 60);
    assert!(disabled.boundary(Arc::new(Local), true).unwrap().is_none());
    assert!(matches!(config("true"), Err(Error::InvalidInput)));
    assert!(matches!(config("typo"), Err(Error::InvalidInput)));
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
    let b = config.boundary(Arc::new(Local), true).unwrap().unwrap();
    assert_eq!(b.portfolio_authority, "oteryn:portfolio-authority");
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
        let call = app.clone().oneshot(request);
        let response = if path.ends_with("/receipt") {
            // Two authenticated deliveries race behind restore. Both acknowledge,
            // and the later delivery must reread the immutable receipt.
            let mut duplicate = raw_request(path, &body);
            duplicate
                .extensions_mut()
                .insert(VerifiedClient::from_verified_tls13_http11(identity.clone()));
            let (first, second) = during_restore(&db.pool, account, false, async {
                tokio::join!(call, app.clone().oneshot(duplicate))
            })
            .await?;
            assert_eq!(second?.status(), StatusCode::OK);
            first?
        } else {
            call.await?
        };
        assert_eq!(response.status(), StatusCode::OK, "{path}");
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
    let mut restore = db.pool.begin().await?;
    sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE")
        .execute(&mut *restore)
        .await?;
    lock(&mut restore, account).await?.ok_or("test account")?;
    let notice = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation)
         VALUES ($1,'{}','00000000000000000003')",
    )
    .bind(notice)
    .execute(&mut *restore)
    .await?;
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        app.clone().oneshot(request),
    )
    .await??;
    assert_eq!(response.status(), StatusCode::OK);
    restore.commit().await?;
    assert!(matches!(
        b.read_lifecycle(&db.pool, &lifecycle_raw).await,
        Err(Error::UnknownState)
    ));
    sqlx::query(
        "UPDATE character_restore_notices SET acknowledged_at=now() WHERE restore_event_id=$1",
    )
    .bind(notice)
    .execute(&db.pool)
    .await?;
    let (stored, queued): (Vec<u8>, i64) = sqlx::query_as(
        "SELECT r.receipt,(SELECT count(*) FROM plat3_closure_audit_outbox a
                          WHERE a.operation_id=r.operation_id)
         FROM plat3_closure_receipts r WHERE operation_id=$1",
    )
    .bind(wire::id(&intent.operation_id)?)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(stored, receipt);
    assert_eq!(queued, 1);
    assert_eq!(s.run_worker(100).await?.finalized, 1);
    let mut tx = db.pool.begin().await?;
    sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE")
        .execute(&mut *tx)
        .await?;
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
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
    use tower::ServiceExt;

    let b = runtime_config(true)
        .boundary(Arc::new(Local), true)?
        .ok_or("closure boundary")?;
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
    let identity = Identity::san("test-character-lifecycle")?;
    let app = http::router(
        db.pool.clone(),
        b.clone(),
        "closure-test".into(),
        Arc::new(IdentityMap::new(vec![Binding {
            identity: identity.clone(),
            group: http::GROUP.into(),
        }])?),
    );
    let path = "/internal/v1/game-auth/account-closure/lifecycle/read";
    let bad_request = Request::post(path).body(Body::from(raw.clone()))?;
    assert_eq!(
        app.clone().oneshot(bad_request).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    let request = Request::post(path)
        .header("content-type", "application/json")
        .extension(VerifiedClient::from_verified_tls13_http11(identity))
        .body(Body::from(raw.clone()))?;
    let response = during_restore(&db.pool, account, false, app.oneshot(request)).await??;
    assert_eq!(response.status(), StatusCode::OK);
    let observation: wire::LifecycleObservation =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await?)?;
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
async fn postgres_due_worker_orders_restore_before_account() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let mut config = runtime_config(true);
    config.public_key = Some(seed().verifying_key());
    let b = config
        .boundary(Arc::new(Local), true)?
        .ok_or("closure boundary")?;
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let other_admin = db.account().await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key IN ('platform_admin','game_master_senior')")
        .bind(account).execute(&db.pool).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(other_admin).execute(&db.pool).await?;
    // A protected-role survivor needs confirmed staff TOTP.
    sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true)")
        .bind(other_admin)
        .bind([0u8; 32].as_slice())
        .execute(&db.pool)
        .await?;
    let t = request(&s, account).await;
    db.due(t.id).await?;

    sweep_yields_to_restore(&db.pool, &s, account).await?;
    let close_intents = "SELECT count(*) FROM plat3_closure_commands WHERE termination_id=$1 AND command='CloseAccount'";
    let issued: i64 = sqlx::query_scalar(close_intents)
        .bind(t.id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(issued, 0, "a sweep that yielded to restore wrote nothing");
    // With restore settled the sweep issues the close intent, then waits for Game.
    assert_eq!(
        s.run_worker(100).await?,
        WorkerResult {
            finalized: 0,
            blocked: 1
        }
    );
    let raw: Vec<u8> = sqlx::query_scalar(
        "SELECT intent FROM plat3_closure_commands WHERE termination_id=$1 AND command='CloseAccount'",
    )
    .bind(t.id)
    .fetch_one(&db.pool)
    .await?;
    let close = Intent::parse(&raw)?;
    publish(&db, &b, &close, true).await;

    let restarted = service(
        &db,
        config
            .boundary(Arc::new(Local), true)?
            .ok_or("closure boundary")?,
    );
    sweep_yields_to_restore(&db.pool, &restarted, account).await?;
    let pending: bool = sqlx::query_scalar(
        "SELECT t.finalized_at IS NULL AND a.status='active'
         FROM account_terminations t JOIN accounts a ON a.id=t.account_id WHERE t.id=$1",
    )
    .bind(t.id)
    .fetch_one(&db.pool)
    .await?;
    assert!(
        pending,
        "a sweep that yielded to restore left the closure pending"
    );
    assert_eq!(
        restarted.run_worker(100).await?,
        WorkerResult {
            finalized: 1,
            blocked: 0
        }
    );
    let (closed, event_count, work): (bool, i64, String) = sqlx::query_as(
        "SELECT t.finalized_at IS NOT NULL AND a.status='closed',
                (SELECT count(*) FROM account_termination_events e
                 WHERE e.termination_id=t.id AND e.kind='finalized'), w.resolution
         FROM account_terminations t JOIN accounts a ON a.id=t.account_id
         JOIN plat3_closure_work w ON w.termination_id=t.id WHERE t.id=$1",
    )
    .bind(t.id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!((closed, event_count, work.as_str()), (true, 1, "FINALIZE"));
    assert_eq!(restarted.run_worker(100).await?, WorkerResult::default());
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
            let (termination, close) = issue(&db, &s, account).await;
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
            if decision == Some("CANCEL") {
                let status = s
                    .latest_status(account)
                    .await?
                    .ok_or("missing cancellation")?;
                assert_eq!(status.game_message(), Some("restoration-pending"));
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
            }
            let mut config = runtime_config(true);
            config.recovery_generation = Some(4);
            let restarted = config
                .boundary(Arc::new(Local), true)?
                .ok_or("closure boundary")?;
            let worker = service(&db, restarted);
            let command_count = "SELECT count(*) FROM plat3_closure_commands
                                 WHERE termination_id=$1 AND command=$2";
            let mut restore = db.pool.begin().await?;
            sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE")
                .fetch_one(&mut *restore)
                .await?;
            worker.run_worker(100).await?;
            let held_count: i64 = sqlx::query_scalar(command_count)
                .bind(termination.id)
                .bind(&intent.command)
                .fetch_one(&mut *restore)
                .await?;
            assert_eq!(held_count, 1, "the worker yielded to restore");
            restore.commit().await?;

            worker.run_worker(100).await?;
            let retry_count: i64 = sqlx::query_scalar(command_count)
                .bind(termination.id)
                .bind(&intent.command)
                .fetch_one(&db.pool)
                .await?;
            assert_eq!(
                retry_count, 2,
                "the worker committed the retry before a pending rescan"
            );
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
    delayed_resolution_commit_resolves_original_command(true, false).await
}

#[tokio::test]
async fn delayed_cancel_commit_resolves_original_command() -> TestResult {
    delayed_resolution_commit_resolves_original_command(false, false).await
}

#[tokio::test]
async fn operator_status_keeps_restoration_after_a_fresh_closure() -> TestResult {
    delayed_resolution_commit_resolves_original_command(false, true).await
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

async fn delayed_resolution_commit_resolves_original_command(
    finalize: bool,
    start_another: bool,
) -> TestResult {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
    use tower::ServiceExt;

    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery.clone());
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (t, close) = issue(&db, &s, account).await;
    let (_, mut projection) = publish(&db, &b, &close, true).await;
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
    let mut receipt = Receipt::parse(&vectors().remove(1).1)?;
    receipt.command = resolution.command.clone();
    receipt.operation_id = resolution.operation_id.clone();
    receipt.decided_at = resolution.issued_at_source.clone();

    let result = receipt.result_data.as_mut().ok_or("receipt result")?;
    result.account_id = resolution.account_id.clone();
    result.termination_id = resolution.termination_id.clone();
    result.lifecycle_generation = resolution.lifecycle_generation.clone();
    result.closure_state = closure_state.into();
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
    recovery.0.store(4, Ordering::SeqCst);
    b.ingest_receipt(&db.pool, &raw, &seed().sign(&raw).to_bytes())
        .await?;
    let status = operator_status(&db.pool, &t.id.to_string())
        .await?
        .ok_or("missing closure")?;
    assert_eq!(status.game, GameState::Unavailable);
    let snapshot = serde_json::to_vec(&projection)?;
    let identity = Identity::san("closure-character")?;
    let identities = Arc::new(IdentityMap::new(vec![Binding {
        identity: identity.clone(),
        group: http::GROUP.into(),
    }])?);
    let app = http::router(db.pool.clone(), b.clone(), String::new(), identities);
    let publish_projection = |body: Vec<u8>| {
        let app = app.clone();
        let identity = identity.clone();
        async move {
            let request = Request::post("/internal/v1/game-auth/account-closure")
                .header("content-type", "application/json")
                .extension(VerifiedClient::from_verified_tls13_http11(identity))
                .body(Body::from(body))?;
            Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request).await?.status())
        }
    };
    assert_eq!(publish_projection(snapshot.clone()).await?, StatusCode::OK);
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
    if start_another {
        let (next, intent) = issue(&db, &s, account).await;
        let (_, mut next_projection, _) =
            publications(&intent, wire::time(&intent.issued_at_source)?, &b.authority);
        next_projection.projection_revision =
            (wire::number(&projection.projection_revision, true)? + 1).to_string();
        assert_eq!(
            publish_projection(serde_json::to_vec(&next_projection)?).await?,
            StatusCode::OK
        );
        assert_eq!(
            operator_status(&db.pool, &t.id.to_string()).await?.as_ref(),
            Some(&status)
        );
        assert_eq!(
            operator_status(&db.pool, &next.id.to_string())
                .await?
                .ok_or("missing fresh closure")?
                .platform,
            PlatformState::Pending
        );
        let notice: Uuid = sqlx::query_scalar(
            "INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation)
             VALUES(uuidv7(),'{\"restored_generation\":\"4\"}',lpad('5',20,'0')) RETURNING restore_event_id",
        )
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(
            operator_status(&db.pool, &t.id.to_string())
                .await?
                .ok_or("missing cancelled closure")?
                .game,
            GameState::Unavailable
        );
        sqlx::query("DELETE FROM character_restore_notices WHERE restore_event_id=$1")
            .bind(notice)
            .execute(&db.pool)
            .await?;
        let mut watermark = Watermark::parse(include_bytes!("../fixtures/watermark.json"))?;
        watermark.source_authority.clone_from(&b.authority);
        watermark.projection_epoch = "4".into();
        watermark.complete_through.clone_from(&receipt.decided_at);
        watermark.observed_at.clone_from(&receipt.decided_at);
        let bytes = serde_json::to_vec(&watermark)?;
        assert!(matches!(
            b.ingest_watermark(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
                .await,
            Err(Error::UnknownState)
        ));
        assert_eq!(
            operator_status(&db.pool, &t.id.to_string())
                .await?
                .ok_or("missing cancelled closure")?
                .game,
            GameState::Unavailable
        );
        assert_eq!(publish_projection(snapshot.clone()).await?, StatusCode::OK);
        let mut changed = projection.clone();
        changed.source_observed_at = "0".into();
        assert_ne!(
            publish_projection(serde_json::to_vec(&changed)?).await?,
            StatusCode::OK
        );
        return db.close().await;
    }
    // A newer authenticated epoch withdraws the old proof. Game can publish
    // the same terminal decision again without issuing another resolution.
    let mut watermark = Watermark::parse(include_bytes!("../fixtures/watermark.json"))?;
    watermark.source_authority.clone_from(&b.authority);
    watermark.projection_epoch = "4".into();
    watermark.complete_through.clone_from(&receipt.decided_at);
    watermark.observed_at.clone_from(&receipt.decided_at);
    let bytes = serde_json::to_vec(&watermark)?;
    assert!(matches!(
        b.ingest_watermark(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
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
    b.ingest_projection(&db.pool, &snapshot, &seed().sign(&snapshot).to_bytes())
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
        b.ingest_projection(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
            .await,
        Err(Error::NoPending)
    ));
    let bytes = serde_json::to_vec(&projection)?;
    for _ in 0..2 {
        let refreshed = b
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
    projection.projection_epoch = "5".into();
    let bytes = serde_json::to_vec(&projection)?;
    b.ingest_projection(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
        .await?;
    assert_eq!(s.latest_status(account).await?.as_ref(), Some(&status));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM plat3_closure_commands WHERE termination_id=$1 AND command='ResolveAccountClosure'")
            .bind(t.id).fetch_one(&db.pool).await?,
        1
    );
    let operator = db.account().await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(operator).execute(&db.pool).await?;
    let mut alternate = receipt;
    alternate.outcome = "REJECTED".into();
    alternate.result_code = "CHAR_CMD_ACCOUNT_CLOSE_RESOLUTION_CONFLICT".into();
    alternate.result_data = None;
    let alternate = serde_json::to_vec(&alternate)?;
    assert!(matches!(
        b.ingest_receipt(&db.pool, &alternate, &seed().sign(&alternate).to_bytes())
            .await,
        Err(Error::Conflict)
    ));
    assert!(
        b.reconcile_quarantine(&db.pool, operator, t.id, &digest(&bytes))
            .await
            .is_err()
    );
    projection.projection_epoch = "6".into();
    let fresh = serde_json::to_vec(&projection)?;
    b.ingest_projection(&db.pool, &fresh, &seed().sign(&fresh).to_bytes())
        .await?;
    let mut watermark = Watermark::parse(include_bytes!("../fixtures/watermark.json"))?;
    watermark.projection_epoch = "6".into();
    watermark.source_authority.clone_from(&b.authority);
    watermark
        .complete_through
        .clone_from(&projection.source_observed_at);
    watermark
        .observed_at
        .clone_from(&projection.source_observed_at);
    let watermark = serde_json::to_vec(&watermark)?;
    b.ingest_watermark(&db.pool, &watermark, &seed().sign(&watermark).to_bytes())
        .await?;
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, account, t.id, &digest(&fresh))
            .await,
        Err(Error::Unauthorized)
    ));
    assert!(
        b.reconcile_quarantine(&db.pool, operator, t.id, &digest(&fresh))
            .await?
    );
    assert_eq!(s.latest_status(account).await?.as_ref(), Some(&status));
    db.close().await
}

#[tokio::test]
async fn postgres_first_surviving_resolution_requires_newer_complete_cut() -> TestResult {
    use axum::http::StatusCode;

    for finalize in [false, true] {
        let db = Database::new().await?.ok_or("PostgreSQL required")?;
        let recovery = Arc::new(Recovery(AtomicU64::new(3)));
        let b = boundary(settings(), recovery.clone());
        let s = service(&db, b.clone());
        let account = db.account().await?;
        let (termination, close) = issue(&db, &s, account).await;
        publish(&db, &b, &close, true).await;
        if finalize {
            assert!(s.finalize(account).await?);
        } else {
            s.cancel(
                account,
                &ActorProof(account.to_string()),
                "termination test password",
            )
            .await?;
        }
        let intent = r5_resolution(&db, termination.id).await?;
        let now = r5_now(&db).await?;
        let (receipt, mut projection, mut watermark) = publications(&intent, now, &b.authority);
        seed_surviving_close_restore(&db, &b.authority, 5, now).await?;
        recovery.0.store(5, Ordering::SeqCst);

        let post = |path, bytes| r5_ingest(&db, b.clone(), path, bytes, true);
        let send_receipt = || post("character-commands/receipt", receipt.clone());
        assert_eq!(send_receipt().await?, StatusCode::SERVICE_UNAVAILABLE);
        projection.projection_revision = "2".into();
        assert_eq!(
            post("account-closure", serde_json::to_vec(&projection)?).await?,
            StatusCode::OK
        );
        assert_eq!(
            post("account-closure/watermark", serde_json::to_vec(&watermark)?).await?,
            StatusCode::OK
        );
        assert_eq!(send_receipt().await?, StatusCode::SERVICE_UNAVAILABLE);
        projection.projection_epoch = "4".into();
        projection.projection_revision = "1".into();
        assert_eq!(
            post("account-closure", serde_json::to_vec(&projection)?).await?,
            StatusCode::OK
        );
        assert_eq!(send_receipt().await?, StatusCode::SERVICE_UNAVAILABLE);

        watermark
            .projection_epoch
            .clone_from(&projection.projection_epoch);
        assert_eq!(
            post("account-closure/watermark", serde_json::to_vec(&watermark)?).await?,
            StatusCode::OK
        );
        assert_eq!(send_receipt().await?, StatusCode::OK);
        let status = operator_status(&db.pool, &termination.id.to_string())
            .await?
            .ok_or("missing closure")?;
        assert_eq!(status.game, GameState::Confirmed);
        assert_eq!(s.latest_status(account).await?.as_ref(), Some(&status));
        db.close().await?;
    }
    Ok(())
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

    seed_surviving_close_restore(&db, &b.authority, 5, now).await?;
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
    let restore_actor = db.account().await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'")
        .bind(restore_actor).execute(&db.pool).await?;
    let mut config = runtime_config(true);
    config
        .portfolio_authority
        .clone_from(&b.portfolio_authority);
    let current = config
        .boundary(Arc::new(Local), true)?
        .ok_or("closure boundary")?;
    assert!(matches!(
        current
            .reconcile_quarantine(&db.pool, restore_actor, t.id, &hash)
            .await,
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        current
            .reconcile_quarantine(&db.pool, actor, t.id, &hash[..31])
            .await,
        Err(Error::InvalidInput)
    ));
    let (first, second) = during_restore(&db.pool, restore_actor, true, async {
        tokio::join!(
            current.reconcile_quarantine(&db.pool, actor, t.id, &hash),
            current.reconcile_quarantine(&db.pool, actor, t.id, &hash),
        )
    })
    .await?;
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
async fn worker_rechecks_boundary_blockers_before_issuing_close() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let account = db.account().await?;
    let game = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let worker = service(&db, game.clone());
    let closure = request(&worker, account).await;
    db.due(closure.id).await?;
    sqlx::query(
        "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
         VALUES($1,uuidv7(),uuidv7(),'Closure Fixture','AVAILABLE')",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    assert_eq!(worker.run_worker(1).await?.blocked, 1);
    assert!(game.pending_intents(&db.pool, 0, 10).await?.is_empty());

    sqlx::query("DELETE FROM account_characters WHERE account_id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    assert_eq!(worker.run_worker(1).await?.blocked, 1);
    let intents = game.pending_intents(&db.pool, 0, 10).await?;
    assert_eq!(intents.len(), 1);
    let close = Intent::parse(&intents[0])?;
    assert_eq!(close.termination_id, closure.id.to_string());
    assert_eq!(close.command, "CloseAccount");
    db.close().await
}

#[tokio::test]
async fn email_change_and_close_command_exclude_each_other() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let account = db.account().await?;
    let boundary = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let service = service(&db, boundary.clone());
    let closure = request(&service, account).await;
    db.due(closure.id).await?;
    let live_change: Uuid = sqlx::query_scalar("INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
        confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until)
        SELECT id,'primary',email,'pending@example.invalid',sha256('confirm'),sha256('revert'),true,
            now(),now()+interval '8 days',now()+interval '30 days' FROM accounts WHERE id=$1 RETURNING id")
        .bind(account).fetch_one(&db.pool).await?;
    let lifecycle = serde_json::to_vec(&wire::LifecycleRequest {
        contract_version: 2,
        operation: "ReadAccountClosureLifecycleV1".into(),
        source_authority: "oteryn:character-authority:primary".into(),
        account_id: account.to_string(),
        termination_id: closure.id.to_string(),
        recovery_generation: "3".into(),
        audience: "OTERYN_PLATFORM_CHARACTER_AUTHORITY".into(),
    })?;
    assert_eq!(service.run_worker(1).await?.blocked, 1);
    let issued = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT close_operation_id IS NOT NULL FROM plat3_closure_work WHERE termination_id=$1",
        )
        .bind(closure.id)
        .fetch_one(&db.pool)
    };
    assert!(!issued().await?);
    assert!(matches!(
        boundary.read_lifecycle(&db.pool, &lifecycle).await,
        Err(Error::UnknownState)
    ));
    sqlx::query("UPDATE account_email_changes SET cancelled_at=now() WHERE id=$1")
        .bind(live_change)
        .execute(&db.pool)
        .await?;
    assert_eq!(service.run_worker(1).await?.blocked, 1); // Awaiting Game proof.
    assert!(issued().await?);
    assert!(boundary.read_lifecycle(&db.pool, &lifecycle).await.is_ok());

    let (raw, digest) = crate::recovery_key::Argon2Slot::acquire()
        .await?
        .generate_candidate()
        .await?;
    sqlx::query(
        "INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at) VALUES($1,$2,now())",
    )
    .bind(account)
    .bind(digest)
    .execute(&db.pool)
    .await?;
    let email = crate::email_change::Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(crate::email_change::TransactionalSecurity(
            crate::mfa::Mfa::new(db.pool.clone(), [9; 32]),
        )),
    };
    let current_email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(
        email
            .recover(crate::email_change::RecoveryRequest {
                current_email,
                email: "after-issue@example.invalid".into(),
                email_confirmation: "after-issue@example.invalid".into(),
                proof: raw,
            })
            .await?,
        crate::email_change::Outcome::Refused
    );
    let unused: bool =
        sqlx::query_scalar("SELECT used_at IS NULL FROM account_recovery_keys WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    assert!(unused);
    db.close().await
}

#[tokio::test]
async fn postgres_operator_reconciles_retained_close_only_with_fresh_restore_projections()
-> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery.clone());
    let s = service(&db, b.clone());
    let actor = db.account().await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(actor).execute(&db.pool).await?;
    let account = db.account().await?;
    let (termination, intent) = issue(&db, &s, account).await;
    let (_, mut projection) = publish(&db, &b, &intent, true).await;

    let mut conflicting = projection.clone();
    conflicting.closures.clear();
    let raw = serde_json::to_vec(&conflicting)?;
    assert!(matches!(
        b.ingest_projection(&db.pool, &raw, &seed().sign(&raw).to_bytes())
            .await,
        Err(Error::Conflict)
    ));
    recovery.0.store(5, Ordering::SeqCst);
    let now: i64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
        .fetch_one(&db.pool)
        .await?;
    let (_, _, mut watermark) = publications(&intent, now, &b.authority);
    projection.source_observed_at = now.to_string();
    projection.projection_revision =
        (wire::number(&projection.projection_revision, true)? + 1).to_string();
    let same_epoch = serde_json::to_vec(&projection)?;
    assert!(matches!(
        b.ingest_projection(&db.pool, &same_epoch, &seed().sign(&same_epoch).to_bytes())
            .await,
        Err(Error::UnknownState)
    ));
    let raw = serde_json::to_vec(&watermark)?;
    b.ingest_watermark(&db.pool, &raw, &seed().sign(&raw).to_bytes())
        .await?;
    sqlx::query("UPDATE account_character_feed SET highest_epoch='4',watermark_epoch='4',complete_through=$1,observed_at=$1 WHERE id=1")
        .bind(now).execute(&db.pool).await?;
    sqlx::query("UPDATE account_character_snapshots SET projection_epoch='4',projection_revision='1',source_observed_at=$2 WHERE account_id=$1")
        .bind(account).bind(now).execute(&db.pool).await?;
    // A fresh roster cannot make a same-epoch closure projection usable after restore.
    let hash = digest(&same_epoch);
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, actor, termination.id, &hash)
            .await,
        Err(Error::UnknownState | Error::Conflict)
    ));

    projection.projection_epoch = "4".into();
    projection.projection_revision = "1".into();
    let fresh = serde_json::to_vec(&projection)?;
    assert!(matches!(
        b.ingest_projection(&db.pool, &fresh, &seed().sign(&fresh).to_bytes())
            .await,
        Err(Error::UnknownState)
    ));
    watermark.projection_epoch = projection.projection_epoch;
    let watermark = serde_json::to_vec(&watermark)?;
    b.ingest_watermark(&db.pool, &watermark, &seed().sign(&watermark).to_bytes())
        .await?;
    // An epoch advance withdraws the roster cut until its snapshot catches up.
    sqlx::query(
        "UPDATE account_character_feed SET highest_epoch='5',watermark_epoch='5' WHERE id=1",
    )
    .execute(&db.pool)
    .await?;
    let hash = digest(&fresh);
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, actor, termination.id, &hash)
            .await,
        Err(Error::UnknownState | Error::Conflict)
    ));

    sqlx::query("UPDATE account_character_snapshots SET projection_epoch='5' WHERE account_id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, actor, termination.id, &hash[..31])
            .await,
        Err(Error::InvalidInput)
    ));
    assert!(
        b.inspect_quarantine(&db.pool, actor, termination.id)
            .await?
            .ok_or("quarantine cleared without both fresh projections")?
            .projection_quarantined
    );
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, actor, termination.id, &hash)
            .await,
        Err(Error::UnknownState)
    ));
    seed_surviving_close_restore(&db, &b.authority, 5, now).await?;
    sqlx::query(
        "UPDATE account_character_snapshots SET source_observed_at=$2::bigint-1 WHERE account_id=$1",
    )
    .bind(account)
    .bind(now)
    .execute(&db.pool)
    .await?;
    assert!(matches!(
        b.reconcile_quarantine(&db.pool, actor, termination.id, &hash)
            .await,
        Err(Error::UnknownState)
    ));
    sqlx::query("UPDATE account_character_snapshots SET source_observed_at=$2 WHERE account_id=$1")
        .bind(account)
        .bind(now)
        .execute(&db.pool)
        .await?;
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiptOrder {
    DelayedFirst,
    CurrentFirst,
    Legacy,
}

#[tokio::test]
async fn restore_late_close_receipt_keeps_recovery_pending() -> TestResult {
    restore_late_receipt(None, ReceiptOrder::DelayedFirst).await
}

#[tokio::test]
async fn restore_late_cancel_receipt_keeps_recovery_pending() -> TestResult {
    restore_late_receipt(Some("CANCEL"), ReceiptOrder::DelayedFirst).await
}

#[tokio::test]
async fn restore_late_finalize_receipt_keeps_recovery_pending() -> TestResult {
    restore_late_receipt(Some("FINALIZE"), ReceiptOrder::DelayedFirst).await
}

#[tokio::test]
async fn postgres_rolled_back_resolution_refusal_waits_for_current_reply() -> TestResult {
    use axum::http::StatusCode;

    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let recovery = Arc::new(Recovery(AtomicU64::new(4)));
    let b = boundary(settings(), recovery.clone());
    let s = service(&db, b.clone());
    let account = db.account().await?;
    let (termination, _) = issue(&db, &s, account).await;
    s.cancel(
        account,
        &ActorProof(account.to_string()),
        "termination test password",
    )
    .await?;
    let resolution = r5_resolution(&db, termination.id).await?;
    let now = r5_now(&db).await?;
    let (raw, _, _) = publications(&resolution, now, &b.authority);
    let old = r5_rejection(&raw, "CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION")?;
    seed_surviving_close_restore(&db, &b.authority, 5, now).await?;
    recovery.0.store(5, Ordering::SeqCst);

    let send = |bytes| r5_ingest(&db, b.clone(), "character-commands/receipt", bytes, true);
    let pending = || async {
        b.pending_intents(&db.pool, 0, 10)
            .await?
            .iter()
            .map(|raw| Intent::parse(raw).map(|intent| intent.operation_id))
            .collect::<Result<Vec<_>>>()
    };
    assert_eq!(send(old.clone()).await?, StatusCode::OK);
    assert!(pending().await?.contains(&resolution.operation_id));
    let mut reply = Receipt::parse(&old)?;
    reply.recovery_generation = "5".into();
    let current = serde_json::to_vec(&reply)?;
    assert_eq!(send(current.clone()).await?, StatusCode::OK);
    let operations = pending().await?;
    let next = r5_resolution(&db, termination.id).await?;
    assert!(!operations.contains(&resolution.operation_id));
    assert!(operations.contains(&next.operation_id));
    assert_eq!(next.expected_recovery_generation, "5");
    assert_eq!(next.lifecycle_generation, resolution.lifecycle_generation);
    assert_eq!(next.decision, resolution.decision);
    assert_eq!(send(current).await?, StatusCode::OK);
    db.close().await
}

#[tokio::test]
async fn restore_late_receipt_after_current_refusal_does_not_quarantine() -> TestResult {
    restore_late_receipt(None, ReceiptOrder::CurrentFirst).await
}

#[tokio::test]
async fn restore_legacy_close_receipt_allows_replacement() -> TestResult {
    restore_late_receipt(None, ReceiptOrder::Legacy).await
}

async fn restore_late_receipt(decision: Option<&str>, order: ReceiptOrder) -> TestResult {
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode},
        response::Response,
    };
    use oteryn_characters::{commands, restore};
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
    use tower::ServiceExt;

    async fn post(
        app: &Router,
        path: &str,
        raw: Vec<u8>,
        identity: Option<&Identity>,
    ) -> TestResult<Response> {
        let mut request = Request::post(path).header("content-type", "application/json");
        if let Some(identity) = identity {
            request =
                request.extension(VerifiedClient::from_verified_tls13_http11(identity.clone()));
        }
        Ok(app.clone().oneshot(request.body(Body::from(raw))?).await?)
    }

    const RECEIPT: &str = "/internal/v1/game-auth/character-commands/receipt";
    const PENDING: &str = "/internal/v1/game-auth/character-commands/pending";
    const READ: &str = "/internal/v1/game-auth/character-commands/read";
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let boundary_at = |generation| -> Result<Arc<GameBoundary>> {
        let mut config = runtime_config(true);
        config.recovery_generation = Some(generation);
        config.public_key = Some(seed().verifying_key());
        config
            .boundary(Arc::new(Local), true)?
            .ok_or(Error::Disabled)
    };
    let original = boundary_at(if decision == Some("FINALIZE") { 2 } else { 3 })?;
    let s = service(&db, original.clone());
    let account = db.account().await?;
    if decision == Some("CANCEL") {
        sqlx::query("UPDATE accounts SET locale='pl' WHERE id=$1")
            .bind(account)
            .execute(&db.pool)
            .await?;
    }
    let (t, close) = issue(&db, &s, account).await;
    let intent = if let Some(decision) = decision {
        let resolution_boundary = boundary_at(4)?;
        let s = service(&db, resolution_boundary);
        // The generation 2 close survives the restore from 3 to 4. A
        // later restore can lose the generation 4 resolve decision alone.
        if decision == "FINALIZE" {
            let (_, mut projection) = publish(&db, &original, &close, true).await;
            let now = i64::try_from(now(&mut db.pool.begin().await?).await?)?;
            seed_surviving_close_restore(&db, &original.authority, 4, now).await?;
            projection.projection_epoch = "4".into();
            projection.source_observed_at = now.to_string();
            let bytes = serde_json::to_vec(&projection)?;
            original
                .ingest_projection(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
                .await?;
            let (_, _, mut watermark) = publications(&close, now, &original.authority);
            watermark.projection_epoch = "4".into();
            let bytes = serde_json::to_vec(&watermark)?;
            original
                .ingest_watermark(&db.pool, &bytes, &seed().sign(&bytes).to_bytes())
                .await?;
            sqlx::query("UPDATE account_character_feed SET highest_epoch='4',watermark_epoch='4',complete_through=$1,observed_at=$1")
                .bind(now).execute(&db.pool).await?;
            sqlx::query(
                "UPDATE account_character_snapshots SET projection_epoch='4',source_observed_at=$2 WHERE account_id=$1",
            )
            .bind(account)
            .bind(now)
            .execute(&db.pool)
            .await?;
            assert!(s.finalize(account).await?);
        } else {
            s.cancel(
                account,
                &ActorProof(account.to_string()),
                "termination test password",
            )
            .await?;
        }
        let raw: Vec<u8> = sqlx::query_scalar(
            "SELECT intent FROM plat3_closure_commands WHERE termination_id=$1 AND command='ResolveAccountClosure'",
        )
        .bind(t.id)
        .fetch_one(&db.pool)
        .await?;
        let resolution = Intent::parse(&raw)?;
        assert_eq!(resolution.expected_recovery_generation, "4");
        resolution
    } else {
        close
    };
    let old_generation = wire::number(&intent.expected_recovery_generation, true)?;
    let decided_at = wire::time(&intent.issued_at_source)?;
    let (old_raw, mut delayed_projection, mut watermark) =
        publications(&intent, decided_at, &original.authority);
    let operation = wire::id(&intent.operation_id)?;
    let character_peer = Identity::san("closure-character")?;
    let restore_peer = Identity::san("closure-restore")?;
    let identities = Arc::new(IdentityMap::new(vec![
        Binding {
            identity: character_peer.clone(),
            group: http::GROUP.into(),
        },
        Binding {
            identity: restore_peer.clone(),
            group: restore::GROUP.into(),
        },
    ])?);
    let restore_app = restore::router(
        restore::Restore::new(
            db.pool.clone(),
            restore::Settings {
                enabled: true,
                source_authority: original.authority.clone(),
                ..Default::default()
            },
        ),
        commands::Settings::default(),
        identities.clone(),
    );
    let notice = |restored: u64, new: u64| {
        format!(
        r#"{{"contract_version":1,"operation":"PublishGameRestoreNoticeV1","source_authority":"{}","restore_event_id":"{}","restored_generation":"{restored}","new_recovery_generation":"{new}","restore_point":"1","backup_label":"restore-fixture"}}"#,
        original.authority, Uuid::now_v7()
    ).into_bytes()
    };
    let first_notice = notice(old_generation, old_generation + 1);
    let ack = post(
        &restore_app,
        restore::PATH,
        first_notice.clone(),
        Some(&restore_peer),
    )
    .await?;
    assert_eq!(ack.status(), StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&to_bytes(ack.into_body(), 512).await?)?["status"],
        "ACKNOWLEDGED"
    );
    // A later narrower restore must not erase the first loss interval.
    let new_generation = old_generation + 2;
    assert_eq!(
        post(
            &restore_app,
            restore::PATH,
            notice(old_generation + 1, new_generation),
            Some(&restore_peer)
        )
        .await?
        .status(),
        StatusCode::OK
    );
    let current = boundary_at(new_generation)?;
    let app = http::router(db.pool.clone(), current, String::new(), identities.clone());
    if order == ReceiptOrder::DelayedFirst && decision.is_none() {
        let off = runtime_config(false)
            .boundary(Arc::new(Local), true)?
            .map_or_else(Router::new, |boundary| {
                http::router(db.pool.clone(), boundary, String::new(), identities.clone())
            });
        assert_eq!(
            post(&off, RECEIPT, old_raw.clone(), Some(&character_peer))
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        // Force the audit write to fail after retaining the receipt. A retry
        // must do both writes again, so a partial receipt cannot be replayed.
        sqlx::query("ALTER TABLE plat3_closure_restore_audit_outbox ADD CONSTRAINT reject_fixture CHECK (false)")
            .execute(&db.pool).await?;
        assert_eq!(
            post(&app, RECEIPT, old_raw.clone(), Some(&character_peer))
                .await?
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        sqlx::query(
            "ALTER TABLE plat3_closure_restore_audit_outbox DROP CONSTRAINT reject_fixture",
        )
        .execute(&db.pool)
        .await?;
        let receipts: i64 =
            sqlx::query_scalar("SELECT count(*) FROM plat3_closure_restore_receipts")
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(receipts, 0);
    }
    assert_eq!(
        post(&app, RECEIPT, old_raw.clone(), Some(&restore_peer))
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&app, RECEIPT, b"{}".to_vec(), Some(&character_peer))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let mut future = Receipt::parse(&old_raw)?;
    future.recovery_generation = (new_generation + 1).to_string();
    assert_eq!(
        post(
            &app,
            RECEIPT,
            serde_json::to_vec(&future)?,
            Some(&character_peer)
        )
        .await?
        .status(),
        StatusCode::CONFLICT
    );
    let mut current_refusal = Receipt::parse(&old_raw)?;
    current_refusal.recovery_generation = new_generation.to_string();
    current_refusal.outcome = "REJECTED".into();
    current_refusal.result_code = "CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION".into();
    current_refusal.result_data = None;
    let refusal = serde_json::to_vec(&current_refusal)?;
    if order == ReceiptOrder::CurrentFirst {
        assert_eq!(
            post(&app, RECEIPT, refusal.clone(), Some(&character_peer))
                .await?
                .status(),
            StatusCode::OK
        );
    }
    if order == ReceiptOrder::Legacy {
        sqlx::query(
            "INSERT INTO plat3_closure_receipts(operation_id,receipt,signature,receipt_sha256,recovery_generation)
             VALUES($1,$2,$3,$4,$5)",
        )
        .bind(operation)
        .bind(&old_raw)
        .bind(publication_digest(&old_raw))
        .bind(digest(&old_raw))
        .bind(old_generation.to_string())
        .execute(&db.pool)
        .await?;
    }
    for _ in 0..2 {
        assert_eq!(
            post(&app, RECEIPT, old_raw.clone(), Some(&character_peer))
                .await?
                .status(),
            StatusCode::OK
        );
    }
    let pending_body = format!(
        r#"{{"contract_version":1,"operation":"ListPendingCharacterCommandsV1","source_authority":"{}","after_source_revision":"0","after_operation_id":"{}","max_entries":32}}"#,
        original.authority, Uuid::nil()
    ).into_bytes();
    let pending = post(&app, PENDING, pending_body.clone(), Some(&character_peer)).await?;
    assert_eq!(pending.status(), StatusCode::OK);
    let entries: Value = serde_json::from_slice(&to_bytes(pending.into_body(), 4096).await?)?;
    assert_eq!(
        entries["pending"]
            .as_array()
            .ok_or("entries")?
            .iter()
            .any(|entry| entry["operation_id"] == intent.operation_id),
        order != ReceiptOrder::CurrentFirst,
        "only the current receipt can remove the original command"
    );
    let read = format!(
        r#"{{"contract_version":1,"operation":"ReadCharacterCommandIntentV1","source_authority":"{}","issuer_authority":"OTERYN_PLATFORM_CHARACTER_AUTHORITY","command":"{}","operation_id":"{}"}}"#,
        original.authority, intent.command, operation
    );
    let response = post(&app, READ, read.into_bytes(), Some(&character_peer)).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(response.into_body(), 4096).await?.as_ref(),
        intent.bytes()?
    );

    if order != ReceiptOrder::CurrentFirst {
        let cut = "5";
        let observed: i64 =
            sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
                .fetch_one(&db.pool)
                .await?;
        delayed_projection.projection_epoch = cut.into();
        delayed_projection.source_observed_at = observed.to_string();
        watermark.projection_epoch = cut.into();
        watermark.complete_through = observed.to_string();
        watermark.observed_at = observed.to_string();
        for (path, body) in [
            (
                "/internal/v1/game-auth/account-closure",
                serde_json::to_vec(&delayed_projection)?,
            ),
            (
                "/internal/v1/game-auth/account-closure/watermark",
                serde_json::to_vec(&watermark)?,
            ),
        ] {
            assert_eq!(
                post(&app, path, body, Some(&character_peer))
                    .await?
                    .status(),
                StatusCode::OK
            );
        }
        if decision.is_none() {
            publish_empty_portfolio(&db, &original, &intent, observed).await;
            sqlx::query("UPDATE account_character_feed SET highest_epoch=$1,watermark_epoch=$1")
                .bind(cut)
                .execute(&db.pool)
                .await?;
            sqlx::query(
                "UPDATE account_character_snapshots SET projection_epoch=$1 WHERE account_id=$2",
            )
            .bind(cut)
            .bind(account)
            .execute(&db.pool)
            .await?;
        }
    }

    let restarted = service(&db, boundary_at(new_generation)?);
    let status = restarted
        .latest_status(account)
        .await?
        .ok_or("owner status")?;
    let expected_game = if order == ReceiptOrder::CurrentFirst {
        GameState::Refused
    } else {
        GameState::Unavailable
    };
    assert_eq!(status.game, expected_game);
    assert_eq!(
        operator_status(&db.pool, &t.id.to_string()).await?,
        Some(status)
    );
    assert!(
        restarted
            .latest_status(db.account().await?)
            .await?
            .is_none()
    );
    assert_eq!(restarted.run_worker(100).await?.finalized, 0);

    // A delayed replay can arrive while the current attempt is publishing.
    let (current_response, replay_response) = tokio::join!(
        post(&app, RECEIPT, refusal.clone(), Some(&character_peer)),
        post(&app, RECEIPT, old_raw.clone(), Some(&character_peer)),
    );
    assert_eq!(current_response?.status(), StatusCode::OK);
    assert_eq!(replay_response?.status(), StatusCode::OK);
    assert_eq!(
        post(&app, RECEIPT, refusal.clone(), Some(&character_peer))
            .await?
            .status(),
        StatusCode::OK
    );
    // Restore admission continues to refuse a cut that would lose a known
    // current receipt, including one replacing a legacy canonical receipt.
    assert_eq!(
        post(
            &restore_app,
            restore::PATH,
            notice(new_generation, new_generation + 1),
            Some(&restore_peer)
        )
        .await?
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let (left, right) = tokio::join!(restarted.run_worker(100), restarted.run_worker(100));
    left?;
    right?;
    let pending = post(&app, PENDING, pending_body, Some(&character_peer)).await?;
    assert_eq!(pending.status(), StatusCode::OK);
    let entries: Value = serde_json::from_slice(&to_bytes(pending.into_body(), 4096).await?)?;
    let entries = entries["pending"].as_array().ok_or("entries")?;
    assert!(
        !entries
            .iter()
            .any(|entry| entry["operation_id"] == intent.operation_id)
    );
    let retries: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT intent FROM plat3_closure_commands WHERE termination_id=$1 AND command=$2 AND source_revision>$3",
    )
    .bind(t.id)
    .bind(&intent.command)
    .bind(intent.source_revision.parse::<i64>()?)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(retries.len(), 1);
    let retry = Intent::parse(&retries[0])?;
    assert_eq!(
        retry.expected_recovery_generation,
        new_generation.to_string()
    );
    assert_eq!(retry.lifecycle_generation, intent.lifecycle_generation);
    assert_eq!(retry.decision, intent.decision);
    assert_eq!(retry.close_operation_id, intent.close_operation_id);
    assert!(
        entries
            .iter()
            .any(|entry| entry["operation_id"] == retry.operation_id)
    );
    let retained: Vec<u8> = sqlx::query_scalar(
        "SELECT receipt FROM plat3_closure_current_receipts WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(retained, refusal);
    let audit: Vec<u8> = sqlx::query_scalar(
        "SELECT payload FROM plat3_closure_restore_audit_outbox WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&db.pool)
    .await?;
    let audit = AccountClosureDecisionV1::decode(audit.as_slice())?;
    audit.validate(&intent.bytes()?)?;
    assert_eq!(
        audit.receipt,
        if order == ReceiptOrder::Legacy {
            refusal
        } else {
            old_raw
        }
    );
    sqlx::query(
        "UPDATE plat3_closure_restore_audit_outbox SET expires_at=now() WHERE operation_id=$1",
    )
    .bind(operation)
    .execute(&db.pool)
    .await?;
    oteryn_db::outbox::Cleanup::clean(&AuditRetention(db.pool.clone()))
        .await
        .map_err(std::io::Error::other)?;
    assert_eq!(
        post(&app, RECEIPT, audit.receipt, Some(&character_peer))
            .await?
            .status(),
        StatusCode::OK
    );
    let finite_copies: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM plat3_closure_restore_audit_outbox WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(finite_copies, 0);
    db.close().await
}

#[tokio::test]
async fn restore_migration_repairs_only_proven_cross_generation_quarantines() -> TestResult {
    use oteryn_characters::restore;

    let db = Database::new_at(Some(20261218150000))
        .await?
        .ok_or("PostgreSQL required")?;
    let authority = "oteryn:character-authority:primary";
    let notice = format!(
        r#"{{"contract_version":1,"operation":"PublishGameRestoreNoticeV1","source_authority":"{authority}","restore_event_id":"{}","restored_generation":"3","new_recovery_generation":"4","restore_point":"1","backup_label":"restore-fixture"}}"#,
        Uuid::now_v7()
    );
    let restore = restore::Restore::new(
        db.pool.clone(),
        restore::Settings {
            enabled: true,
            source_authority: authority.into(),
            ..Default::default()
        },
    );
    assert!(
        restore
            .notice(notice.as_bytes())
            .await?
            .contains("ACKNOWLEDGED")
    );

    let local = Terminations::new(
        db.pool.clone(),
        Config {
            enabled: true,
            ..Config::default()
        },
        Arc::new(Local),
    )?;
    let mut fixtures = Vec::new();
    // Model both arrival orders on the predecessor schema and a genuine
    // same-generation dispute that still needs operator review.
    for (first_generation, second_generation) in [("3", "4"), ("4", "3"), ("4", "4")] {
        let account = db.account().await?;
        let t = request(&local, account).await;
        db.due(t.id).await?;
        let mut tx = db.pool.begin().await?;
        let t = super::pending(&mut tx, account)
            .await?
            .ok_or("termination")?;
        let operation = Uuid::now_v7();
        let issued = now(&mut tx).await?;
        let revision: i64 = sqlx::query_scalar("SELECT nextval('plat3_closure_source_revision')")
            .fetch_one(&mut *tx)
            .await?;
        let mut intent = Intent::new(&t, operation, 1, 3, issued, None, None)?;
        intent.source_revision = revision.to_string();
        let intent_raw = intent.bytes()?;
        sqlx::query("INSERT INTO plat3_closure_lifecycle(account_id,generation) VALUES($1,1)")
            .bind(account)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO plat3_closure_work(termination_id,account_id,generation,close_operation_id,invalid,receipt_conflict_operation_id) VALUES($1,$2,1,$3,true,$3)")
            .bind(t.id).bind(account).bind(operation).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO plat3_closure_commands(operation_id,termination_id,source_revision,command,intent,intent_sha256) VALUES($1,$2,$3,'CloseAccount',$4,$5)")
            .bind(operation).bind(t.id).bind(revision).bind(&intent_raw).bind(digest(&intent_raw)).execute(&mut *tx).await?;
        let (committed, _, _) = publications(&intent, i64::try_from(issued)?, authority);
        let refusal = |result_code: &str| -> TestResult<Vec<u8>> {
            let mut receipt = Receipt::parse(&committed)?;
            receipt.recovery_generation = "4".into();
            receipt.outcome = "REJECTED".into();
            receipt.result_code = result_code.into();
            receipt.result_data = None;
            Ok(serde_json::to_vec(&receipt)?)
        };
        let stale = refusal("CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION")?;
        let expired = refusal("CHAR_CMD_INTENT_EXPIRED")?;
        let first = if first_generation == "3" {
            &committed
        } else {
            &stale
        };
        let second = if second_generation == "3" {
            &committed
        } else if first_generation == second_generation {
            &expired
        } else {
            &stale
        };
        sqlx::query("INSERT INTO plat3_closure_receipts(operation_id,receipt,signature,receipt_sha256,recovery_generation) VALUES($1,$2,$3,$4,$5)")
            .bind(operation).bind(first).bind(publication_digest(first)).bind(digest(first)).bind(first_generation).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO plat3_closure_receipt_conflicts(operation_id,receipt_sha256,receipt) VALUES($1,$2,$3)")
            .bind(operation).bind(digest(second)).bind(second).execute(&mut *tx).await?;
        tx.commit().await?;
        fixtures.push((t.id, operation, account, stale));
    }

    oteryn_db::migrate(&db.pool).await?;
    // Later migrations add columns to tables the predecessor fixtures already
    // read with `SELECT *`; drop those prepared plans on every connection.
    let mut connections = Vec::new();
    for _ in 0..db.pool.options().get_max_connections() {
        let mut connection = db.pool.acquire().await?;
        sqlx::Connection::clear_cached_statements(&mut *connection).await?;
        connections.push(connection);
    }
    drop(connections);
    let mut config = runtime_config(true);
    config.recovery_generation = Some(4);
    config.public_key = Some(seed().verifying_key());
    let b = config
        .boundary(Arc::new(Local), true)?
        .ok_or(Error::Disabled)?;
    let s = service(&db, b.clone());
    let [
        (first, operation, owner, refusal),
        (second, _, _, _),
        (third, _, reviewed, _),
    ] = fixtures.as_slice()
    else {
        return Err("missing fixtures".into());
    };
    assert_eq!(
        s.latest_status(*owner).await?.ok_or("status")?.game,
        GameState::Unavailable
    );
    assert_eq!(
        s.latest_status(*reviewed).await?.ok_or("status")?.game,
        GameState::Review
    );
    b.ingest_receipt(&db.pool, refusal, &seed().sign(refusal).to_bytes())
        .await?;
    s.run_worker(100).await?;
    let pending = b.pending_intents(&db.pool, 0, 40).await?;
    let terminations: Vec<_> = pending
        .iter()
        .map(|raw| Intent::parse(raw).and_then(|intent| wire::id(&intent.termination_id)))
        .collect::<Result<_>>()?;
    assert_eq!(terminations.len(), 2);
    assert!(terminations.contains(first));
    assert!(terminations.contains(second));
    let reclassified: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='account.closure.restore_quarantine_reclassified' AND actor IS NULL",
    ).fetch_one(&db.pool).await?;
    assert_eq!(reclassified, 2);
    assert!(!terminations.contains(third));
    let conflict: Vec<u8> = sqlx::query_scalar(
        "SELECT receipt FROM plat3_closure_receipt_conflicts WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(&conflict, refusal);
    db.close().await
}

async fn r5_operator(db: &Database) -> TestResult<Uuid> {
    let actor = db.account().await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(actor).execute(&db.pool).await?;
    Ok(actor)
}

async fn r5_resolution(db: &Database, termination: Uuid) -> TestResult<Intent> {
    let bytes: Vec<u8> = sqlx::query_scalar(
        "SELECT intent FROM plat3_closure_commands
         WHERE termination_id=$1 AND command='ResolveAccountClosure'
         ORDER BY source_revision DESC LIMIT 1",
    )
    .bind(termination)
    .fetch_one(&db.pool)
    .await?;
    Ok(Intent::parse(&bytes)?)
}

fn r5_rejection(raw: &[u8], code: &str) -> TestResult<Vec<u8>> {
    let mut receipt = Receipt::parse(raw)?;
    receipt.outcome = "REJECTED".into();
    receipt.result_code = code.into();
    receipt.result_data = None;
    Ok(serde_json::to_vec(&receipt)?)
}

async fn r5_ingest(
    db: &Database,
    boundary: Arc<GameBoundary>,
    path: &str,
    bytes: Vec<u8>,
    authorized: bool,
) -> TestResult<axum::http::StatusCode> {
    use axum::{body::Body, http::Request};
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
    use tower::ServiceExt;

    let peer = Identity::san("closure-r5-test")?;
    let app = http::router(
        db.pool.clone(),
        boundary,
        String::new(),
        Arc::new(IdentityMap::new(vec![Binding {
            identity: peer.clone(),
            group: http::GROUP.into(),
        }])?),
    );
    let mut req = Request::post(format!("/internal/v1/game-auth/{path}"))
        .header("content-type", "application/json")
        .body(Body::from(bytes))?;
    if authorized {
        req.extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(peer));
    }
    Ok(app.oneshot(req).await?.status())
}

async fn r5_now(db: &Database) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
            .fetch_one(&db.pool)
            .await?,
    )
}

#[tokio::test]
async fn r5_terminal_same_cut_contradiction_requires_review() -> TestResult {
    use axum::http::StatusCode;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let b = boundary(settings(), recovery.clone());
    let service = service(&db, b.clone());
    let actor = r5_operator(&db).await?;
    for (finalize, advance_epoch) in [(false, false), (true, false), (true, true)] {
        let account = db.account().await?;
        let (termination, close) = issue(&db, &service, account).await;
        publish(&db, &b, &close, true).await;
        if finalize {
            assert!(service.finalize(account).await?);
        } else {
            service
                .cancel(
                    account,
                    &ActorProof(account.to_string()),
                    "termination test password",
                )
                .await?;
        }
        let resolve = r5_resolution(&db, termination.id).await?;
        let (receipt, mut projection, _) = publications(&resolve, r5_now(&db).await?, &b.authority);
        b.ingest_receipt(&db.pool, &receipt, &seed().sign(&receipt).to_bytes())
            .await?;
        projection.projection_revision = "2".into();
        let cut = serde_json::to_vec(&projection)?;
        b.ingest_projection(&db.pool, &cut, &seed().sign(&cut).to_bytes())
            .await?;
        let original = serde_json::to_vec(&projection)?;
        let status = || operator_status(&db.pool, &resolve.termination_id);
        assert_eq!(
            status().await?.ok_or("missing status")?.game,
            GameState::Confirmed
        );
        let mut conflict = projection.clone();
        conflict.closures.clear();
        let conflicting = serde_json::to_vec(&conflict)?;
        if advance_epoch {
            let (_, _, mut wm) = publications(&resolve, r5_now(&db).await?, &b.authority);
            wm.projection_epoch = "4".into();
            assert!(matches!(
                r5_ingest(
                    &db,
                    b.clone(),
                    "account-closure/watermark",
                    serde_json::to_vec(&wm)?,
                    true
                )
                .await?,
                StatusCode::SERVICE_UNAVAILABLE
            ));
        }
        assert_eq!(
            r5_ingest(
                &db,
                b.clone(),
                "account-closure",
                conflicting.clone(),
                false
            )
            .await?,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            r5_ingest(&db, b.clone(), "account-closure", conflicting.clone(), true).await?,
            StatusCode::CONFLICT
        );
        assert_eq!(
            status().await?.ok_or("missing status")?.game,
            GameState::Review
        );
        assert_eq!(
            service
                .latest_status(account)
                .await?
                .ok_or("missing owner status")?
                .game,
            GameState::Review
        );
        let (retained, invalid): (Vec<u8>, bool) = sqlx::query_as(
            "SELECT snapshot,invalid FROM plat3_closure_snapshots WHERE account_id=$1",
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(retained, original);
        assert!(invalid);
        for bytes in [original, conflicting] {
            assert!(sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM plat3_closure_projection_evidence WHERE account_id=$1 AND snapshot=$2)"
            ).bind(account).bind(bytes).fetch_one(&db.pool).await?);
        }

        let (_, _, mut wm) = publications(&resolve, r5_now(&db).await?, &b.authority);
        if advance_epoch {
            projection.projection_epoch = "4".into();
            projection.projection_revision = "1".into();
            wm.projection_epoch = "4".into();
        } else {
            projection.projection_revision = "3".into();
        }
        let refreshed = serde_json::to_vec(&projection)?;
        assert_eq!(
            r5_ingest(&db, b.clone(), "account-closure", refreshed.clone(), true).await?,
            StatusCode::SERVICE_UNAVAILABLE
        );
        b.ingest_watermark(
            &db.pool,
            &serde_json::to_vec(&wm)?,
            &seed().sign(&serde_json::to_vec(&wm)?).to_bytes(),
        )
        .await?;
        assert!(
            b.reconcile_quarantine(&db.pool, actor, termination.id, &digest(&refreshed))
                .await?
        );
        assert_eq!(
            status().await?.ok_or("missing status")?.game,
            GameState::Confirmed
        );
    }
    db.close().await
}

#[tokio::test]
async fn r5_operator_reconciles_linked_prior_and_legacy_receipt_disputes() -> TestResult {
    use axum::http::StatusCode;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let s = service(&db, b.clone());
    let actor = r5_operator(&db).await?;
    let auditor = db.account().await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_viewer'")
        .bind(auditor).execute(&db.pool).await?;

    for disputed in [
        "linked close",
        "prior resolution",
        "legacy",
        "late linked close",
    ] {
        let account = db.account().await?;
        let (t, close) = issue(&db, &s, account).await;
        let (close_receipt, _) = publish(&db, &b, &close, true).await;
        s.cancel(
            account,
            &ActorProof(account.to_string()),
            "termination test password",
        )
        .await?;
        let prior = r5_resolution(&db, t.id).await?;
        let (prior_receipt, _, _) = publications(&prior, r5_now(&db).await?, &b.authority);
        let expired = r5_rejection(&prior_receipt, "CHAR_CMD_INTENT_EXPIRED")?;
        assert_eq!(
            r5_ingest(&db, b.clone(), "character-commands/receipt", expired, true).await?,
            StatusCode::OK
        );
        b.reconcile_resolutions(&db.pool, 100).await?;
        let latest = r5_resolution(&db, t.id).await?;
        assert_ne!(latest.operation_id, prior.operation_id);
        let (receipt, mut projection, wm) = publications(&latest, r5_now(&db).await?, &b.authority);
        b.ingest_receipt(&db.pool, &receipt, &seed().sign(&receipt).to_bytes())
            .await?;
        projection.projection_revision = "2".into();
        let cut = serde_json::to_vec(&projection)?;
        b.ingest_projection(&db.pool, &cut, &seed().sign(&cut).to_bytes())
            .await?;
        let watermark = serde_json::to_vec(&wm)?;
        b.ingest_watermark(&db.pool, &watermark, &seed().sign(&watermark).to_bytes())
            .await?;
        let original = cut;
        let next = if disputed == "late linked close" {
            // Intake can win the account lock before a previously unseen dispute.
            Some(request(&s, account).await)
        } else {
            None
        };
        let (operation, disputed_bytes) = if disputed.ends_with("linked close") {
            (close.operation_id, &close_receipt)
        } else {
            (prior.operation_id, &prior_receipt)
        };
        if disputed == "legacy" {
            // The old migration could retain the current projection cut and an
            // invalid work row with no operation marker or conflicting bytes.
            sqlx::query("UPDATE plat3_closure_work SET invalid=true WHERE termination_id=$1")
                .bind(t.id)
                .execute(&db.pool)
                .await?;
            sqlx::query("INSERT INTO plat3_closure_projection_evidence(account_id,epoch,revision,snapshot_sha256,snapshot)
                         VALUES($1,3,2,sha256($2),$2)").bind(account).bind(&original).execute(&db.pool).await?;
        } else {
            let conflict = r5_rejection(disputed_bytes, "CHAR_CMD_OPERATION_CONFLICT")?;
            assert_eq!(
                r5_ingest(&db, b.clone(), "character-commands/receipt", conflict, true).await?,
                StatusCode::CONFLICT
            );
        }
        let status = || operator_status(&db.pool, &latest.termination_id);
        assert_eq!(
            status().await?.ok_or("missing terminal state")?.game,
            GameState::Review
        );
        assert!(matches!(
            b.reconcile_quarantine(&db.pool, actor, t.id, &digest(&original))
                .await,
            Err(Error::UnknownState)
        ));
        let quarantine = serde_json::to_value(b.inspect_quarantine(&db.pool, actor, t.id).await?)?;
        projection.projection_revision = "3".into();
        let raw = serde_json::to_vec(&projection)?;
        assert_eq!(
            r5_ingest(&db, b.clone(), "account-closure", raw.clone(), true).await?,
            StatusCode::OK
        );
        assert!(matches!(
            b.reconcile_quarantine(&db.pool, auditor, t.id, &digest(&raw))
                .await,
            Err(Error::Unauthorized)
        ));
        assert!(
            b.reconcile_quarantine(&db.pool, actor, t.id, &digest(&raw))
                .await?
        );
        assert_eq!(
            status().await?.ok_or("missing terminal state")?.game,
            GameState::Confirmed
        );

        assert!(
            quarantine["receipt_quarantined"]
                .as_bool()
                .unwrap_or_default()
        );
        if disputed == "legacy" {
            assert!(quarantine["receipt_conflict_operation_id"].is_null());
        } else {
            assert_eq!(quarantine["receipt_conflict_operation_id"], operation);
        }
        let audit: (Value, Value) = sqlx::query_as(
            "SELECT before,after FROM audit_log WHERE target=$1 AND action='account.closure.reconciled'",
        ).bind(t.id.to_string()).fetch_one(&db.pool).await?;
        let evidence = audit.0["receipt_evidence"]
            .as_array()
            .ok_or("missing audited evidence")?;
        assert_eq!(evidence.len(), 3);
        assert!(evidence.iter().any(|e| e["operation_id"] == operation));
        assert_eq!(audit.1["operation_id"], latest.operation_id);
        assert!(
            audit.1["superseded_disputes"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(operation.as_str())))
        );
        if let Some(next) = next {
            let latest_status = s
                .latest_status(account)
                .await?
                .ok_or("missing newer request")?;
            assert_eq!(latest_status.id, next.id);
            assert_eq!(latest_status.platform, PlatformState::Scheduled);
        }
    }
    db.close().await
}

#[tokio::test]
async fn r5_archived_commit_survives_rejection_first_and_worker_restart() -> TestResult {
    use axum::http::StatusCode;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let actor = r5_operator(&db).await?;
    for terminal in [false, true] {
        let new_boundary = || boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
        let b = new_boundary();
        let s = service(&db, b.clone());
        let account = db.account().await?;
        let (t, close) = issue(&db, &s, account).await;
        let intent = if terminal {
            publish(&db, &b, &close, false).await;
            s.cancel(
                account,
                &ActorProof(account.to_string()),
                "termination test password",
            )
            .await?;
            r5_resolution(&db, t.id).await?
        } else {
            close
        };
        let clock = r5_now(&db).await?;
        let (committed, mut projection, wm) = publications(&intent, clock, &b.authority);
        let rejected = r5_rejection(&committed, "CHAR_CMD_INTENT_EXPIRED")?;
        if terminal {
            projection.projection_revision = "2".into();
        }
        let first_cut = serde_json::to_vec(&projection)?;
        assert_eq!(
            r5_ingest(&db, b.clone(), "account-closure", first_cut.clone(), true).await?,
            StatusCode::OK
        );
        assert_eq!(
            r5_ingest(
                &db,
                b.clone(),
                "character-commands/receipt",
                rejected.clone(),
                true
            )
            .await?,
            StatusCode::OK
        );
        assert_eq!(
            r5_ingest(
                &db,
                b.clone(),
                "character-commands/receipt",
                committed.clone(),
                false
            )
            .await?,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            r5_ingest(
                &db,
                b.clone(),
                "character-commands/receipt",
                committed.clone(),
                true
            )
            .await?,
            StatusCode::CONFLICT
        );
        if !terminal {
            sqlx::query("DELETE FROM account_character_snapshots WHERE account_id=$1")
                .bind(account)
                .execute(&db.pool)
                .await?;
            publish_empty_portfolio(&db, &b, &intent, clock).await;
        }
        let original_command_count: i64 = if terminal { 2 } else { 1 };
        let count_commands = || {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM plat3_closure_commands WHERE termination_id=$1",
            )
            .bind(t.id)
            .fetch_one(&db.pool)
        };
        assert_eq!(count_commands().await?, original_command_count);
        assert!(matches!(
            b.reconcile_quarantine(&db.pool, actor, t.id, &digest(&first_cut))
                .await,
            Err(Error::UnknownState)
        ));
        projection.projection_revision =
            (wire::number(&projection.projection_revision, true)? + 1).to_string();
        let fresh = serde_json::to_vec(&projection)?;
        assert_eq!(
            r5_ingest(&db, b.clone(), "account-closure", fresh.clone(), true).await?,
            StatusCode::OK
        );
        assert_eq!(
            r5_ingest(
                &db,
                b.clone(),
                "account-closure/watermark",
                serde_json::to_vec(&wm)?,
                true
            )
            .await?,
            StatusCode::OK
        );

        let hash = digest(&fresh);
        assert!(matches!(
            b.reconcile_quarantine(&db.pool, account, t.id, &hash).await,
            Err(Error::Unauthorized)
        ));
        if !terminal {
            sqlx::query(
                "ALTER TABLE audit_log ADD CONSTRAINT reject_reconciliation
                         CHECK (action <> 'account.closure.reconciled') NOT VALID",
            )
            .execute(&db.pool)
            .await?;
            assert!(matches!(
                b.reconcile_quarantine(&db.pool, actor, t.id, &hash).await,
                Err(Error::Database(_))
            ));
            assert!(b.inspect_quarantine(&db.pool, actor, t.id).await?.is_some());
            sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT reject_reconciliation")
                .execute(&db.pool)
                .await?;
        }
        let b = new_boundary();
        assert!(b.reconcile_quarantine(&db.pool, actor, t.id, &hash).await?);
        assert!(!b.reconcile_quarantine(&db.pool, actor, t.id, &hash).await?);
        assert_eq!(
            r5_ingest(
                &db,
                b.clone(),
                "character-commands/receipt",
                committed.clone(),
                true
            )
            .await?,
            StatusCode::CONFLICT
        );
        assert_eq!(
            r5_ingest(
                &db,
                b.clone(),
                "character-commands/receipt",
                rejected.clone(),
                true
            )
            .await?,
            StatusCode::OK
        );

        let restarted = service(&db, b.clone());
        if terminal {
            b.reconcile_resolutions(&db.pool, 100).await?;
            assert_eq!(count_commands().await?, original_command_count);
            assert_eq!(
                restarted
                    .latest_status(account)
                    .await?
                    .ok_or("missing owner status")?
                    .game,
                GameState::Confirmed
            );
            projection.projection_epoch = "4".into();
            projection.projection_revision = "1".into();
            assert_eq!(
                r5_ingest(
                    &db,
                    b.clone(),
                    "account-closure",
                    serde_json::to_vec(&projection)?,
                    true
                )
                .await?,
                StatusCode::OK
            );
            assert_eq!(
                restarted
                    .latest_status(account)
                    .await?
                    .ok_or("missing owner status")?
                    .game,
                GameState::Confirmed
            );
        } else {
            assert_eq!(
                restarted
                    .latest_status(account)
                    .await?
                    .ok_or("missing owner status")?
                    .game,
                GameState::CloseReceipt
            );
            assert_eq!(restarted.run_worker(100).await?.finalized, 1);
            assert_eq!(count_commands().await?, original_command_count + 1);
        }
        let (first, alternative): (Vec<u8>, Vec<u8>) = sqlx::query_as(
            "SELECT r.receipt,x.receipt FROM plat3_closure_receipts r
             JOIN plat3_closure_receipt_conflicts x USING(operation_id) WHERE operation_id=$1",
        )
        .bind(wire::id(&intent.operation_id)?)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!((first, alternative), (rejected, committed));
    }
    db.close().await
}

#[tokio::test]
async fn r5_prior_commit_requires_later_attempt_to_be_resolved() -> TestResult {
    use axum::http::StatusCode;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let s = service(&db, b.clone());
    let actor = r5_operator(&db).await?;
    for terminal in [false, true] {
        let account = db.account().await?;
        let (t, close) = issue(&db, &s, account).await;
        let prior = if terminal {
            publish(&db, &b, &close, false).await;
            s.cancel(
                account,
                &ActorProof(account.to_string()),
                "termination test password",
            )
            .await?;
            r5_resolution(&db, t.id).await?
        } else {
            close
        };
        let clock = r5_now(&db).await?;
        let (committed, mut projection, wm) = publications(&prior, clock, &b.authority);
        if terminal {
            projection.projection_revision = "2".into();
        }
        let path = "character-commands/receipt";
        let rejected = r5_rejection(&committed, "CHAR_CMD_INTENT_EXPIRED")?;
        assert_eq!(
            r5_ingest(&db, b.clone(), path, rejected, true).await?,
            StatusCode::OK
        );
        if terminal {
            b.reconcile_resolutions(&db.pool, 100).await?;
        } else {
            assert_eq!(s.run_worker(100).await?.blocked, 1);
            publish_empty_portfolio(&db, &b, &prior, clock).await;
        }
        let latest =
            || {
                sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT intent FROM plat3_closure_commands WHERE termination_id=$1 AND command=$2
             ORDER BY source_revision DESC LIMIT 1",
        ).bind(t.id).bind(&prior.command).fetch_one(&db.pool)
            };
        let newer = Intent::parse(&latest().await?)?;
        assert_ne!(prior.operation_id, newer.operation_id);
        assert_eq!(
            r5_ingest(&db, b.clone(), path, committed, true).await?,
            StatusCode::CONFLICT
        );
        let raw = serde_json::to_vec(&projection)?;
        assert_eq!(
            r5_ingest(&db, b.clone(), "account-closure", raw.clone(), true).await?,
            StatusCode::OK
        );
        assert_eq!(
            r5_ingest(
                &db,
                b.clone(),
                "account-closure/watermark",
                serde_json::to_vec(&wm)?,
                true
            )
            .await?,
            StatusCode::OK
        );
        assert!(matches!(
            b.reconcile_quarantine(&db.pool, actor, t.id, &digest(&raw))
                .await,
            Err(Error::UnknownState)
        ));
        let (newer_bytes, _, _) = publications(&newer, r5_now(&db).await?, &b.authority);
        let newer_rejected = r5_rejection(&newer_bytes, "CHAR_CMD_INTENT_EXPIRED")?;
        assert_eq!(
            r5_ingest(&db, b.clone(), path, newer_rejected, true).await?,
            StatusCode::OK
        );
        assert!(
            b.reconcile_quarantine(&db.pool, actor, t.id, &digest(&raw))
                .await?
        );
        if terminal {
            assert_eq!(
                s.latest_status(account)
                    .await?
                    .ok_or("missing owner status")?
                    .game,
                GameState::Confirmed
            );
            b.reconcile_resolutions(&db.pool, 100).await?;
            assert_eq!(
                r5_resolution(&db, t.id).await?.operation_id,
                newer.operation_id
            );
        } else {
            assert_eq!(s.run_worker(100).await?.finalized, 1);
            let resolution = r5_resolution(&db, t.id).await?;
            assert_eq!(resolution.close_operation_id, Some(prior.operation_id));
        }
    }
    db.close().await
}

#[tokio::test]
async fn r5_worker_recovery_floor_includes_archived_receipts() -> TestResult {
    use axum::http::StatusCode;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let mut config = runtime_config(true);
    let old = config.boundary(Arc::new(Local), true)?.ok_or("disabled")?;
    let service_at_old_floor = service(&db, old.clone());
    let disputed = db.account().await?;
    let (_, close) = issue(&db, &service_at_old_floor, disputed).await;
    let (committed, _, _) = publications(&close, r5_now(&db).await?, &old.authority);
    let first = r5_rejection(&committed, "CHAR_CMD_INTENT_EXPIRED")?;
    let path = "character-commands/receipt";
    assert_eq!(
        r5_ingest(&db, old, path, first.clone(), true).await?,
        StatusCode::OK
    );

    config.recovery_generation = Some(4);
    let current = config.boundary(Arc::new(Local), true)?.ok_or("disabled")?;
    let mut later = Receipt::parse(&first)?;
    later.recovery_generation = "4".into();
    later.result_code = "CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION".into();
    let later = serde_json::to_vec(&later)?;
    assert_eq!(
        r5_ingest(&db, current.clone(), path, later, true).await?,
        StatusCode::CONFLICT
    );

    let owner = db.account().await?;
    let pending = request(&service_at_old_floor, owner).await;
    db.due(pending.id).await?;
    let command = || {
        sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT intent FROM plat3_closure_commands WHERE termination_id=$1",
        )
        .bind(pending.id)
        .fetch_optional(&db.pool)
    };
    service_at_old_floor.run_worker(100).await?;
    assert!(
        command().await?.is_none(),
        "the older floor must refuse issuance"
    );
    service(&db, current).run_worker(100).await?;
    let issued = Intent::parse(&command().await?.ok_or("missing close intent")?)?;
    assert_eq!(issued.expected_recovery_generation, "4");
    db.close().await
}

async fn seed_live_email_change(pool: &PgPool, account: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,
                                         revert_hash,immediate,apply_after,expires_at,revert_until)
         SELECT id,'primary',email,'replacement@example.test',sha256('confirm'::bytea),
                sha256('revert'::bytea),false,now()+interval '7 days',now()+interval '8 days',
                now()+interval '30 days' FROM accounts WHERE id=$1",
    )
    .bind(account)
    .execute(pool)
    .await?;
    Ok(())
}

#[tokio::test]
async fn lifecycle_attestation_refuses_a_pre_upgrade_close_with_live_email_change() -> TestResult {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
    use tower::ServiceExt;

    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let account = db.account().await?;
    let game = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let worker = service(&db, game.clone());
    let (closure, _) = issue(&db, &worker, account).await;
    seed_live_email_change(&db.pool, account).await?;
    let peer = Identity::san("closure-character")?;
    let app = http::router(
        db.pool.clone(),
        game,
        String::new(),
        Arc::new(IdentityMap::new(vec![Binding {
            identity: peer.clone(),
            group: http::GROUP.into(),
        }])?),
    );
    let raw = serde_json::to_vec(&wire::LifecycleRequest {
        contract_version: 2,
        operation: "ReadAccountClosureLifecycleV1".into(),
        source_authority: "oteryn:character-authority:primary".into(),
        account_id: account.to_string(),
        termination_id: closure.id.to_string(),
        recovery_generation: "3".into(),
        audience: "OTERYN_PLATFORM_CHARACTER_AUTHORITY".into(),
    })?;
    let call = || async {
        let request = Request::post("/internal/v1/game-auth/account-closure/lifecycle/read")
            .header("content-type", "application/json")
            .extension(VerifiedClient::from_verified_tls13_http11(peer.clone()))
            .body(Body::from(raw.clone()))?;
        Ok::<_, Box<dyn std::error::Error>>(app.clone().oneshot(request).await?)
    };
    let malformed = Request::post("/internal/v1/game-auth/account-closure/lifecycle/read")
        .header("content-type", "application/json")
        .extension(VerifiedClient::from_verified_tls13_http11(peer.clone()))
        .body(Body::from("{}"))?;
    assert_eq!(
        app.clone().oneshot(malformed).await?.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(call().await?.status(), StatusCode::SERVICE_UNAVAILABLE);
    sqlx::query("UPDATE account_email_changes SET cancelled_at=now() WHERE account_id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'",
    ).bind(account).execute(&db.pool).await?;
    assert_eq!(call().await?.status(), StatusCode::SERVICE_UNAVAILABLE);
    let survivor = db.account().await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'",
    ).bind(survivor).execute(&db.pool).await?;
    sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,decode('00','hex'),true)")
        .bind(survivor).execute(&db.pool).await?;
    let reply = call().await?;
    assert_eq!(reply.status(), StatusCode::OK);
    let observed: wire::LifecycleObservation =
        serde_json::from_slice(&axum::body::to_bytes(reply.into_body(), 2048).await?)?;
    assert_eq!(observed.phase, "CLOSE");
    assert!(observed.financial_obligations_clear);
    db.close().await
}

#[tokio::test]
async fn delayed_close_waits_for_both_snapshots_after_restore_acknowledgement() -> TestResult {
    post_restore_resnapshot("en", true).await
}

#[tokio::test]
async fn postgres_polish_account_resnapshots_after_restore() -> TestResult {
    post_restore_resnapshot("pl", false).await
}

async fn post_restore_resnapshot(locale: &str, portfolio_first: bool) -> TestResult {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use oteryn_characters::lcfa;
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
    use tower::ServiceExt;

    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let recovery = Arc::new(Recovery(AtomicU64::new(3)));
    let boundary = boundary(settings(), recovery.clone());
    let worker = service(&db, boundary.clone());
    let account = db.account().await?;
    sqlx::query("UPDATE accounts SET locale=$2 WHERE id=$1")
        .bind(account)
        .bind(locale)
        .execute(&db.pool)
        .await?;
    let (termination, intent) = issue(&db, &worker, account).await;
    let session = "e".repeat(64);
    let export = crate::export::ExportConfig { enabled: true };
    sqlx::query(
        "INSERT INTO web_sessions
         (id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until)
         VALUES ($1,$2,repeat('a',64),'closure-test',now()+interval '1 hour',now()+interval '1 day',now()+interval '5 minutes')",
    ).bind(digest(session.as_bytes())).bind(account).execute(&db.pool).await?;

    let state = || {
        sqlx::query_as::<_, (String, bool, bool, i64)>(
            "SELECT a.status,a.password_hash='!closed' AND a.email='terminated+'||a.id::text,
                t.finalized_at IS NOT NULL,
                (SELECT count(*) FROM web_sessions WHERE account_id=a.id)
             FROM accounts a JOIN account_terminations t ON t.account_id=a.id WHERE t.id=$1",
        )
        .bind(termination.id)
        .fetch_one(&db.pool)
    };

    // Set the restore acknowledgement in the recent past to exercise the exact
    // floor deterministically without waiting for the clock to cross it.
    let early = r5_now(&db)
        .await?
        .max(wire::time(&intent.issued_at_source)?);
    let fresh = early + 1;
    // LCFA rounds its clock down and accepts observations up to one second ahead.
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while OffsetDateTime::now_utc().unix_timestamp() < early {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await?;
    let (receipt, mut projection, mut watermark) =
        publications(&intent, early, &boundary.authority);
    // Retain the receipt before the restore. A first delayed receipt follows
    // the separate first-receipt proof path.
    boundary
        .ingest_receipt(&db.pool, &receipt, &seed().sign(&receipt).to_bytes())
        .await?;
    sqlx::query(
        r#"INSERT INTO character_restore_notices
             (restore_event_id,notice_json,new_recovery_generation,received_at,acknowledged_at)
         VALUES ($1,jsonb_build_object('restored_generation','4','source_authority',$4::text)::text,
                 $2,to_timestamp($3),to_timestamp($3))"#,
    )
    .bind(Uuid::now_v7())
    .bind(format!("{:020}", 5))
    .bind(fresh - 6)
    .bind(&boundary.authority)
    .execute(&db.pool)
    .await?;
    recovery.0.store(5, Ordering::SeqCst);

    let closure_peer = Identity::san("closure-restore-test")?;
    let portfolio_peer = Identity::san("portfolio-restore-test")?;
    let identities = Arc::new(IdentityMap::new(vec![
        Binding {
            identity: closure_peer.clone(),
            group: http::GROUP.into(),
        },
        Binding {
            identity: portfolio_peer.clone(),
            group: "native-account-characters".into(),
        },
    ])?);
    let app = http::router(
        db.pool.clone(),
        boundary.clone(),
        "closure-test".into(),
        identities.clone(),
    )
    .merge(lcfa::router(
        lcfa::Projection::new(
            db.pool.clone(),
            lcfa::Settings {
                enabled: true,
                environment: oteryn_core::Environment::Testing,
                source_authority: boundary.portfolio_authority.clone(),
                ..Default::default()
            },
            Arc::new(lcfa::DenyAccounts),
        ),
        identities,
    ));
    let post = |path: &str, raw: Vec<u8>, peer: Option<&Identity>| {
        let mut request = Request::post(format!("/internal/v1/game-auth/{path}"))
            .header("content-type", "application/json");
        if let Some(peer) = peer {
            request = request.extension(VerifiedClient::from_verified_tls13_http11(peer.clone()));
        }
        let request = request.body(Body::from(raw));
        let app = app.clone();
        async move { Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request?).await?) }
    };
    let portfolio = |revision: &str, observed: i64| {
        serde_json::json!({
            "contract_version": 1,
            "operation": "PublishAccountCharactersV1",
            "source_authority": boundary.portfolio_authority,
            "account_id": account,
            "projection_epoch": "4",
            "projection_revision": revision,
            "source_observed_at": observed.to_string(),
            "characters": [],
        })
        .to_string()
        .into_bytes()
    };
    const FLOOR: &str = "oteryn-closure-proof-not-before";
    const CLOSURE: &str = "account-closure";
    const PORTFOLIO: &str = "native-account-characters";
    let expected_floor = fresh.to_string();
    projection.projection_epoch = "4".into();
    projection.source_observed_at = early.to_string();
    watermark.projection_epoch = "4".into();
    watermark.complete_through = expected_floor.clone();
    watermark.observed_at = expected_floor.clone();
    let snapshot = serde_json::to_vec(&projection)?;
    let refused = post(CLOSURE, snapshot.clone(), None).await?;
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    assert!(!refused.headers().contains_key(FLOOR));
    let replay = post("character-commands/receipt", receipt, Some(&closure_peer)).await?;
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(replay.headers()[FLOOR], expected_floor.as_str());
    let published = post(CLOSURE, snapshot, Some(&closure_peer)).await?;
    assert_eq!(published.status(), StatusCode::OK);
    assert_eq!(published.headers()[FLOOR], expected_floor.as_str());
    assert_eq!(
        post(PORTFOLIO, portfolio("12", early), Some(&portfolio_peer))
            .await?
            .status(),
        StatusCode::OK
    );

    let portfolio_watermark = serde_json::json!({
        "contract_version": 1,
        "operation": "PublishProjectionWatermarkV1",
        "source_authority": boundary.portfolio_authority,
        "projection_epoch": "4",
        "complete_through": expected_floor,
        "observed_at": expected_floor,
    });
    let closure_watermark = serde_json::to_vec(&watermark)?;
    assert_eq!(
        post(
            "account-closure/watermark",
            closure_watermark,
            Some(&closure_peer)
        )
        .await?
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        post(
            "native-account-characters/watermark",
            portfolio_watermark.to_string().into_bytes(),
            Some(&portfolio_peer)
        )
        .await?
        .status(),
        StatusCode::OK
    );
    assert_eq!(worker.run_worker(100).await?.blocked, 1);

    // Updating timestamps on a replay leaves the retained observations intact.
    projection.source_observed_at = fresh.to_string();
    let replay = post(
        CLOSURE,
        serde_json::to_vec(&projection)?,
        Some(&closure_peer),
    )
    .await?;
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(replay.headers()[FLOOR], expected_floor.as_str());
    assert_eq!(
        post(PORTFOLIO, portfolio("12", fresh), Some(&portfolio_peer))
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(worker.run_worker(100).await?.blocked, 1);

    projection.projection_revision =
        (wire::number(&projection.projection_revision, true)? + 1).to_string();
    let closure_refresh = || async {
        let response = post(
            CLOSURE,
            serde_json::to_vec(&projection)?,
            Some(&closure_peer),
        )
        .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[FLOOR], expected_floor.as_str());
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let portfolio_refresh = || async {
        assert_eq!(
            post(PORTFOLIO, portfolio("13", fresh), Some(&portfolio_peer))
                .await?
                .status(),
            StatusCode::OK
        );
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    if portfolio_first {
        portfolio_refresh().await?;
    } else {
        closure_refresh().await?;
    }
    assert_eq!(worker.run_worker(100).await?.blocked, 1);
    assert!(worker.has_pending(account).await?);
    assert_eq!(state().await?, ("active".into(), false, false, 1));
    assert_eq!(
        crate::export::export_account(&db.pool, &export, &session).await,
        Ok(account)
    );
    if portfolio_first {
        closure_refresh().await?;
    } else {
        portfolio_refresh().await?;
    }
    assert_eq!(worker.run_worker(100).await?.finalized, 1);
    assert_eq!(worker.run_worker(100).await?, WorkerResult::default());
    assert!(!worker.has_pending(account).await?);
    assert_eq!(state().await?, ("closed".into(), true, true, 0));
    assert_eq!(
        crate::export::export_account(&db.pool, &export, &session).await,
        Err(StatusCode::FORBIDDEN)
    );
    let finalized_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM account_termination_events WHERE termination_id=$1 AND kind='finalized'",
    ).bind(termination.id).fetch_one(&db.pool).await?;
    assert_eq!(finalized_events, 1);
    let resolution = r5_resolution(&db, termination.id).await?;
    assert_eq!(resolution.decision.as_deref(), Some("FINALIZE"));
    assert_eq!(resolution.close_operation_id, Some(intent.operation_id));
    db.close().await
}

#[tokio::test]
async fn postgres_closure_pull_reconciles_past_locked_resolution() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let b = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    let s = service(&db, b.clone());
    let mut fixtures = Vec::new();
    let mut receipts = Vec::new();
    for _ in 0..2 {
        let account = db.account().await?;
        let (t, _) = issue(&db, &s, account).await;
        s.cancel(
            account,
            &ActorProof(account.to_string()),
            "termination test password",
        )
        .await?;
        let raw: Vec<u8> = sqlx::query_scalar(
            "SELECT intent FROM plat3_closure_commands WHERE termination_id=$1 AND command='ResolveAccountClosure'",
        ).bind(t.id).fetch_one(&db.pool).await?;
        let intent = Intent::parse(&raw)?;
        let mut receipt = Receipt::parse(&vectors().remove(1).1)?;
        receipt.command = intent.command.clone();
        receipt.operation_id = intent.operation_id.clone();
        receipt.outcome = "REJECTED".into();
        receipt.result_code = "CHAR_CMD_INTENT_EXPIRED".into();
        receipt.result_data = None;
        receipt.recovery_generation = "3".into();
        receipt.decided_at = intent.issued_at_source;
        let raw = serde_json::to_vec(&receipt)?;
        receipts.push(raw);
        fixtures.push((account, t.id));
    }
    for raw in receipts {
        b.ingest_receipt(&db.pool, &raw, &seed().sign(&raw).to_bytes())
            .await?;
    }
    sqlx::query(
        "UPDATE plat3_closure_work SET next_resolution_attempt=CASE WHEN termination_id=$1
             THEN clock_timestamp()-interval '1 day' ELSE clock_timestamp() END
         WHERE termination_id IN ($1,$2)",
    )
    .bind(fixtures[0].1)
    .bind(fixtures[1].1)
    .execute(&db.pool)
    .await?;
    let mut held = db.pool.begin().await?;
    super::super::lock(&mut held, fixtures[0].0)
        .await?
        .ok_or("missing account")?;
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        b.pending_intents(&db.pool, 0, 1),
    )
    .await??;
    let commands = |id| {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM plat3_closure_commands WHERE termination_id=$1 AND command='ResolveAccountClosure'",
        ).bind(id).fetch_one(&db.pool)
    };
    assert_eq!(commands(fixtures[0].1).await?, 1);
    assert_eq!(commands(fixtures[1].1).await?, 2);
    held.rollback().await?;
    let restarted = boundary(settings(), Arc::new(Recovery(AtomicU64::new(3))));
    restarted.pending_intents(&db.pool, 0, 40).await?;
    restarted.pending_intents(&db.pool, 0, 40).await?;
    assert_eq!(commands(fixtures[0].1).await?, 2);
    assert_eq!(commands(fixtures[1].1).await?, 2);
    db.close().await
}
