use ed25519_dalek::{Signer, SigningKey};
use oteryn_identity::{
    password,
    termination::{
        ActorProof, Boundary, BoundaryFuture, Config, Error, Terminations, WorkerResult,
        game_closure::{GameBoundary, Intent, Projection, Receipt, Watermark, runtime},
        status::{GameState, PlatformState, operator_status},
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};
use std::{process::Command, sync::Arc};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const PASSWORD: &str = "fixture termination password";
const AUTHORITY: &str = "oteryn:character-authority:primary";

#[derive(Debug)]
struct TestAccountBoundary;

impl Boundary for TestAccountBoundary {
    fn authorize<'a>(
        &'a self,
        _: &'a mut Transaction<'_, Postgres>,
        account: Uuid,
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
        account: Uuid,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            let owns_characters: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM account_characters WHERE account_id=$1)",
            )
            .bind(account)
            .fetch_one(&mut **tx)
            .await?;
            if owns_characters {
                Err(Error::UnknownState)
            } else {
                Ok(())
            }
        })
    }

    fn revoke<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: Uuid,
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn digest(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn boundary(generation: &str, key: &SigningKey) -> TestResult<Arc<GameBoundary>> {
    Ok(runtime::Config::load(|name| match name {
        "PORTAL_ACCOUNT_CLOSURE_ENABLED" => Some("true".into()),
        "PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION" => Some(generation.into()),
        "PORTAL_ACCOUNT_CLOSURE_PUBLIC_KEY_HEX" => Some(hex(key.verifying_key().as_bytes())),
        "OTERYN_LCFA_SOURCE_AUTHORITY" => Some(AUTHORITY.into()),
        _ => None,
    })?
    .boundary(Arc::new(TestAccountBoundary), true)?
    .ok_or("closure must be enabled")?)
}

fn worker(pool: &PgPool, boundary: Arc<GameBoundary>) -> TestResult<Terminations> {
    Ok(Terminations::new(
        pool.clone(),
        Config {
            enabled: true,
            ..Config::default()
        },
        boundary,
    )?)
}

async fn account(pool: &PgPool, locale: &str) -> TestResult<Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO accounts (email,password_hash,status,locale,email_verified_at)
         VALUES ($1,$2,'active',$3,now()) RETURNING id",
    )
    .bind(format!("{}@example.test", Uuid::now_v7()))
    .bind(password::hash(PASSWORD)?)
    .bind(locale)
    .fetch_one(pool)
    .await?)
}

async fn intent(pool: &PgPool, termination: Uuid, command: &str) -> TestResult<Intent> {
    let bytes: Vec<u8> = sqlx::query_scalar(
        "SELECT intent FROM plat3_closure_commands WHERE termination_id=$1 AND command=$2",
    )
    .bind(termination)
    .bind(command)
    .fetch_one(pool)
    .await?;
    Ok(Intent::parse(&bytes)?)
}

fn publications(intent: &Intent, state: &str, revision: &str) -> TestResult<(Receipt, Projection)> {
    let fixture: Value = serde_json::from_slice(include_bytes!(
        "../../../crates/identity/src/termination/fixtures/closure.json"
    ))?;
    let wire = |name: &str| {
        fixture["vectors"]
            .as_array()
            .and_then(|vectors| {
                vectors
                    .iter()
                    .find(|vector| vector["name"] == name)?
                    .get("wire")?
                    .as_str()
            })
            .ok_or("missing wire fixture")
    };
    let mut receipt = Receipt::parse(wire("closed_receipt")?.as_bytes())?;
    receipt.command.clone_from(&intent.command);
    receipt.operation_id.clone_from(&intent.operation_id);
    receipt
        .recovery_generation
        .clone_from(&intent.expected_recovery_generation);
    receipt.decided_at.clone_from(&intent.issued_at_source);
    let result = receipt
        .result_data
        .as_mut()
        .ok_or("missing receipt result")?;
    result.account_id.clone_from(&intent.account_id);
    result.termination_id.clone_from(&intent.termination_id);
    result
        .lifecycle_generation
        .clone_from(&intent.lifecycle_generation);
    result.closure_state = state.into();
    result.projection_revision = revision.into();
    let encoded = serde_json::to_string(result)?;
    let (body, _) = encoded
        .rsplit_once(",\"proof_sha256\":")
        .ok_or("missing proof field")?;
    result.proof_sha256 = digest(format!("{body}}}").as_bytes());
    let proof = result.proof_sha256.clone();

    let mut projection = Projection::parse(wire("closure_projection")?.as_bytes())?;
    projection.account_id.clone_from(&intent.account_id);
    projection
        .source_observed_at
        .clone_from(&receipt.decided_at);
    projection.projection_revision = revision.into();
    let record = &mut projection.closures[0];
    record.termination_id.clone_from(&intent.termination_id);
    record.operation_id.clone_from(&intent.operation_id);
    record
        .lifecycle_generation
        .clone_from(&intent.lifecycle_generation);
    record.closure_state = state.into();
    record.receipt_digest = digest(&serde_json::to_vec(&receipt)?);
    record.proof_sha256 = proof;
    Ok((receipt, projection))
}

