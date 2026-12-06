use super::*;
use sqlx::postgres::PgPoolOptions;

#[tokio::test]
async fn adm2_commands_default_empty_allowlist_disables_every_command() -> Result<(), sqlx::Error> {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let store = Store::new(pool.clone(), Config { enabled: true });
    let commands = Commands::new(pool, store, None, true);
    assert_eq!(definitions().count(), 16);
    for op in definitions() {
        assert!(matches!(commands.operation(op.name), Err(Error::Disabled)));
    }
    Ok(())
}

#[tokio::test]
async fn adm2_commands_invalid_params_are_refused_before_signing_or_storage()
-> Result<(), Box<dyn std::error::Error>> {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let store = Store::new(pool.clone(), Config { enabled: true })
        .with_phase2_allowlist(Phase2Allowlist::new(vec!["world.restart".into()])?);
    let service = Commands::new(pool, store, None, true);
    for invalid in [
        r#"{"countdown_seconds":"30"}"#,
        r#"{"countdown_seconds":30,"unexpected":true}"#,
        r#"{"countdown_seconds":30,"countdown_seconds":60}"#,
    ] {
        assert!(matches!(
            service
                .preview(
                    CheckContext {
                        account: Uuid::now_v7(),
                        require_staff_mfa: true,
                        mfa_verified: true,
                        session_proof: None,
                    },
                    "world.restart",
                    target(),
                    invalid,
                )
                .await,
            Err(CommandError::Store(Error::InvalidInput)),
        ));
    }
    Ok(())
}

fn target() -> Target {
    Target {
        world_id: Some("world-a".into()),
        ..Default::default()
    }
}

fn reason() -> Action {
    Action::Confirm(signer::Reason {
        code: "MAINTENANCE".into(),
        text: "Scheduled maintenance".into(),
        ticket_ref: None,
    })
}

// Run separately with the repository's test database, never as part of the light checks.
#[tokio::test]
async fn postgres_phase2_staff_command_workflow() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let root = PgPool::connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?).await?;
    let schema = format!("adm2_commands_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?)
        .await?;
    let result = async {
        exercise(&pool).await?;
        exercise_schedules(&pool).await
    }
    .await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}

async fn staff(pool: &PgPool, seed: u8, sudo: bool) -> Result<CheckContext, sqlx::Error> {
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES($1,'test-only','active',clock_timestamp(),'en') RETURNING id",
    )
    .bind(format!("{}@example.invalid", Uuid::now_v7()))
    .fetch_one(pool)
    .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_operator'")
        .bind(account).execute(pool).await?;
    let session_hash = [seed; 32];
    let grant = format!("grant-{seed}");
    let grant_hash: [u8; 32] = Sha256::digest(grant.as_bytes()).into();
    sqlx::query(
        "WITH m AS (INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true) RETURNING generation)
         INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
         SELECT $3,$1,generation,sha256(convert_to('test-only','UTF8')),'grant',clock_timestamp()+interval '1 hour' FROM m",
    ).bind(account).bind([0u8; 32].as_slice()).bind(grant_hash.as_slice()).execute(pool).await?;
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,sudo_until,data,authorization_generation)
         SELECT $2,id,'command-test',repeat('a',64),clock_timestamp()+interval '1 hour',clock_timestamp()+interval '1 hour',
          CASE WHEN $4 THEN clock_timestamp()+interval '14 minutes' END,
          jsonb_strip_nulls(jsonb_build_object('mfa_grant',$3::text,'admin_control_step_up',CASE WHEN $4 THEN
            jsonb_build_object('account',id,'step_up_at',floor(extract(epoch FROM clock_timestamp()))::bigint) END)),native_security_generation FROM accounts WHERE id=$1",
    ).bind(account).bind(session_hash.as_slice()).bind(grant).bind(sudo).execute(pool).await?;
    Ok(CheckContext {
        account,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(rbac::SessionProof {
            session_hash,
            grant_hash,
        }),
    })
}

