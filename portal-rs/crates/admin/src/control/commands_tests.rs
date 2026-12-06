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
        exercise_schedules(&pool).await?;
        exercise_drain_authority(&pool).await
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
          jsonb_build_object('mfa_grant',$3::text),native_security_generation FROM accounts WHERE id=$1",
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
        Status::Failed
    );
    assert!(store.results(id, 1).await?.is_empty());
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
        "UPDATE admin_control_requests SET status='accepted',agent_id='worker',
                 delivered_at=issued_at WHERE request_id=$1",
    )
    .bind(timed_out)
    .execute(pool)
    .await?;
    let after_acceptance: Vec<(Uuid, Uuid, String, Value, String)> =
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
    assert_eq!(after_acceptance.len(), 1);
    assert_eq!(after_acceptance[0].0, timed_out);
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
    let service = Commands::new(
        pool.clone(),
        store.clone(),
        Some((std::sync::Arc::new(keys), "scheduled-test".into())),
        true,
    );
    let due = OffsetDateTime::now_utc() + Duration::seconds(8);
    let mut ids = Vec::new();
    for _ in 0..4 {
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
        record_schedule_preview(pool, &store, preview, validity, "10").await?;
        service.advance(approver, id, Action::Approve).await?;
        ids.push(id);
    }
    let [unchanged, changed, cancelled, revoked] = ids.try_into().map_err(|_| Error::Conflict)?;
    service
        .advance(requester, cancelled, Action::Cancel)
        .await?;
    tokio::time::sleep(
        std::time::Duration::try_from(due - OffsetDateTime::now_utc()).unwrap_or_default()
            + std::time::Duration::from_secs(1),
    )
    .await;
    service.tick().await?;
    for (id, revision) in [(unchanged, "10"), (changed, "11"), (revoked, "10")] {
        let recheck: Uuid = sqlx::query_scalar(
            "SELECT recheck_id FROM admin_control_scheduled_commands WHERE intent_id=$1",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        record_schedule_preview(pool, &store, recheck, validity, revision).await?;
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
    pool: &PgPool,
    store: &Store,
    id: Uuid,
    validity: signer::Validity,
    revision: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let agent = store
        .agents()
        .await?
        .into_iter()
        .find(|a| a.agent_id == "worker")
        .ok_or(Error::NotFound)?;
    store.heartbeat("worker", agent.owner_epoch).await?;
    let requests = store
        .claim_channel(
            "worker",
            agent.owner_epoch,
            32,
            ChannelDelivery {
                worlds: &agent.served_worlds,
                nodes: &agent.served_nodes,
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
    let request = store.get(id).await?.ok_or(Error::NotFound)?;
    let receipt = signer::ResultEnvelope {
        request_id: id,
        admin_operation_id: request.admin_operation_id,
        status: signer::Status::Succeeded,
        error: None,
        result: canonical::Json(Value::Null),
        dry_run_preview: Some(canonical::Json(
            json!({"digest":"preview-digest","effects":[]}),
        )),
        game_ledger_id: None,
        audit_event_ids: vec![],
        effective_revision: Some(revision.into()),
        progress: None,
        completed_at: Some(stamp(OffsetDateTime::now_utc())?),
        agent_id: "worker".into(),
        agent_build: "test".into(),
        signature: String::new(),
    };
    assert_eq!(
        post_worker_receipt(pool, store, validity, receipt).await?,
        axum::http::StatusCode::OK
    );
    Ok(())
}

async fn post_worker_receipt(
    pool: &PgPool,
    store: &Store,
    validity: signer::Validity,
    mut receipt: signer::ResultEnvelope,
) -> Result<axum::http::StatusCode, Box<dyn std::error::Error>> {
    use axum::{body::Body, http::Request};
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use ed25519_dalek::{Signer, SigningKey};
    use oteryn_internal_api::guard::{Identity, VerifiedClient};
    use tower::ServiceExt;

    let key = SigningKey::from_bytes(&[9; 32]);
    let identity = Identity::san("urn:test:scheduled-worker")?;
    let app = crate::control_http::router_with_phase2(
        pool.clone(),
        true,
        vec![crate::control_http::AgentBinding {
            agent_id: "worker".into(),
            identity: identity.clone(),
            allowed_worlds: vec!["world-a".into()],
            allowed_nodes: vec!["node-a".into()],
            result_key: Some((key.verifying_key(), validity)),
        }],
        store.phase2().clone(),
    )
    .map_err(|error| format!("{error:?}"))?;
    receipt.signature = URL_SAFE_NO_PAD.encode(
        key.sign(&signer::adm_x1_signing_bytes(&receipt)?)
            .to_bytes(),
    );
    let mut request = Request::post("/internal/v1/admin-control/results")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_string(&receipt)?))?;
    request.extensions_mut().insert(
        crate::control_http::VerifiedAgent::from_verified_certificate_cn(
            "oteryn-admin-agent/worker",
        )
        .map_err(|error| format!("{error:?}"))?,
    );
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(identity));
    Ok(app.oneshot(request).await?.status())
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

async fn exercise_drain_authority(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    use axum::http::StatusCode;
    let requester = staff(pool, 5, true).await?;
    let approver = staff(pool, 6, true).await?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let validity = signer::Validity {
        not_before: now - 60,
        not_after: now + 3600,
    };
    let mut keys = signer::KeyRing::new(true);
    keys.add(signer::AdminKey::new(
        "drain-test".into(),
        ed25519_dalek::SigningKey::from_bytes(&[7; 32]),
        validity,
    )?)?;
    let store = Store::new(pool.clone(), Config { enabled: true })
        .with_phase2_allowlist(Phase2Allowlist::new(vec!["node.drain".into()])?);
    let mut service = Commands::new(
        pool.clone(),
        store.clone(),
        Some((std::sync::Arc::new(keys), "drain-test".into())),
        true,
    )
    .with_console_admission()
    .with_live_agent_requirement();
    let agent = AgentHello {
        agent_id: "worker".into(),
        build: "phase2".into(),
        catalog_digest: vec![1; 32],
        advertised_operations: vec![AdvertisedOperation {
            operation: "node.drain".into(),
            operation_version: 1,
            kind: Kind::Command,
        }],
        served_worlds: vec![],
        served_nodes: vec!["node-a".into()],
        owner_epoch: 2,
    };
    let target = Target {
        node_id: Some("node-a".into()),
        ..Default::default()
    };
    let node_reads = ["node.get", "node.list"];
    let mut hello = agent.clone();
    hello
        .advertised_operations
        .extend(node_reads.map(|operation| AdvertisedOperation {
            operation: operation.into(),
            operation_version: 1,
            kind: Kind::Query,
        }));
    store.register_agent(&hello).await?;
    for operation in node_reads {
        let id = Uuid::now_v7();
        let issued_at = OffsetDateTime::now_utc();
        store
            .enqueue(&NewRequest {
                request_id: id,
                admin_operation_id: id,
                operation: operation.into(),
                operation_version: 1,
                kind: Kind::Query,
                target: target.clone(),
                params: json!({}),
                params_digest: vec![1; 32],
                dry_run: false,
                risk_class: RiskClass::R0,
                actor: requester.account,
                reason: json!({}),
                approvals: vec![],
                issued_at,
                expires_at: issued_at + Duration::seconds(60),
                nonce: id.as_bytes().to_vec(),
                signer_key_id: "phase1-test".into(),
                canonical_envelope: b"{}".to_vec(),
                signature: vec![2; 64],
            })
            .await?;
        let delivered = store
            .claim_channel(
                "worker",
                2,
                1,
                ChannelDelivery {
                    worlds: &[],
                    nodes: &agent.served_nodes,
                    validity,
                },
            )
            .await?;
        assert_eq!(
            delivered.first().map(|request| request.request_id),
            Some(id)
        );
    }
    let binding = crate::control_http::AgentBinding {
        agent_id: agent.agent_id.clone(),
        identity: oteryn_internal_api::guard::Identity::san("urn:test:scheduled-worker")?,
        allowed_worlds: vec![],
        allowed_nodes: agent.served_nodes.clone(),
        result_key: Some((
            ed25519_dalek::SigningKey::from_bytes(&[9; 32]).verifying_key(),
            validity,
        )),
    };
    service.drain_bindings.clear();
    assert!(matches!(
        service
            .preview(requester, "node.drain", target.clone(), "{}")
            .await,
        Err(CommandError::Store(Error::Unavailable))
    ));
    service.drain_bindings.push(binding.clone());

    sqlx::query("DELETE FROM role_permissions WHERE permission='game.node.read' AND role_id IN (SELECT id FROM roles WHERE key='game_operator')")
        .execute(pool).await?;
    assert!(matches!(
        service
            .preview(requester, "node.drain", target.clone(), "{}")
            .await,
        Err(CommandError::Authorization(rbac::Error::Denied))
    ));
    sqlx::query("INSERT INTO role_permissions(role_id,permission) SELECT id,'game.node.read' FROM roles WHERE key='game_operator'")
        .execute(pool).await?;

    let immediate = service
        .preview(requester, "node.drain", target.clone(), "{}")
        .await?;
    service.advance(requester, immediate, reason()).await?;
    assert!(store.get(immediate).await?.is_none());
    assert!(matches!(
        service.advance(requester, immediate, Action::Approve).await,
        Err(CommandError::Store(Error::SelfApproval))
    ));
    service.drain_bindings.clear();
    assert!(matches!(
        service.advance(approver, immediate, Action::Approve).await,
        Err(CommandError::Store(Error::Unavailable))
    ));
    service.drain_bindings.push(binding);
    let (first, retry) = tokio::join!(
        service.advance(approver, immediate, Action::Approve),
        service.advance(approver, immediate, Action::Approve),
    );
    assert_eq!(first?, immediate);
    assert_eq!(retry?, immediate);

    let delivery = ChannelDelivery {
        worlds: &[],
        nodes: &agent.served_nodes,
        validity,
    };
    let mut batch = store.claim_channel("worker", 2, 32, delivery).await?;
    let request = batch.pop().ok_or(Error::NotFound)?;
    assert!(batch.is_empty());
    assert_eq!(request.request_id, immediate);
    assert_eq!(request.risk_class, RiskClass::R2);
    let mut receipt = signer::ResultEnvelope {
        request_id: immediate,
        admin_operation_id: immediate,
        status: signer::Status::Succeeded,
        error: None,
        result: canonical::Json(json!({"unexpected": true})),
        dry_run_preview: None,
        game_ledger_id: None,
        audit_event_ids: vec![],
        effective_revision: None,
        progress: None,
        completed_at: Some(stamp(OffsetDateTime::now_utc())?),
        agent_id: agent.agent_id.clone(),
        agent_build: agent.build.clone(),
        signature: String::new(),
    };
    assert_eq!(
        post_worker_receipt(pool, &store, validity, receipt.clone()).await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        store.get(immediate).await?.ok_or(Error::NotFound)?.status,
        Status::Delivered
    );
    receipt.result = canonical::Json(json!({
        "admission_closed": true, "gameplay_sealed": true, "sessions_remaining": 0
    }));
    for _ in 0..2 {
        assert_eq!(
            post_worker_receipt(pool, &store, validity, receipt.clone()).await?,
            StatusCode::OK
        );
    }
    assert_eq!(store.results(immediate, 32).await?.len(), 1);

    let due = OffsetDateTime::now_utc() + Duration::minutes(1);
    for issue in [
        "commands-status-expired",
        "commands-agent-unavailable",
        "commands-schedule-scope",
    ] {
        store.heartbeat("worker", 2).await?;
        let id = service
            .preview_with_schedule(requester, "node.drain", target.clone(), "{}", Some(due))
            .await?;
        service.advance(requester, id, reason()).await?;
        let intent = service.intent(id).await?;
        let schedule = service.schedule(id).await?.ok_or(Error::NotFound)?;
        let preview = schedule.preview_id.ok_or(Error::NotFound)?;
        record_schedule_preview(pool, &store, preview, validity, "10").await?;
        assert!(service.reviewable_schedule(&intent, &schedule).await?);
        let mut outdated = service.intent(id).await?;
        outdated.created_at -= Duration::minutes(16);
        assert!(!service.reviewable_schedule(&outdated, &schedule).await?);
        service.advance(approver, id, Action::Approve).await?;
        if issue == "commands-schedule-scope" {
            // Model the committed scheduler handoff and revoke only after enqueue.
            let approved = service
                .schedule(id)
                .await?
                .ok_or(Error::NotFound)?
                .approval
                .ok_or(Error::NotFound)?
                .0;
            let mut tx = pool.begin().await?;
            rbac::lock_mutation(&mut tx).await?;
            let intent = service.intent(id).await?;
            let op = service.operation("node.drain")?;
            service
                .dispatch(&mut tx, &intent, op, Some(approved), id)
                .await?;
            sqlx::query(
                "UPDATE admin_control_scheduled_commands SET state='executed' WHERE intent_id=$1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            command_audit(
                &mut tx,
                id,
                requester.account,
                "console.command.schedule_dispatched",
                json!({"agent_id": "worker", "owner_epoch": "2"}),
            )
            .await?;
            tx.commit().await?;
            sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
                .bind(approver.account)
                .execute(pool)
                .await?;
            assert!(
                store
                    .claim_channel(
                        "worker",
                        2,
                        32,
                        ChannelDelivery {
                            worlds: &[],
                            nodes: &agent.served_nodes,
                            validity,
                        }
                    )
                    .await?
                    .is_empty()
            );
            assert_eq!(
                store.get(id).await?.ok_or(Error::NotFound)?.status,
                Status::Cancelled
            );
        } else {
            sqlx::query("UPDATE admin_control_scheduled_commands
                         SET due_at=clock_timestamp(), next_check_at=clock_timestamp() WHERE intent_id=$1")
                .bind(id).execute(pool).await?;
            if issue == "commands-status-expired" {
                sqlx::query(
                    "UPDATE admin_control_command_intents
                             SET requester_evidence=requester_evidence || $2::jsonb WHERE id=$1",
                )
                .bind(id)
                .bind(json!({"step_up_at":"2020-01-01T00:00:00Z"}))
                .execute(pool)
                .await?;
            } else {
                sqlx::query("UPDATE admin_control_agents SET last_seen_at=clock_timestamp()-interval '31 seconds' WHERE agent_id='worker'")
                    .execute(pool).await?;
            }
            service.tick().await?;
            assert!(store.get(id).await?.is_none());
        }
        let stopped = service.schedule(id).await?.ok_or(Error::NotFound)?;
        assert_eq!(stopped.state, "needs-reconfirmation");
        assert_eq!(stopped.issue.as_deref(), Some(issue));
    }
    Ok(())
}

#[tokio::test]
async fn adm2_drain_shared_policy_requires_read_four_eyes_and_trusted_owner()
-> Result<(), Box<dyn std::error::Error>> {
    let op = definitions()
        .find(|op| op.name == "node.drain")
        .ok_or(Error::Disabled)?;
    assert_eq!(op.minimum, signer::RiskClass::R2);
    assert!(requires_approval(op));
    assert!(workflow_permissions(op)?.contains(&Permission::GameNodeRead));
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let store = Store::new(pool.clone(), Config { enabled: true })
        .with_phase2_allowlist(Phase2Allowlist::new(vec!["node.drain".into()])?);
    let mut service = Commands::new(
        pool,
        store,
        Some((
            std::sync::Arc::new(signer::KeyRing::new(true)),
            "test".into(),
        )),
        true,
    );
    service.drain_bindings.clear();
    let now = OffsetDateTime::now_utc();
    let agent = Agent {
        agent_id: "test".into(),
        build: "test".into(),
        catalog_digest: vec![],
        advertised_operations: Json(vec![AdvertisedOperation {
            operation: "node.drain".into(),
            operation_version: 1,
            kind: Kind::Command,
        }]),
        served_worlds: vec![],
        served_nodes: vec!["node-a".into()],
        owner_epoch: 1,
        last_seen_at: now,
        connected: true,
    };
    let reason = |svc: &Commands| svc.disabled_reason(op, std::slice::from_ref(&agent), None);
    assert_eq!(reason(&service), Some("commands-agent-unavailable"));
    let key = ed25519_dalek::SigningKey::from_bytes(&[9; 32]).verifying_key();
    service
        .drain_bindings
        .push(crate::control_http::AgentBinding {
            agent_id: "test".into(),
            identity: oteryn_internal_api::guard::Identity::san("urn:test:drain")?,
            allowed_worlds: vec![],
            allowed_nodes: vec!["node-a".into()],
            result_key: Some((
                key,
                signer::Validity {
                    not_before: 0,
                    not_after: 1,
                },
            )),
        });
    assert_eq!(reason(&service), Some("commands-agent-unavailable"));
    service.drain_bindings[0].result_key = Some((
        key,
        signer::Validity {
            not_before: now.unix_timestamp() - 10,
            not_after: now.unix_timestamp() + 300,
        },
    ));
    assert_eq!(reason(&service), None);
    service.drain_bindings[0].allowed_nodes.clear();
    assert_eq!(reason(&service), Some("commands-agent-unavailable"));
    Ok(())
}