async fn publish_watermark(
    pool: &PgPool,
    game: &GameBoundary,
    key: &SigningKey,
    epoch: &str,
) -> TestResult {
    let now: i64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
        .fetch_one(pool)
        .await?;
    let raw = serde_json::to_vec(&Watermark {
        contract_version: 2,
        operation: "PublishProjectionWatermarkV1".into(),
        source_authority: AUTHORITY.into(),
        family: "account_closure".into(),
        projection_epoch: epoch.into(),
        complete_through: now.to_string(),
        observed_at: now.to_string(),
    })?;
    game.ingest_watermark(pool, &raw, &key.sign(&raw).to_bytes())
        .await?;
    Ok(())
}

async fn cli(
    url: &str,
    enabled: bool,
    actor: Uuid,
    termination: Uuid,
    hash: Option<&str>,
) -> TestResult<Value> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
    command
        .args([
            "closure-reconcile",
            if hash.is_some() { "apply" } else { "inspect" },
            "--actor",
        ])
        .arg(actor.to_string())
        .arg(termination.to_string())
        .env_clear()
        .env("OTERYN_ENV", "testing")
        .env("OTERYN_DATABASE_URL", url)
        .env("PORTAL_ACCOUNT_CLOSURE_ENABLED", enabled.to_string())
        .env("PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION", "5");
    if let Some(hash) = hash {
        command.arg(hash);
    }
    let output = tokio::task::spawn_blocking(move || command.output()).await??;
    if output.status.success() {
        Ok(serde_json::from_slice(&output.stdout)?)
    } else {
        assert_eq!(output.status.code(), Some(2));
        Ok(serde_json::from_slice(&output.stderr)?)
    }
}