async fn exercise(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    oteryn_db::migrate(pool).await?;
    let requester = staff(pool, 1, false).await?;
    let approver = staff(pool, 2, true).await?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let mut keys = signer::KeyRing::new(true);
    keys.add(signer::AdminKey::new(
        "commands-test".into(),
        ed25519_dalek::SigningKey::from_bytes(&[7; 32]),
        signer::Validity {
            not_before: now - 60,
            not_after: now + 3600,
        },
    )?)?;
    let store = Store::new(pool.clone(), Config { enabled: true })
        .with_phase2_allowlist(Phase2Allowlist::new(vec!["world.restart".into()])?);
    let service = Commands::new(
        pool.clone(),
        store.clone(),
        Some((std::sync::Arc::new(keys), "commands-test".into())),
        true,
    );
    let alert = definitions()
        .find(|op| op.name == "ops.alerts.ack")
        .ok_or(Error::NotFound)?;
    assert!(matches!(
        validate_target(alert, &Target::default(), &json!({"alert_id":"alert-1"})),
        Err(Error::Disabled)
    ));
    let replay = Commands::new(
        pool.clone(),
        store
            .clone()
            .with_phase2_allowlist(Phase2Allowlist::new(vec!["sanction.mute".into()])?),
        None,
        true,
    );
    sqlx::query("INSERT INTO role_permissions(role_id,permission)
        SELECT id,'game.sanction.write' FROM roles WHERE key='game_operator' ON CONFLICT DO NOTHING")
        .execute(pool).await?;
    let vector: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/sanction.mute-valid.json"
    ))?;
    let mut params = vector["request"]["params"].clone();
    params["operation_id"] = json!(Uuid::now_v7());
    let sanction_target = serde_json::from_value::<Target>(vector["request"]["target"].clone())?;
    let raw = params.to_string();
    let (first, second) = tokio::join!(
        replay.preview(requester, "sanction.mute", sanction_target.clone(), &raw),
        replay.preview(requester, "sanction.mute", sanction_target.clone(), &raw),
    );
    assert_eq!(first?, second?);
    params["reason_code"] = json!(8);
    assert!(matches!(
        replay
            .preview(
                requester,
                "sanction.mute",
                sanction_target,
                &params.to_string()
            )
            .await,
        Err(CommandError::Store(Error::Conflict))
    ));
    let id = service
        .preview(
            requester,
            "world.restart",
            target(),
            r#"{"countdown_seconds":30}"#,
        )
        .await?;

    assert!(matches!(
        service.advance(requester, id, reason()).await,
        Err(CommandError::Sudo)
    ));
    assert!(store.get(id).await?.is_none());
    sqlx::query("UPDATE web_sessions SET sudo_until=clock_timestamp()+interval '14 minutes' WHERE account_id=$1")
        .bind(requester.account).execute(pool).await?;
    assert!(matches!(
        service.advance(requester, id, reason()).await,
        Err(CommandError::Sudo)
    ));
    sqlx::query("UPDATE web_sessions SET data=jsonb_set(data,'{admin_control_step_up}',
        jsonb_build_object('account',account_id,'step_up_at',floor(extract(epoch FROM clock_timestamp()))::bigint))
        WHERE account_id=$1")
        .bind(requester.account).execute(pool).await?;
    assert_eq!(service.advance(requester, id, reason()).await?, id);
    assert!(store.get(id).await?.is_none());
    assert!(matches!(
        service.advance(requester, id, Action::Approve).await,
        Err(CommandError::Store(Error::SelfApproval))
    ));

    let (first, retry) = tokio::join!(
        service.advance(approver, id, Action::Approve),
        service.advance(approver, id, Action::Approve)
    );
    assert_eq!(first?, id);
    assert_eq!(retry?, id);
    let request = store.get(id).await?.ok_or(Error::NotFound)?;
    assert_eq!(request.actor, requester.account);
    assert_eq!(
        request.expires_at - request.issued_at,
        Duration::seconds(60)
    );
    assert_eq!(service.advance(requester, id, reason()).await?, id);
    let counts: (i64, i64, i64, i64, i64) = sqlx::query_as("SELECT
        (SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='console.command.confirmed'),
        (SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='console.command.approved'),
        (SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='admin.control.evidence.attached'),
        (SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='admin.control.phase2.signed'),
        (SELECT count(*) FROM admin_control_requests WHERE admin_operation_id=$1)")
        .bind(id).fetch_one(pool).await?;
    assert_eq!(counts, (1, 1, 1, 1, 1));
    let approval_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM admin_approvals WHERE request_id=$1 AND approver=$2",
    )
    .bind(id)
    .bind(approver.account)
    .fetch_one(pool)
    .await?;
    assert_eq!(approval_count, 1);

    // Enter the delivered state through the same channel selector used in production.
    let agent = AgentHello {
        agent_id: "worker".into(),
        build: "phase2".into(),
        catalog_digest: vec![1; 32],
        advertised_operations: vec![AdvertisedOperation {
            operation: "world.restart".into(),
            operation_version: 1,
            kind: Kind::Command,
        }],
        served_worlds: vec!["world-a".into()],
        served_nodes: vec![],
        owner_epoch: 1,
    };
    store.register_agent(&agent).await?;
    let batch = store
        .claim_channel(
            &agent.agent_id,
            1,
            1,
            ChannelDelivery {
                worlds: &agent.served_worlds,
                nodes: &[],
                validity: signer::Validity {
                    not_before: now - 60,
                    not_after: now + 3600,
                },
            },
        )
        .await?;
    assert_eq!(batch.len(), 1);
    let delivered = &batch[0];
    let invalid = signer::ResultEnvelope {
        request_id: id,
        admin_operation_id: id,
        status: signer::Status::Succeeded,
        error: None,
        result: canonical::Json(json!({"unknown":true})),
        dry_run_preview: None,
        game_ledger_id: None,
        audit_event_ids: vec![],
        effective_revision: None,
        progress: None,
        completed_at: Some(stamp(OffsetDateTime::now_utc())?),
        agent_id: agent.agent_id,
        agent_build: agent.build,
        signature: String::new(),
    };
    let mut tx = pool.begin().await?;
    assert!(refuse_invalid_result(&mut tx, delivered, &invalid, OffsetDateTime::now_utc()).await?);
    tx.commit().await?;
    assert_eq!(
        store.get(id).await?.ok_or(Error::NotFound)?.status,
        Status::Delivered
    );
    assert!(store.results(id, 1).await?.is_empty());
    let mut corrected = invalid;
    corrected.result = canonical::Json(json!({
        "restarted_node_ids": ["node-a"],
        "save_receipt": {"save_receipt_id":"save-1","saved_at":stamp(OffsetDateTime::now_utc())?},
        "state": "open"
    }));
    corrected.game_ledger_id = Some(Uuid::now_v7().to_string());
    store
        .record_result(
            &NewResult {
                request_id: id,
                agent_id: corrected.agent_id.clone(),
                status: Status::Succeeded,
                game_ledger_id: corrected.game_ledger_id.clone(),
                error_code: None,
                payload: serde_json::to_value(corrected)?,
            },
            1,
        )
        .await?;
    assert_eq!(
        store.get(id).await?.ok_or(Error::NotFound)?.status,
        Status::Succeeded
    );
    let timed_out = service
        .preview(
            requester,
            "world.restart",
            target(),
            r#"{"countdown_seconds":30}"#,
        )
        .await?;
    service.advance(requester, timed_out, reason()).await?;
    service
        .advance(approver, timed_out, Action::Approve)
        .await?;
    sqlx::query(
        "UPDATE admin_control_requests SET issued_at=clock_timestamp()-interval '61 seconds',
        expires_at=clock_timestamp()-interval '1 second' WHERE request_id=$1",
    )
    .bind(timed_out)
    .execute(pool)
    .await?;
    let history: Vec<(Uuid, Uuid, String, Value, String)> =
        sqlx::query_as(include_str!("../console/command_history.sql"))
            .bind(requester.account)
            .bind(vec!["world.restart"])
            .bind("world.restart")
            .bind(Some(requester.account))
            .bind("world-a")
            .bind("timed-out")
            .bind(None::<Uuid>)
            .fetch_all(pool)
            .await?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].0, timed_out);
    assert_eq!(history[0].4, "timed-out");
    sqlx::query(
        "UPDATE admin_control_requests SET status='in_progress', agent_id='worker',
        delivered_at=issued_at WHERE request_id=$1",
    )
    .bind(timed_out)
    .execute(pool)
    .await?;
    let history: Vec<(Uuid, Uuid, String, Value, String)> =
        sqlx::query_as(include_str!("../console/command_history.sql"))
            .bind(requester.account)
            .bind(vec!["world.restart"])
            .bind("world.restart")
            .bind(Some(requester.account))
            .bind("world-a")
            .bind("timed-out")
            .bind(None::<Uuid>)
            .fetch_all(pool)
            .await?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].0, timed_out);
    assert_eq!(history[0].4, "timed-out");
    // Replaying the confirmation uses the initial request identity and does
    // not extend its lifetime or claim a new effect.
    assert_eq!(
        service.advance(requester, timed_out, reason()).await?,
        timed_out
    );
    assert!(
        store
            .get(timed_out)
            .await?
            .ok_or(Error::NotFound)?
            .expires_at
            < OffsetDateTime::now_utc()
    );
    Ok(())
}

