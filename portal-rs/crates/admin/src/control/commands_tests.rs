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
        Status::Delivered
    );
    assert!(store.results(id, 1).await?.is_empty());
    let corrected = signer::ResultEnvelope {
        result: canonical::Json(
            json!({"restarted_node_ids":["node-a"],"save_receipt":{"save_receipt_id":"save-a","saved_at":"2026-12-06T00:00:00Z"},"state":"open"}),
        ),
        ..invalid
    };
    store
        .record_result(
            &NewResult {
                request_id: id,
                agent_id: corrected.agent_id.clone(),
                status: Status::Succeeded,
                payload: serde_json::to_value(corrected)?,
                error_code: None,
                game_ledger_id: None,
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
        record_schedule_preview(&store, preview, validity, "10").await?;
        assert!(
            service
                .pending(approver.account)
                .await?
                .iter()
                .any(|pending| pending.id == id)
        );
        service.advance(approver, id, Action::Approve).await?;
        ids.push(id);
    }
    let [unchanged, changed, cancelled, revoked, aged] =
        ids.try_into().map_err(|_| Error::Conflict)?;
    sqlx::query(
        "UPDATE admin_control_scheduled_commands
        SET approval = jsonb_set(approval, '{approved_at}', $2)
        WHERE intent_id=$1",
    )
    .bind(aged)
    .bind(json!(OffsetDateTime::now_utc() - Duration::minutes(31)))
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
    let aged_schedule = service.schedule(aged).await?.ok_or(Error::NotFound)?;
    assert_eq!(aged_schedule.state, "needs-reconfirmation");
    assert!(store.get(aged).await?.is_none());
    let aged_recheck: Option<Uuid> = sqlx::query_scalar(
        "SELECT recheck_id FROM admin_control_scheduled_commands WHERE intent_id=$1",
    )
    .bind(aged)
    .fetch_one(pool)
    .await?;
    assert_eq!(aged_recheck, None);
    for (id, revision) in [(unchanged, "10"), (changed, "11"), (revoked, "10")] {
        let recheck: Uuid = sqlx::query_scalar(
            "SELECT recheck_id FROM admin_control_scheduled_commands WHERE intent_id=$1",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        record_schedule_preview(&store, recheck, validity, revision).await?;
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
        effective_revision: Some(revision.to_owned()),
        progress: None,
        completed_at: Some(stamp(OffsetDateTime::now_utc())?),
        agent_id: "worker".into(),
        agent_build: "phase2".into(),
        signature: String::new(),
    };
    store
        .record_result(
            &NewResult {
                request_id: id,
                agent_id: "worker".into(),
                status: Status::Succeeded,
                game_ledger_id: None,
                error_code: None,
                payload: serde_json::to_value(receipt)?,
            },
            1,
        )
        .await?;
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
fn adm2_player_generic_kick_refuses_generation_overflow() -> Result<(), Error> {
    let op = definitions()
        .find(|op| op.name == "player.kick")
        .ok_or(Error::NotFound)?;
    let params = |value: &str| json!({"expected_session_generation":value}).to_string();
    assert!(parse_params(op, &params("18446744073709551615")).is_ok());
    assert!(parse_params(op, &params("18446744073709551616")).is_err());
    assert!(!result_schema::valid_phase2_params(
        op.name,
        &json!({"expected_session_generation":"18446744073709551616"}),
    ));
    Ok(())
}

#[test]
fn adm2_player_generic_moderation_requires_player_read() -> Result<(), Error> {
    for op in definitions().filter(|op| CHARACTER_ACTIONS.contains(&op.name)) {
        assert!(permissions(op)?.contains(&Permission::GamePlayerRead));
    }
    Ok(())
}

#[tokio::test]
async fn adm2_player_browser_sanctions_are_owned_by_support()
-> Result<(), Box<dyn std::error::Error>> {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let sanctions: Vec<_> = definitions()
        .filter(|op| op.name.starts_with("sanction."))
        .collect();
    let store = Store::new(pool.clone(), Config { enabled: true }).with_phase2_allowlist(
        Phase2Allowlist::new(sanctions.iter().map(|op| op.name.to_owned()).collect())?,
    );
    let commands = Commands::new(pool, store, None, true);
    for op in sanctions {
        assert!(
            matches!(commands.operation(op.name), Err(Error::Disabled)),
            "{}",
            op.name
        );
    }
    Ok(())
}

fn scheduled_player_intent(now: OffsetDateTime) -> Result<(Intent, Approval), Error> {
    let requester = Uuid::now_v7();
    Ok((
        Intent {
            id: Uuid::now_v7(),
            requester,
            operation: "player.message".into(),
            target: Json(Target {
                world_id: Some("world-a".into()),
                character_id: Some("character-a".into()),
                ..Default::default()
            }),
            params: json!({"text":"Please contact staff"}),
            created_at: now,
            reason: Some(Json(signer::Reason {
                code: "TEST".into(),
                text: "Test reason".into(),
                ticket_ref: None,
            })),
            requester_evidence: Some(Json(signer::Actor {
                admin_id: requester.to_string(),
                roles: vec![],
                permission: "game.player.moderate".into(),
                mfa_at: stamp(now)?,
                step_up_at: Some(stamp(now)?),
                ip_hash: String::new(),
                session_ref: String::new(),
            })),
            approved_by: None,
            dispatched: None,
            rejected_by: None,
        },
        Approval {
            approval_id: Uuid::now_v7(),
            approver: Uuid::now_v7(),
            approved_at: now,
            preview_digest: vec![0; 32],
            decision: Decision::Approved,
        },
    ))
}

#[test]
fn adm2_player_schedule_rechecks_both_authorization_deadlines() -> Result<(), Error> {
    let now = OffsetDateTime::UNIX_EPOCH + Duration::hours(1);
    let (intent, mut approval) = scheduled_player_intent(now)?;
    assert!(scheduled::schedule_authorized(&intent, &approval, now));
    assert!(!scheduled::schedule_authorized(
        &intent,
        &approval,
        now + Duration::minutes(5)
    ));
    approval.approved_at = now - Duration::minutes(30);
    assert!(!scheduled::schedule_authorized(&intent, &approval, now));
    Ok(())
}

#[test]
fn adm2_player_target_acknowledgement_binds_action_target_and_preview() -> Result<(), Error> {
    let (mut intent, _) = scheduled_player_intent(OffsetDateTime::UNIX_EPOCH)?;
    let preview = Uuid::now_v7();
    let original = intent.acknowledgement(Some(preview))?;
    assert_ne!(original, intent.acknowledgement(Some(Uuid::now_v7()))?);
    intent.target.character_id = Some("character-b".into());
    assert_ne!(original, intent.acknowledgement(Some(preview))?);
    intent.target.character_id = Some("character-a".into());
    intent.operation = "player.kick".into();
    assert_ne!(original, intent.acknowledgement(Some(preview))?);
    Ok(())
}

#[tokio::test]
async fn adm2_player_shared_readiness_denies_an_unbound_owner()
-> Result<(), Box<dyn std::error::Error>> {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let op = definitions()
        .find(|op| op.name == "player.message")
        .ok_or(Error::NotFound)?;
    let store = Store::new(pool.clone(), Config { enabled: true })
        .with_phase2_allowlist(Phase2Allowlist::new(vec![op.name.into()])?);
    let signer = Some((
        std::sync::Arc::new(signer::KeyRing::new(true)),
        "fixture".into(),
    ));
    let commands = Commands::new(pool, store, signer, true);
    let owner = Agent {
        agent_id: Uuid::now_v7().to_string(),
        build: "test".into(),
        catalog_digest: vec![0; 32],
        advertised_operations: Json(vec![AdvertisedOperation {
            operation: op.name.into(),
            operation_version: catalog::PHASE2_VERSION,
            kind: Kind::Command,
        }]),
        served_worlds: vec!["world-a".into()],
        served_nodes: vec![],
        owner_epoch: 1,
        last_seen_at: OffsetDateTime::now_utc(),
        connected: true,
    };
    assert_eq!(
        commands.disabled_reason(op, &[owner], Some(&target())),
        Some("commands-agent-unavailable")
    );
    Ok(())
}