async fn historical_resolution(
    pool: &PgPool,
    url: &str,
    finalize: bool,
    locale: &str,
) -> TestResult {
    let key = SigningKey::from_bytes(&[0x42; 32]);
    let game = boundary("3", &key)?;
    let service = worker(pool, game.clone())?;
    let owner = account(pool, locale).await?;
    let actor = account(pool, locale).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(actor).execute(pool).await?;
    let proof = ActorProof(owner.to_string());
    let termination = service
        .request(owner, &proof, PASSWORD, "TERMINATE")
        .await?
        .id;
    sqlx::query("UPDATE account_terminations SET created_at=now()-interval '15 days',scheduled_for=now()-interval '1 day' WHERE id=$1")
        .bind(termination).execute(pool).await?;
    assert_eq!(service.run_worker(100).await?.blocked, 1);

    let close = intent(pool, termination, "CloseAccount").await?;
    let (mut close_receipt, projection) = publications(&close, "CLOSED_DETACHED", "12")?;
    let raw = serde_json::to_vec(&close_receipt)?;
    game.ingest_receipt(pool, &raw, &key.sign(&raw).to_bytes())
        .await?;
    let raw = serde_json::to_vec(&projection)?;
    game.ingest_projection(pool, &raw, &key.sign(&raw).to_bytes())
        .await?;
    publish_watermark(pool, &game, &key, "3").await?;
    let (platform, state) = if finalize {
        let observed = close.issued_at_source.parse::<i64>()?;
        sqlx::query("UPDATE account_character_feed SET highest_epoch='3',watermark_epoch='3',source_authority=$1,complete_through=$2,observed_at=$2 WHERE id=1")
            .bind(AUTHORITY).bind(observed).execute(pool).await?;
        sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,$2,'3','12',$3,sha256('empty'::bytea))")
            .bind(owner).bind(AUTHORITY).bind(observed).execute(pool).await?;
        assert_eq!(service.run_worker(100).await?.finalized, 1);
        (PlatformState::Finalized, "FINALIZED")
    } else {
        service.cancel(owner, &proof, PASSWORD).await?;
        (PlatformState::Cancelled, "CANCELLED")
    };

    let resolution = intent(pool, termination, "ResolveAccountClosure").await?;
    assert_eq!(resolution.expected_recovery_generation, "3");
    let operation: Uuid = resolution.operation_id.parse()?;
    let (mut receipt, mut projection) = publications(&resolution, state, "13")?;
    let retained = serde_json::to_vec(&receipt)?;
    game.ingest_receipt(pool, &retained, &key.sign(&retained).to_bytes())
        .await?;
    let original = serde_json::to_vec(&projection)?;
    game.ingest_projection(pool, &original, &key.sign(&original).to_bytes())
        .await?;
    receipt.outcome = "REJECTED".into();
    receipt.result_code = "CHAR_CMD_ACCOUNT_CLOSE_RESOLUTION_CONFLICT".into();
    receipt.result_data = None;
    let conflict = serde_json::to_vec(&receipt)?;
    assert!(matches!(
        game.ingest_receipt(pool, &conflict, &key.sign(&conflict).to_bytes())
            .await,
        Err(Error::Conflict)
    ));
    // The cancelled account also has a disputed linked CloseAccount. The CLI
    // must audit both operations when the new cut proves the terminal outcome.
    if !finalize {
        close_receipt.outcome = "REJECTED".into();
        close_receipt.result_code = "CHAR_CMD_OPERATION_CONFLICT".into();
        close_receipt.result_data = None;
        let other = serde_json::to_vec(&close_receipt)?;
        assert!(matches!(
            game.ingest_receipt(pool, &other, &key.sign(&other).to_bytes())
                .await,
            Err(Error::Conflict)
        ));
    }
    let mut contradictory = projection.clone();
    contradictory.closures.clear();
    let raw = serde_json::to_vec(&contradictory)?;
    assert!(matches!(
        game.ingest_projection(pool, &raw, &key.sign(&raw).to_bytes())
            .await,
        Err(Error::Conflict)
    ));
    drop(service);
    drop(game);

    let game = boundary("5", &key)?;
    let restarted_worker = worker(pool, game.clone())?;
    let apply = async |hash: &str| cli(url, true, actor, termination, Some(hash)).await;
    let inspect = || cli(url, true, actor, termination, None);
    let pending = json!({"error": "Pending"});
    game.ingest_receipt(pool, &retained, &key.sign(&retained).to_bytes())
        .await?;
    let quarantine = inspect().await?;
    assert_eq!(quarantine["status"], "quarantined");
    assert_eq!(quarantine["quarantine"]["receipt_quarantined"], true);
    assert_eq!(quarantine["quarantine"]["projection_quarantined"], true);

    // A matching revision within the historical epoch cannot prove recovery.
    projection.projection_revision = "14".into();
    let raw = serde_json::to_vec(&projection)?;
    assert!(matches!(
        game.ingest_projection(pool, &raw, &key.sign(&raw).to_bytes())
            .await,
        Err(Error::UnknownState)
    ));
    publish_watermark(pool, &game, &key, "3").await?;
    assert_eq!(apply(&digest(&raw)).await?, pending);

    projection.projection_epoch = "4".into();
    projection.projection_revision = "1".into();
    let mut mismatched = projection.clone();
    mismatched.closures[0].proof_sha256 = digest(b"other resolution proof");
    let raw = serde_json::to_vec(&mismatched)?;
    assert!(matches!(
        game.ingest_projection(pool, &raw, &key.sign(&raw).to_bytes())
            .await,
        Err(Error::UnknownState)
    ));
    publish_watermark(pool, &game, &key, "4").await?;
    assert_eq!(apply(&digest(&raw)).await?, pending);

    projection.projection_revision = "2".into();
    let raw = serde_json::to_vec(&projection)?;
    assert!(matches!(
        game.ingest_projection(pool, &raw, &key.sign(&raw).to_bytes())
            .await,
        Err(Error::UnknownState)
    ));
    let hash = digest(&raw);
    assert_eq!(
        cli(url, false, actor, termination, Some(&hash)).await?,
        json!({"error": "Disabled"})
    );
    assert_eq!(
        cli(url, true, owner, termination, Some(&hash)).await?,
        json!({"error": "Denied"})
    );
    assert_eq!(apply(&digest(&original)).await?, pending);
    assert_eq!(inspect().await?["quarantine"]["projection_sha256"], hash);
    assert_eq!(
        restarted_worker
            .latest_status(owner)
            .await?
            .ok_or("missing closure")?
            .game,
        GameState::Review
    );
    assert_eq!(
        restarted_worker.run_worker(100).await?,
        WorkerResult::default()
    );

    let restore: Uuid = sqlx::query_scalar(
        "INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation)
         VALUES(uuidv7(),'{}','00000000000000000005') RETURNING restore_event_id",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(apply(&hash).await?, pending);
    sqlx::query(
        "UPDATE character_restore_notices SET acknowledged_at=now() WHERE restore_event_id=$1",
    )
    .bind(restore)
    .execute(pool)
    .await?;
    assert_eq!(
        apply(&hash).await?,
        json!({"termination_id": termination, "status": "released"})
    );
    game.ingest_receipt(pool, &retained, &key.sign(&retained).to_bytes())
        .await?;
    assert!(matches!(
        game.ingest_receipt(pool, &conflict, &key.sign(&conflict).to_bytes())
            .await,
        Err(Error::Conflict)
    ));
    assert_eq!(
        apply(&hash).await?,
        json!({"termination_id": termination, "status": "no_quarantine"})
    );
    assert_eq!(inspect().await?["status"], "no_quarantine");
    assert_eq!(
        restarted_worker.run_worker(100).await?,
        WorkerResult::default()
    );
    let status = restarted_worker
        .latest_status(owner)
        .await?
        .ok_or("missing closure")?;
    assert_eq!(status.platform, platform);
    assert_eq!(status.game, GameState::Confirmed);
    assert_eq!(
        operator_status(pool, &termination.to_string())
            .await?
            .as_ref(),
        Some(&status)
    );
    let (stored, generation): (Vec<u8>, String) = sqlx::query_as(
        "SELECT receipt,recovery_generation FROM plat3_closure_receipts WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(pool)
    .await?;
    assert_eq!((stored, generation.as_str()), (retained, "3"));
    let releases: Vec<Value> = sqlx::query_scalar(
        "SELECT after FROM audit_log WHERE action='account.closure.reconciled' AND target=$1 AND actor=$2"
    ).bind(termination.to_string()).bind(actor).fetch_all(pool).await?;
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0]["recovery_generation"], 5);
    assert_eq!(releases[0]["projection_sha256"], hash);
    if !finalize {
        assert_eq!(
            releases[0]["superseded_disputes"],
            json!([close.operation_id])
        );
    }
    let commands: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM plat3_closure_commands WHERE termination_id=$1 AND command='ResolveAccountClosure'"
    ).bind(termination).fetch_one(pool).await?;
    assert_eq!(commands, 1);
    Ok(())
}

#[tokio::test]
async fn postgres_cli_releases_historical_resolution_only_with_newer_matching_proof() -> TestResult
{
    let _guard = oteryn_db::test_support::global_lock_guard()
        .await?
        .ok_or("PostgreSQL required")?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = oteryn_db::lazy_pool(&url)?;
    for (finalize, locale) in [(false, "pl"), (true, "en")] {
        let schema = format!("closure_reconcile_{}", Uuid::now_v7().simple());
        let separator = if url.contains('?') { '&' } else { '?' };
        let scoped_url = format!("{url}{separator}options=-csearch_path%3D{schema}");
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await?;
        let pool = oteryn_db::lazy_pool(&scoped_url)?;
        let result = async {
            oteryn_db::migrate(&pool).await?;
            historical_resolution(&pool, &scoped_url, finalize, locale).await
        }
        .await;
        pool.close().await;
        sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        result?;
    }
    Ok(())
}