async fn exercise_schedules(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let requester = staff(pool, 3, true).await?;
    let approver = staff(pool, 4, true).await?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let validity = signer::Validity {
        not_before: now - 60,
        not_after: now + 3600,
    };
    let mut keys = signer::KeyRing::new(true);
    keys.add(signer::AdminKey::new(
        "scheduled-test".into(),
        ed25519_dalek::SigningKey::from_bytes(&[7; 32]),
        validity,
    )?)?;
    let store = Store::new(pool.clone(), Config { enabled: true })
        .with_phase2_allowlist(Phase2Allowlist::new(vec!["world.restart".into()])?);
    use crate::control_http::{AgentBinding, router_with_phase2};
    use oteryn_internal_api::guard::Identity;

    let transport = router_with_phase2(
        pool.clone(),
        true,
        vec![AgentBinding {
            agent_id: "worker".into(),
            identity: Identity::san("urn:test:worker")?,
            allowed_worlds: vec!["world-a".into()],
            allowed_nodes: vec![],
            result_key: Some((
                ed25519_dalek::SigningKey::from_bytes(&[9; 32]).verifying_key(),
                validity,
            )),
        }],
        Phase2Allowlist::new(vec!["world.restart".into()])?,
    )?;
    let service = Commands::new(
        pool.clone(),
        store.clone(),
        Some((std::sync::Arc::new(keys), "scheduled-test".into())),
        true,
    );
    let due = OffsetDateTime::now_utc() + Duration::seconds(8);
    let mut ids = Vec::new();
    for _ in 0..5 {
        let id = service
            .preview_with_schedule(
                requester,
                "world.restart",
                target(),
                r#"{"countdown_seconds":30}"#,
                Some(due),
            )
            .await?;
        service.advance(requester, id, reason()).await?;
        let preview = service
            .schedule(id)
            .await?
            .and_then(|s| s.preview_id)
            .ok_or(Error::NotFound)?;
        record_schedule_preview(&transport, &store, preview, validity, "10").await?;
        assert!(
            service
                .pending(approver.account)
                .await?
                .iter()
                .any(|intent| intent.id == id)
        );
        let intent = service.intent(id).await?;
        let op = service.operation("world.restart")?;
        assert!(service.reviewable(&intent, op, approver.account).await?);
        assert!(!service.reviewable(&intent, op, requester.account).await?);
        service.advance(approver, id, Action::Approve).await?;
        ids.push(id);
    }
    let [unchanged, changed, cancelled, revoked, expired] =
        ids.try_into().map_err(|_| Error::Conflict)?;
    sqlx::query(
        "UPDATE admin_control_scheduled_commands
        SET authorization_expires_at=clock_timestamp() WHERE intent_id=$1",
    )
    .bind(expired)
    .execute(pool)
    .await?;
    service
        .advance(requester, cancelled, Action::Cancel)
        .await?;
    tokio::time::sleep(
        std::time::Duration::try_from(due - OffsetDateTime::now_utc()).unwrap_or_default()
            + std::time::Duration::from_secs(1),
    )
    .await;
    service.tick().await?;
    let expired = service.schedule(expired).await?.ok_or(Error::NotFound)?;
    assert_eq!(expired.state, "needs-reconfirmation");
    assert_eq!(
        expired.issue.as_deref(),
        Some("commands-schedule-authority-expired")
    );
    for (id, revision) in [(unchanged, "10"), (changed, "11"), (revoked, "10")] {
        let recheck: Uuid = sqlx::query_scalar(
            "SELECT recheck_id FROM admin_control_scheduled_commands WHERE intent_id=$1",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        record_schedule_preview(&transport, &store, recheck, validity, revision).await?;
    }
    // Process the unchanged and changed previews before revoking the approver.
    // Park the fourth schedule through this tick without changing its approved due time.
    sqlx::query("UPDATE admin_control_scheduled_commands SET next_check_at=clock_timestamp()+interval '1 hour' WHERE intent_id=$1")
        .bind(revoked).execute(pool).await?;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    service.tick().await?;
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(approver.account)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE admin_control_scheduled_commands SET next_check_at=clock_timestamp() WHERE intent_id=$1")
        .bind(revoked).execute(pool).await?;
    service.tick().await?;
    assert_eq!(
        service
            .schedule(unchanged)
            .await?
            .ok_or(Error::NotFound)?
            .state,
        "executed"
    );
    let request = store.get(unchanged).await?.ok_or(Error::NotFound)?;
    assert!(!request.dry_run);
    assert_eq!(request.params["preview_digest"], "preview-digest");
    for (id, state, issue) in [
        (
            changed,
            "needs-reconfirmation",
            Some("commands-schedule-changed"),
        ),
        (
            revoked,
            "needs-reconfirmation",
            Some("commands-schedule-scope"),
        ),
        (cancelled, "cancelled", None),
    ] {
        let schedule = service.schedule(id).await?.ok_or(Error::NotFound)?;
        assert_eq!(schedule.state, state);
        assert_eq!(schedule.issue.as_deref(), issue);
        assert!(store.get(id).await?.is_none());
    }
    let deliveries = store
        .claim_channel(
            "worker",
            1,
            32,
            ChannelDelivery {
                worlds: &["world-a".into()],
                nodes: &[],
                validity,
            },
        )
        .await?;
    assert!(
        !deliveries
            .iter()
            .any(|request| request.request_id == unchanged)
    );
    assert_eq!(
        store.get(unchanged).await?.ok_or(Error::NotFound)?.status,
        Status::Cancelled
    );
    assert_eq!(
        service
            .schedule(unchanged)
            .await?
            .ok_or(Error::NotFound)?
            .issue
            .as_deref(),
        Some("commands-schedule-scope")
    );
    let cancelled_recheck: Option<Uuid> = sqlx::query_scalar(
        "SELECT recheck_id FROM admin_control_scheduled_commands WHERE intent_id=$1",
    )
    .bind(cancelled)
    .fetch_one(pool)
    .await?;
    assert!(cancelled_recheck.is_none());
    Ok(())
}

async fn record_schedule_preview(
    transport: &axum::Router,
    store: &Store,
    id: Uuid,
    validity: signer::Validity,
    revision: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    store.heartbeat("worker", 1).await?;
    let requests = store
        .claim_channel(
            "worker",
            1,
            32,
            ChannelDelivery {
                worlds: &["world-a".into()],
                nodes: &[],
                validity,
            },
        )
        .await?;
    if let Some(request) = requests.iter().find(|r| r.request_id == id) {
        assert!(request.dry_run);
    } else {
        let request = store.get(id).await?.ok_or(Error::NotFound)?;
        assert!(request.dry_run && request.status == Status::Delivered);
    }
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use ed25519_dalek::Signer;
    use oteryn_internal_api::guard::{Identity, VerifiedClient};
    use tower::ServiceExt;

    let mut receipt = signer::ResultEnvelope {
        request_id: id,
        admin_operation_id: id,
        status: signer::Status::Succeeded,
        error: None,
        result: canonical::Json(Value::Null),
        dry_run_preview: Some(canonical::Json(json!({
            "digest": "preview-digest", "effects": []
        }))),
        game_ledger_id: None,
        audit_event_ids: vec![],
        effective_revision: Some(revision.into()),
        progress: None,
        completed_at: Some(stamp(OffsetDateTime::now_utc())?),
        agent_id: "worker".into(),
        agent_build: "phase2".into(),
        signature: String::new(),
    };
    receipt.signature = URL_SAFE_NO_PAD.encode(
        ed25519_dalek::SigningKey::from_bytes(&[9; 32])
            .sign(&signer::adm_x1_signing_bytes(&receipt)?)
            .to_bytes(),
    );
    let request = Request::post("/internal/v1/admin-control/results")
        .header("content-type", "application/json")
        .extension(
            crate::control_http::VerifiedAgent::from_verified_certificate_cn(
                "oteryn-admin-agent/worker",
            )
            .map_err(|_| Error::InvalidInput)?,
        )
        .extension(VerifiedClient::from_verified_tls13_http11(Identity::san(
            "urn:test:worker",
        )?))
        .body(Body::from(serde_json::to_vec(&receipt)?))?;
    let response = transport.clone().oneshot(request).await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}

#[test]
fn adm2_ops_inbox_requires_a_distinct_viewer_and_live_undecided_confirmation() -> Result<(), Error>
{
    let now = OffsetDateTime::now_utc();
    let requester = Uuid::now_v7();
    let reviewer = Uuid::now_v7();
    let mut intent = Intent {
        id: Uuid::now_v7(),
        requester,
        operation: "world.restart".into(),
        target: Json(Target {
            world_id: Some("world-a".into()),
            ..Target::default()
        }),
        params: json!({}),
        created_at: now,
        reason: Some(Json(signer::Reason {
            code: "MAINTENANCE".into(),
            text: "Restart".into(),
            ticket_ref: None,
        })),
        requester_evidence: Some(Json(signer::Actor {
            admin_id: requester.to_string(),
            roles: vec![],
            permission: "game.world.restart".into(),
            mfa_at: stamp(now)?,
            step_up_at: Some(stamp(now)?),
            ip_hash: String::new(),
            session_ref: String::new(),
        })),
        approved_by: None,
        dispatched: None,
        rejected_by: None,
    };
    let risk = signer::RiskClass::R3;
    assert!(intent.pending_for(reviewer, risk, now));
    assert!(!intent.pending_for(requester, risk, now));
    assert!(!intent.pending_for(reviewer, signer::RiskClass::R2, now));
    assert!(!intent.pending_for(reviewer, risk, now + Duration::minutes(5)));
    assert!(matches!(
        intent.replayed(requester, risk, &Action::Approve),
        Err(Error::SelfApproval)
    ));
    assert!(matches!(
        intent.replayed(requester, risk, &Action::Reject),
        Err(Error::SelfApproval)
    ));

    intent.rejected_by = Some(reviewer);
    assert!(!intent.pending_for(reviewer, risk, now));
    assert!(intent.replayed(reviewer, risk, &Action::Reject)?);
    assert!(matches!(
        intent.replayed(reviewer, risk, &Action::Approve),
        Err(Error::Conflict)
    ));
    intent.rejected_by = None;
    intent.dispatched = Some(intent.id);
    assert!(!intent.pending_for(reviewer, risk, now));
    intent.dispatched = None;
    intent.reason = None;
    assert!(!intent.pending_for(reviewer, risk, now));
    Ok(())
}

#[test]
fn adm2_shared_command_admission_uses_read_prerequisites_and_kick_range() -> Result<(), Error> {
    for (name, scope) in [
        ("player.kick", Permission::GamePlayerRead),
        ("player.message", Permission::GamePlayerRead),
        ("player.teleport", Permission::GamePlayerRead),
        ("node.drain", Permission::GameNodeRead),
        ("world.state.set", Permission::GameWorldRead),
    ] {
        let op = definitions()
            .find(|op| op.name == name)
            .ok_or(Error::NotFound)?;
        assert!(required_permissions(op)?.contains(&scope));
    }
    let kick = definitions()
        .find(|op| op.name == "player.kick")
        .ok_or(Error::NotFound)?;
    assert!(
        parse_params(
            kick,
            r#"{"expected_session_generation":"18446744073709551615"}"#
        )
        .is_ok()
    );
    assert!(matches!(
        parse_params(
            kick,
            r#"{"expected_session_generation":"18446744073709551616"}"#
        ),
        Err(Error::InvalidInput)
    ));
    Ok(())
}

#[test]
fn adm2_sanction_admission_preserves_mute_vectors_and_platform_account_ban_boundary()
-> Result<(), Box<dyn std::error::Error>> {
    for raw in [
        include_str!("fixtures/admin-control-v1/vectors/phase-2/sanction.mute-valid.json"),
        include_str!("fixtures/admin-control-v1/vectors/phase-2/sanction.unmute-valid.json"),
    ] {
        let vector: Value = serde_json::from_str(raw)?;
        let request = &vector["request"];
        let name = request["operation"].as_str().ok_or(Error::InvalidInput)?;
        let op = definitions()
            .find(|op| op.name == name)
            .ok_or(Error::NotFound)?;
        let params = parse_params(op, &request["params"].to_string())?;
        let target = serde_json::from_value(request["target"].clone())?;
        validate_target(op, &target, &params)?;
        validate_reason(&serde_json::from_value(request["reason"].clone())?)?;
        let mut invalid = params;
        invalid["prior_decision_revision"] = invalid["decision_revision"].clone();
        assert!(matches!(
            parse_params(op, &invalid.to_string()),
            Err(Error::InvalidInput)
        ));
    }
    let vector: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/sanction.revoke-valid.json"
    ))?;
    let op = definitions()
        .find(|op| op.name == "sanction.revoke")
        .ok_or(Error::NotFound)?;
    assert!(matches!(
        parse_params(op, &vector["request"]["params"].to_string()),
        Err(Error::Disabled)
    ));
    Ok(())
}

#[test]
fn adm2_command_totp_proof_requires_matching_account_and_freshness() {
    let account = Uuid::now_v7();
    let at = OffsetDateTime::UNIX_EPOCH + Duration::days(10);
    let step = controls::StepUp {
        account,
        step_up_at: at.unix_timestamp(),
    };
    assert_eq!(
        current_totp_step(step, account, at + Duration::seconds(299)),
        Some(at)
    );
    assert_eq!(
        current_totp_step(step, account, at + Duration::seconds(300)),
        None
    );
    assert_eq!(current_totp_step(step, Uuid::now_v7(), at), None);
    assert_eq!(
        current_totp_step(step, account, at - Duration::seconds(1)),
        None
    );
}

#[test]
fn adm2_command_binding_requires_current_key_and_permitted_registration()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::control_http::AgentBinding;
    use oteryn_internal_api::guard::Identity;
    let mut agent = Agent {
        agent_id: "worker".into(),
        build: "test".into(),
        catalog_digest: vec![1; 32],
        advertised_operations: Json(vec![]),
        served_worlds: vec!["world-a".into()],
        served_nodes: vec![],
        owner_epoch: 1,
        last_seen_at: OffsetDateTime::UNIX_EPOCH,
        connected: true,
    };
    let binding = AgentBinding {
        agent_id: agent.agent_id.clone(),
        identity: Identity::san("urn:test:worker")?,
        allowed_worlds: vec!["world-a".into()],
        allowed_nodes: vec![],
        result_key: Some((
            ed25519_dalek::SigningKey::from_bytes(&[9; 32]).verifying_key(),
            signer::Validity {
                not_before: 10,
                not_after: 20,
            },
        )),
    };
    let bindings = [binding];
    assert!(!binding_is_live(&[], &agent, 15));
    assert!(binding_is_live(&bindings, &agent, 15));
    assert!(!binding_is_live(&bindings, &agent, 20));
    agent.served_worlds.push("world-b".into());
    assert!(!binding_is_live(&bindings, &agent, 15));
    Ok(())
}

#[test]
fn adm2_command_acknowledgement_binds_intent_target_and_preview() -> Result<(), Error> {
    let mut intent = Intent {
        id: Uuid::now_v7(),
        requester: Uuid::now_v7(),
        operation: "world.restart".into(),
        target: Json(target()),
        params: json!({"countdown_seconds":30}),
        created_at: OffsetDateTime::UNIX_EPOCH,
        reason: None,
        requester_evidence: None,
        approved_by: None,
        dispatched: None,
        rejected_by: None,
    };
    let preview = Uuid::now_v7();
    let review_ack = intent.acknowledgement(Some(preview), true)?;
    assert_ne!(
        review_ack,
        intent.acknowledgement(Some(Uuid::now_v7()), true)?
    );
    assert_ne!(review_ack, intent.acknowledgement(Some(preview), false)?);
    intent.target.0.world_id = Some("world-b".into());
    assert_ne!(review_ack, intent.acknowledgement(Some(preview), true)?);
    intent.target = Json(target());
    intent.id = Uuid::now_v7();
    assert_ne!(review_ack, intent.acknowledgement(Some(preview), true)?);
    Ok(())
}
