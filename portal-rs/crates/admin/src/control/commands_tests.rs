use super::*;
use sqlx::postgres::PgPoolOptions;

#[path = "staff_commands_tests.rs"]
mod staff_commands;

#[tokio::test]
async fn adm2_commands_default_empty_allowlist_disables_every_command() -> Result<(), sqlx::Error> {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let store = Store::new(pool.clone(), Config { enabled: true });
    let commands = Commands::new(pool, store, None, true);
    assert_eq!(definitions().count(), 16);
    for op in definitions() {
        assert!(matches!(
            commands.clone().with_console_admission().operation(op.name),
            Err(Error::Disabled)
        ));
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

#[test]
fn adm2_command_shared_admission_matches_read_scope_and_wire_contract()
-> Result<(), Box<dyn std::error::Error>> {
    let definition = |name| {
        definitions()
            .find(|op| op.name == name)
            .ok_or(Error::NotFound)
    };
    for (name, read) in [
        ("player.kick", Permission::GamePlayerRead),
        ("player.message", Permission::GamePlayerRead),
        ("player.teleport", Permission::GamePlayerRead),
        ("node.drain", Permission::GameNodeRead),
        ("world.state.set", Permission::GameWorldRead),
    ] {
        assert!(
            required_permissions(definition(name)?)?.contains(&read),
            "{name}"
        );
    }
    let kick = definition("player.kick")?;
    assert!(
        parse_params(
            kick,
            r#"{"expected_session_generation":"18446744073709551615"}"#
        )
        .is_ok()
    );
    assert!(
        parse_params(
            kick,
            r#"{"expected_session_generation":"18446744073709551616"}"#
        )
        .is_err()
    );
    for (name, fixture) in [
        (
            "sanction.mute",
            include_str!("fixtures/admin-control-v1/vectors/phase-2/sanction.mute-valid.json"),
        ),
        (
            "sanction.unmute",
            include_str!("fixtures/admin-control-v1/vectors/phase-2/sanction.unmute-valid.json"),
        ),
    ] {
        let vector: Value = serde_json::from_str(fixture)?;
        let request = &vector["request"];
        let params = parse_params(definition(name)?, &request["params"].to_string())?;
        let target: Target = serde_json::from_value(request["target"].clone())?;
        validate_target(definition(name)?, &target, &params)?;
        validate_reason(
            definition(name)?,
            &serde_json::from_value(request["reason"].clone())?,
            &params,
        )?;
    }
    let revoke = definition("sanction.revoke")?;
    let mut routed = target();
    routed.account_ref = Some(Uuid::now_v7().to_string());
    assert!(validate_target(revoke, &routed, &json!({"profile":"ban_account"})).is_err());

    let ack = definition("ops.alerts.ack")?;
    let result = json!({"alert_id":"alert-1","acknowledged_at":"2026-12-06T00:00:00Z"});
    assert!(result_schema::valid_operation_result(
        ack.name,
        1,
        &json!({"alert_id":"alert-1"}),
        &result
    ));
    assert!(!result_schema::valid_operation_result(
        ack.name,
        1,
        &json!({"alert_id":"alert-2"}),
        &result
    ));
    let mut result = json!({
        "query_id":"top_wealth",
        "filters":{"query_id":"top_wealth","from":"2026-12-05T00:00:00Z",
                   "to":"2026-12-06T00:00:00Z","grain":"day","params":{"limit":10}},
        "context":{"world_id":"world-a","world_age_days":10,"ruleset_revision":"1","content_revision":"1"},
        "watermark":"2026-12-06T00:00:00Z","metric_revision":"1","rows":[],
        "completeness":"PROVEN_COMPLETE_FOR_DECLARED_DURABLE_SCOPE"
    });
    let params = result["filters"].clone();
    assert!(result_schema::valid_operation_result(
        "analytics.query",
        1,
        &params,
        &result
    ));
    result["filters"]["params"]["limit"] = json!(20);
    assert!(!result_schema::valid_operation_result(
        "analytics.query",
        1,
        &params,
        &result
    ));
    Ok(())
}

#[tokio::test]
async fn adm2_command_generic_state_cannot_supply_its_own_revision()
-> Result<(), Box<dyn std::error::Error>> {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let store = Store::new(pool.clone(), Config { enabled: true })
        .with_phase2_allowlist(Phase2Allowlist::new(vec!["world.state.set".into()])?);
    let commands = Commands::new(pool, store, None, true).with_console_admission();
    let context = CheckContext {
        account: Uuid::now_v7(),
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    for params in [
        r#"{"state":"open"}"#,
        r#"{"state":"open","expected_revision":"browser"}"#,
    ] {
        assert!(matches!(
            commands
                .preview(context, "world.state.set", target(), params)
                .await,
            Err(CommandError::Store(Error::InvalidInput))
        ));
    }
    Ok(())
}

#[test]
fn adm2_command_owner_is_fenced_by_overlap_outside_the_target() -> Result<(), Error> {
    let op = definitions()
        .find(|op| op.name == "world.restart")
        .ok_or(Error::NotFound)?;
    let old_owner = Agent {
        agent_id: "old-owner".into(),
        build: "fixture".into(),
        catalog_digest: vec![],
        advertised_operations: Json(vec![AdvertisedOperation {
            operation: op.name.into(),
            operation_version: catalog::PHASE2_VERSION,
            kind: Kind::Command,
        }]),
        served_worlds: vec!["world-a".into(), "world-b".into()],
        served_nodes: vec![],
        owner_epoch: 1,
        last_seen_at: OffsetDateTime::now_utc(),
        connected: true,
    };
    let new_owner = Agent {
        agent_id: "new-owner".into(),
        served_worlds: vec!["world-b".into()],
        owner_epoch: 2,
        ..old_owner.clone()
    };
    assert!(Commands::owner_available(
        op,
        std::slice::from_ref(&old_owner),
        Some(&target()),
        None
    ));
    assert!(!Commands::owner_available(
        op,
        &[old_owner, new_owner],
        Some(&target()),
        None
    ));
    Ok(())
}

#[test]
fn adm2_command_owner_requires_current_result_key() -> Result<(), Box<dyn std::error::Error>> {
    let op = definitions()
        .find(|op| op.name == "world.restart")
        .ok_or(Error::NotFound)?;
    let now = OffsetDateTime::now_utc();
    let agent = Agent {
        agent_id: "worker".into(),
        build: "fixture".into(),
        catalog_digest: vec![],
        advertised_operations: Json(vec![AdvertisedOperation {
            operation: op.name.into(),
            operation_version: 1,
            kind: Kind::Command,
        }]),
        served_worlds: vec!["world-a".into()],
        served_nodes: vec![],
        owner_epoch: 1,
        last_seen_at: now,
        connected: true,
    };
    let key = ed25519_dalek::SigningKey::from_bytes(&[42; 32]).verifying_key();
    let now = now.unix_timestamp();
    let mut binding = crate::control_http::AgentBinding {
        agent_id: agent.agent_id.clone(),
        identity: oteryn_internal_api::guard::Identity::san("spiffe://fixture/agent")?,
        allowed_worlds: agent.served_worlds.clone(),
        allowed_nodes: vec![],
        result_key: None,
    };
    let agents = [agent];
    assert!(!Commands::owner_available(
        op,
        &agents,
        Some(&target()),
        Some(&[])
    ));
    assert!(!Commands::owner_available(
        op,
        &agents,
        Some(&target()),
        Some(std::slice::from_ref(&binding))
    ));
    binding.result_key = Some((
        key,
        signer::Validity {
            not_before: now - 60,
            not_after: now,
        },
    ));
    assert!(!Commands::owner_available(
        op,
        &agents,
        Some(&target()),
        Some(std::slice::from_ref(&binding))
    ));
    binding.result_key = Some((
        key,
        signer::Validity {
            not_before: now - 60,
            not_after: now + 60,
        },
    ));
    assert!(Commands::owner_available(
        op,
        &agents,
        Some(&target()),
        Some(std::slice::from_ref(&binding))
    ));
    binding.allowed_worlds.clear();
    assert!(!Commands::owner_available(
        op,
        &agents,
        Some(&target()),
        Some(&[binding])
    ));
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
        exercise_adm2_migration_replay(&pool).await?;
        adm3_alert_ack_duplicate_preview_reuses_the_intent(&pool).await?;
        postgres_command_operation_key_replays_preview(&pool).await?;
        exercise_schedules(&pool).await?;
        exercise_drain_authority(&pool).await
    }
    .await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    result
}

async fn exercise_adm2_migration_replay(pool: &PgPool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let before: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM admin_control_command_intents),
                (SELECT count(*) FROM admin_integrity_rule_versions),
                (SELECT count(*) FROM role_permissions)",
    )
    .fetch_one(&mut *tx)
    .await?;
    for migration in [
        include_str!("../../../../migrations/20261207210000_adm2_command_approvals.sql"),
        include_str!("../../../../migrations/20261207210010_adm2_scheduled_commands.sql"),
        include_str!("../../../../migrations/20261207210020_adm2_integrity_cases.sql"),
        include_str!("../../../../migrations/20261207210030_adm2_integrity_rules.sql"),
    ] {
        sqlx::raw_sql(migration).execute(&mut *tx).await?;
    }
    let after: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM admin_control_command_intents),
                (SELECT count(*) FROM admin_integrity_rule_versions),
                (SELECT count(*) FROM role_permissions)",
    )
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(before, after);
    tx.commit().await
}

pub(in crate::control) async fn staff(
    pool: &PgPool,
    seed: u8,
    sudo: bool,
) -> Result<CheckContext, sqlx::Error> {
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

pub(in crate::control) async fn record_test_totp(
    pool: &PgPool,
    context: CheckContext,
) -> Result<(), CommandError> {
    let proof = context.session_proof.ok_or(CommandError::Denied)?;
    let mut tx = pool.begin().await?;
    audit::append(
        &mut tx,
        audit::Entry {
            context: audit::AuditContext {
                actor: Some(context.account),
                request_id: Uuid::now_v7(),
            },
            action: "console.command.totp_verified",
            target: &session_ref(&proof.session_hash),
            before: Value::Null,
            after: Value::Null,
        },
    )
    .await
    .map_err(Error::from)?;
    tx.commit().await?;
    Ok(())
}

async fn advance_test(
    service: &Commands,
    context: CheckContext,
    id: Uuid,
    action: Action,
) -> Result<Uuid, CommandError> {
    let intent = service.intent(id).await?;
    let review = match &action {
        Action::Confirm(_) => Review {
            target: Some(intent.confirmation_target()),
            digest: Some(intent.confirmation_digest()?),
            ..Review::default()
        },
        Action::Approve | Action::Execute | Action::Reject => {
            let schedule = service.schedule(id).await?;
            let digest = service
                .approval_preview(&intent, schedule.as_ref())
                .await?
                .map(|(_, digest)| digest);
            Review {
                target: None,
                digest,
                ..Review::default()
            }
        }
        Action::Cancel => Review::default(),
    };
    service.advance(context, id, action, review).await
}

async fn exercise(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    oteryn_db::migrate(pool).await?;
    let requester = staff(pool, 1, false).await?;
    let approver = staff(pool, 2, true).await?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let mut keys = signer::KeyRing::new(true);
    keys.add(signer::AdminKey::new(
        "platform-admin-signer-1".into(),
        ed25519_dalek::SigningKey::from_bytes(&[7; 32]),
        signer::Validity {
            not_before: now - 60,
            not_after: now + 3600,
        },
    )?)?;
    let store = Store::new(pool.clone(), Config { enabled: true }).with_phase2_allowlist(
        Phase2Allowlist::new(vec![
            "world.restart".into(),
            "player.kick".into(),
            "node.drain".into(),
            "sanction.ban.character".into(),
        ])?,
    );
    let service = Commands::new(
        pool.clone(),
        store.clone(),
        Some((std::sync::Arc::new(keys), "platform-admin-signer-1".into())),
        true,
    );
    let agent = AgentHello {
        agent_id: "agent-a".into(),
        build: "phase2".into(),
        catalog_digest: vec![1; 32],
        advertised_operations: ["world.restart", "sanction.ban.character"]
            .into_iter()
            .map(|name| AdvertisedOperation {
                operation: name.into(),
                operation_version: 1,
                kind: Kind::Command,
            })
            .collect(),
        served_worlds: vec!["world-a".into()],
        served_nodes: vec![],
        owner_epoch: 1,
    };
    store.register_agent(&agent).await?;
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

    let digest = service.intent(id).await?.confirmation_digest()?;
    assert!(matches!(
        service
            .advance(
                requester,
                id,
                reason(),
                Review {
                    target: Some("different-world".into()),
                    digest: Some(digest),
                    ..Review::default()
                }
            )
            .await,
        Err(CommandError::Store(Error::Conflict))
    ));
    assert!(matches!(
        advance_test(&service, requester, id, reason()).await,
        Err(CommandError::Sudo)
    ));
    assert!(store.get(id).await?.is_none());
    sqlx::query("UPDATE web_sessions SET sudo_until=clock_timestamp()+interval '14 minutes' WHERE account_id=$1")
        .bind(requester.account).execute(pool).await?;
    assert!(matches!(
        advance_test(&service, requester, id, reason()).await,
        Err(CommandError::Sudo)
    ));
    record_test_totp(pool, requester).await?;
    record_test_totp(pool, approver).await?;
    assert_eq!(advance_test(&service, requester, id, reason()).await?, id);
    assert!(matches!(
        service
            .advance(
                approver,
                id,
                Action::Approve,
                Review {
                    binding: Some("other-intent".into()),
                    ..Review::default()
                }
            )
            .await,
        Err(CommandError::Store(Error::Conflict))
    ));
    assert!(store.get(id).await?.is_none());
    assert!(matches!(
        advance_test(&service, requester, id, Action::Approve).await,
        Err(CommandError::Store(Error::SelfApproval))
    ));

    assert!(matches!(
        advance_test(&service, approver, id, Action::Approve).await,
        Err(CommandError::Store(Error::Unavailable))
    ));
    let preview = service
        .initial_preview_id(id, None)
        .await?
        .ok_or(Error::NotFound)?;
    record_schedule_preview(
        pool,
        &store,
        preview,
        signer::Validity {
            not_before: now - 60,
            not_after: now + 3600,
        },
        "10",
    )
    .await?;
    let (first, retry) = tokio::join!(
        advance_test(&service, approver, id, Action::Approve),
        advance_test(&service, approver, id, Action::Approve)
    );
    assert_eq!(first?, id);
    assert_eq!(retry?, id);
    let request = store.get(id).await?.ok_or(Error::NotFound)?;
    assert_eq!(request.actor, requester.account);
    assert_eq!(
        request.expires_at - request.issued_at,
        Duration::seconds(60)
    );
    assert_eq!(advance_test(&service, requester, id, reason()).await?, id);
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
    assert_eq!(batch[0].request_id, id);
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
    let now = OffsetDateTime::now_utc();
    let mut future = invalid.clone();
    future.completed_at = Some(stamp(now + Duration::minutes(10))?);
    assert!(
        !refuse_invalid_result(
            &mut tx,
            delivered,
            &future,
            &serde_json::to_value(&future)?,
            now,
        )
        .await?
    );
    assert!(
        refuse_invalid_result(
            &mut tx,
            delivered,
            &invalid,
            &serde_json::to_value(&invalid)?,
            now,
        )
        .await?
    );
    assert!(
        refuse_invalid_result(
            &mut tx,
            delivered,
            &invalid,
            &serde_json::to_value(&invalid)?,
            now,
        )
        .await?
    );
    tx.commit().await?;
    assert_eq!(
        store.get(id).await?.ok_or(Error::NotFound)?.status,
        Status::Delivered
    );
    assert!(store.results(id, 1).await?.is_empty());
    let refusals: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log
        WHERE request_id=$1 AND action='console.command.result_refused'",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    assert_eq!(refusals, 1);
    let mut corrected = serde_json::to_value(&invalid)?;
    corrected["result"] = json!({
        "restarted_node_ids": [],
        "save_receipt": {"save_receipt_id": "save-restart", "saved_at": stamp(now)?},
        "state": "open",
    });
    let corrected = crate::control_http::tests::sign_envelope(corrected);
    let app = result_router(pool, &store)?;
    assert_eq!(
        crate::control_http::tests::post(app.clone(), "results", corrected, true)
            .await
            .status(),
        axum::http::StatusCode::OK
    );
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
    advance_test(&service, requester, timed_out, reason()).await?;
    let preview = service
        .initial_preview_id(timed_out, None)
        .await?
        .ok_or(Error::NotFound)?;
    record_schedule_preview(
        pool,
        &store,
        preview,
        signer::Validity {
            not_before: now.unix_timestamp() - 60,
            not_after: now.unix_timestamp() + 3600,
        },
        "10",
    )
    .await?;
    advance_test(&service, approver, timed_out, Action::Approve).await?;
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
            .bind(catalog::RENAME)
            .fetch_all(pool)
            .await?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].0, timed_out);
    assert_eq!(history[0].4, "timed-out");
    sqlx::query("UPDATE admin_control_requests SET status='in_progress' WHERE request_id=$1")
        .bind(timed_out)
        .execute(pool)
        .await?;
    let state: Option<String> = sqlx::query_as::<_, (Uuid, Uuid, String, Value, String)>(
        include_str!("../console/command_history.sql"),
    )
    .bind(requester.account)
    .bind(vec!["world.restart"])
    .bind("")
    .bind(None::<Uuid>)
    .bind("")
    .bind("timed-out")
    .bind(None::<Uuid>)
    .bind(catalog::RENAME)
    .fetch_all(pool)
    .await?
    .into_iter()
    .find(|row| row.0 == timed_out)
    .map(|row| row.4);
    assert_eq!(state.as_deref(), Some("timed-out"));
    sqlx::query(
        "UPDATE admin_control_requests SET status='accepted',agent_id='agent-a',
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
            .bind(catalog::RENAME)
            .fetch_all(pool)
            .await?;
    assert_eq!(after_acceptance.len(), 1);
    assert_eq!(after_acceptance[0].0, timed_out);
    for status in ["queued", "accepted", "in_progress"] {
        sqlx::query(
            "UPDATE admin_control_requests SET status=$2,
               agent_id=CASE WHEN $2='queued' THEN NULL ELSE 'agent-a' END,
               delivered_at=CASE WHEN $2='queued' THEN NULL ELSE issued_at END
             WHERE request_id=$1",
        )
        .bind(timed_out)
        .bind(status)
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
                .bind(catalog::RENAME)
                .fetch_all(pool)
                .await?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].0, timed_out);
        assert_eq!(history[0].4, "timed-out");
    }
    // Replaying the confirmation uses the initial request identity and does
    // not extend its lifetime or claim a new effect.
    assert_eq!(
        advance_test(&service, requester, timed_out, reason()).await?,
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
    exercise_command_views(pool, &service, requester).await?;
    exercise_sanction_replay(pool, &service).await?;
    Ok(())
}

async fn exercise_command_views(
    pool: &PgPool,
    service: &Commands,
    operator: CheckContext,
) -> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::Body,
        http::{Request as HttpRequest, StatusCode},
    };
    use tower::ServiceExt;

    let paths = ["/admin/console/capabilities", "/console/commands/history"];
    let routes = crate::console::command_view_test_routes(
        service.clone().with_agent_bindings(vec![test_binding()?]),
    );
    for path in paths {
        for _ in 0..2 {
            let mut request = HttpRequest::get(path).body(Body::empty())?;
            request.extensions_mut().insert(operator);
            assert_eq!(
                routes.clone().oneshot(request).await?.status(),
                StatusCode::OK,
                "{path}"
            );
        }
    }
    for action in [
        "console.capabilities.viewed",
        "console.command.history_viewed",
    ] {
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE actor=$1 AND action=$2")
                .bind(operator.account)
                .bind(action)
                .fetch_one(pool)
                .await?;
        assert_eq!(count, 2, "{action}");
    }

    let restricted = staff(pool, 9, true).await?;
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES ('core_limited') RETURNING id")
            .fetch_one(pool)
            .await?;
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission)
                 SELECT $1,unnest(ARRAY['admin.access','game.player.moderate','game.node.ops'])",
    )
    .bind(role)
    .execute(pool)
    .await?;
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(restricted.account)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(restricted.account)
        .bind(role)
        .execute(pool)
        .await?;
    let mut request = HttpRequest::get(paths[0]).body(Body::empty())?;
    request.extensions_mut().insert(restricted);
    assert_eq!(
        routes.oneshot(request).await?.status(),
        StatusCode::FORBIDDEN
    );
    for (operation, target, params) in [
        (
            "player.kick",
            Target {
                character_id: Some("char-a".into()),
                ..target()
            },
            r#"{"expected_session_generation":"1"}"#,
        ),
        (
            "node.drain",
            Target {
                world_id: Some("world-a".into()),
                node_id: Some("node-a".into()),
                ..Target::default()
            },
            r#"{}"#,
        ),
    ] {
        assert!(
            matches!(
                service.preview(restricted, operation, target, params).await,
                Err(CommandError::Authorization(rbac::Error::Denied))
            ),
            "{operation}"
        );
    }
    Ok(())
}

async fn exercise_sanction_replay(
    pool: &PgPool,
    service: &Commands,
) -> Result<(), Box<dyn std::error::Error>> {
    let requester = staff(pool, 7, true).await?;
    let reviewer = staff(pool, 8, true).await?;
    for actor in [requester, reviewer] {
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'")
            .bind(actor.account).execute(pool).await?;
        record_test_totp(pool, actor).await?;
    }
    let target = Target {
        character_id: Some(Uuid::now_v7().to_string()),
        ..target()
    };
    let op = "sanction.ban.character";
    let params = json!({
        "operation_id": Uuid::now_v7(),
        "sanction_stream_id": Uuid::now_v7(),
        "decision_revision": 1,
        "effective_at_ms": 1793880000000_i64,
        "expires_at_ms": 1793883600000_i64,
    });
    let raw = params.to_string();
    let id = service.preview(requester, op, target.clone(), &raw).await?;
    assert_eq!(
        service.preview(requester, op, target.clone(), &raw).await?,
        id
    );
    assert!(matches!(
        service.preview(reviewer, op, target.clone(), &raw).await,
        Err(CommandError::Store(Error::Conflict))
    ));
    advance_test(service, requester, id, reason()).await?;
    let preview = service
        .initial_preview_id(id, None)
        .await?
        .ok_or(Error::NotFound)?;
    record_schedule_preview(
        pool,
        &service.store,
        preview,
        crate::control_http::tests::result_key().1,
        "10",
    )
    .await?;
    advance_test(service, reviewer, id, Action::Approve).await?;
    assert_eq!(
        service.preview(requester, op, target.clone(), &raw).await?,
        id
    );
    let request = service.store.get(id).await?.ok_or(Error::NotFound)?;
    assert_eq!(json!(request.admin_operation_id), params["operation_id"]);
    let mut changed = params.clone();
    changed["decision_revision"] = json!(2);
    assert!(matches!(
        service
            .preview(requester, op, target, &changed.to_string())
            .await,
        Err(CommandError::Store(Error::Conflict))
    ));
    Ok(())
}

#[tokio::test]
async fn pg_schedule_admission_and_operation_identity() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = crate::control::tests::Database::open()
        .await
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let requester = staff(pool, 10, true).await?;
    let store = Store::new(pool.clone(), Config { enabled: true })
        .with_phase2_allowlist(Phase2Allowlist::new(vec!["world.restart".into()])?);
    let service = Commands::new(pool.clone(), store, None, true);
    let op = service.operation("world.restart")?;
    let params = json!({"operation_id":Uuid::now_v7(),"countdown_seconds":30});
    let mut tx = pool.begin().await?;
    let due = OffsetDateTime::now_utc() + Duration::minutes(1);
    let id = service
        .preview_in(&mut tx, requester, op, &target(), &params, Some(due))
        .await?;
    assert_eq!(
        service
            .preview_in(&mut tx, requester, op, &target(), &params, Some(due))
            .await?,
        id
    );
    let changed = service
        .preview_in(
            &mut tx,
            requester,
            op,
            &target(),
            &params,
            Some(due + Duration::seconds(1)),
        )
        .await;
    let late = service
        .preview_in(
            &mut tx,
            requester,
            op,
            &target(),
            &json!({"countdown_seconds":30}),
            Some(due + Duration::minutes(5)),
        )
        .await;
    tx.rollback().await?;
    db.close().await;
    assert_eq!(
        [
            matches!(changed, Err(CommandError::Store(Error::Conflict))),
            matches!(late, Err(CommandError::Store(Error::InvalidInput)))
        ],
        [true, true]
    );
    Ok(())
}

async fn postgres_command_operation_key_replays_preview(
    pool: &PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let requester = staff(pool, 10, true).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_support'")
        .bind(requester.account).execute(pool).await?;
    let store = Store::new(pool.clone(), Config { enabled: true })
        .with_phase2_allowlist(Phase2Allowlist::new(vec!["sanction.mute".into()])?);
    let service = Commands::new(pool.clone(), store, None, true);
    let fixture: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/sanction.mute-valid.json"
    ))?;
    let target: Target = serde_json::from_value(fixture["request"]["target"].clone())?;
    let raw = fixture["request"]["params"].to_string();
    let first = service
        .preview(requester, "sanction.mute", target.clone(), &raw)
        .await?;
    assert_eq!(
        service
            .preview(requester, "sanction.mute", target.clone(), &raw)
            .await?,
        first
    );
    let mut changed = fixture["request"]["params"].clone();
    changed["reason_code"] = json!(8);
    assert!(matches!(
        service
            .preview(requester, "sanction.mute", target, &changed.to_string())
            .await,
        Err(CommandError::Store(Error::Conflict))
    ));
    Ok(())
}

async fn exercise_schedules(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let requester = staff(pool, 3, true).await?;
    let approver = staff(pool, 4, true).await?;
    record_test_totp(pool, requester).await?;
    record_test_totp(pool, approver).await?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let validity = signer::Validity {
        not_before: now - 60,
        not_after: now + 3600,
    };
    let mut keys = signer::KeyRing::new(true);
    keys.add(signer::AdminKey::new(
        "platform-admin-signer-2".into(),
        ed25519_dalek::SigningKey::from_bytes(&[7; 32]),
        validity,
    )?)?;
    let store = Store::new(pool.clone(), Config { enabled: true })
        .with_phase2_allowlist(Phase2Allowlist::new(vec!["world.restart".into()])?);
    let service = Commands::new(
        pool.clone(),
        store.clone(),
        Some((std::sync::Arc::new(keys), "platform-admin-signer-2".into())),
        true,
    )
    .with_agent_bindings(vec![test_binding()?]);
    store
        .register_agent(&AgentHello {
            agent_id: "other-world-agent".into(),
            build: "phase2".into(),
            catalog_digest: vec![1; 32],
            advertised_operations: vec![AdvertisedOperation {
                operation: "world.restart".into(),
                operation_version: 1,
                kind: Kind::Command,
            }],
            served_worlds: vec!["world-b".into()],
            served_nodes: vec![],
            owner_epoch: 1,
        })
        .await?;
    let due = OffsetDateTime::now_utc() + Duration::seconds(8);
    let mut ids = Vec::new();
    for _ in 0..9 {
        let id = service
            .preview_with_schedule(
                requester,
                "world.restart",
                target(),
                r#"{"countdown_seconds":30}"#,
                Some(due),
            )
            .await?;
        advance_test(&service, requester, id, reason()).await?;
        let preview = service
            .schedule(id)
            .await?
            .and_then(|s| s.preview_id)
            .ok_or(Error::NotFound)?;
        record_schedule_preview(pool, &store, preview, validity, "10").await?;
        assert!(
            service
                .pending(approver.account, &["world.restart"])
                .await?
                .iter()
                .any(|intent| intent.id == id)
        );
        let intent = service.intent(id).await?;
        let op = service.operation("world.restart")?;
        assert!(service.reviewable(&intent, op, approver.account).await?);
        assert!(!service.reviewable(&intent, op, requester.account).await?);
        assert!(matches!(
            service
                .advance(approver, id, Action::Approve, Review::default())
                .await,
            Err(CommandError::Store(Error::Conflict))
        ));
        advance_test(&service, approver, id, Action::Approve).await?;
        ids.push(id);
    }
    let [
        unchanged,
        changed,
        cancelled,
        revoked,
        expired,
        disconnected,
        stale,
        aged,
        old_approval,
    ] = ids.try_into().map_err(|_| Error::Conflict)?;
    sqlx::query("UPDATE admin_control_scheduled_commands SET approval_expires_at=clock_timestamp()-interval '1 second' WHERE intent_id=$1")
        .bind(expired).execute(pool).await?;
    sqlx::query("UPDATE admin_control_scheduled_commands SET next_check_at=clock_timestamp()+interval '1 hour' WHERE intent_id=$1")
        .bind(disconnected).execute(pool).await?;
    let old_step = stamp(OffsetDateTime::now_utc() - Duration::minutes(5))?;
    sqlx::query("UPDATE admin_control_command_intents
        SET requester_evidence=jsonb_set(requester_evidence,'{step_up_at}',to_jsonb($2::text)) WHERE id=$1")
        .bind(stale).bind(old_step).execute(pool).await?;
    advance_test(&service, requester, cancelled, Action::Cancel).await?;
    sqlx::query(
        "UPDATE admin_control_scheduled_commands SET
        approval=jsonb_set(approval,'{approved_at}',to_jsonb($2::text))
        WHERE intent_id=$1",
    )
    .bind(old_approval)
    .bind(stamp(OffsetDateTime::now_utc() - Duration::minutes(5))?)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE admin_control_scheduled_commands
         SET approval=jsonb_set(approval,'{approved_at}',to_jsonb($2::text)) WHERE intent_id=$1",
    )
    .bind(aged)
    .bind(stamp(OffsetDateTime::now_utc() - Duration::minutes(31))?)
    .execute(pool)
    .await?;
    tokio::time::sleep(
        std::time::Duration::try_from(due - OffsetDateTime::now_utc()).unwrap_or_default()
            + std::time::Duration::from_secs(1),
    )
    .await;
    poll_during_scheduler_tick(pool, &service, unchanged).await?;
    let expired_schedule = service.schedule(expired).await?.ok_or(Error::NotFound)?;
    assert_eq!(expired_schedule.state, "needs-reconfirmation");
    assert_eq!(
        expired_schedule.issue.as_deref(),
        Some("commands-schedule-authorization-expired")
    );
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
    assert!(store.get(old_approval).await?.is_none());
    let expired_recheck: Option<Uuid> = sqlx::query_scalar(
        "SELECT recheck_id FROM admin_control_scheduled_commands WHERE intent_id=$1",
    )
    .bind(old_approval)
    .fetch_one(pool)
    .await?;
    assert!(expired_recheck.is_none());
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
    sqlx::query("UPDATE admin_control_agents SET last_seen_at=clock_timestamp()-interval '31 seconds' WHERE agent_id='agent-a'")
        .execute(pool).await?;
    sqlx::query("UPDATE admin_control_scheduled_commands SET next_check_at=clock_timestamp() WHERE intent_id=$1")
        .bind(disconnected).execute(pool).await?;
    service.tick().await?;
    store.heartbeat("agent-a", 1).await?;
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
    let delivered = store
        .claim_channel(
            "other-world-agent",
            1,
            32,
            ChannelDelivery {
                worlds: &["world-b".into()],
                nodes: &[],
                validity,
            },
        )
        .await?;
    assert!(!delivered.iter().any(|row| row.request_id == unchanged));
    assert_eq!(
        store.get(unchanged).await?.ok_or(Error::NotFound)?.status,
        Status::Queued
    );
    assert_eq!(request.params["preview_digest"], "preview-digest");
    let after_revocation = store
        .claim_channel(
            "other-world-agent",
            1,
            32,
            ChannelDelivery {
                worlds: &["world-b".into()],
                nodes: &[],
                validity,
            },
        )
        .await?;
    assert!(
        !after_revocation
            .iter()
            .any(|request| request.request_id == unchanged)
    );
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
        (
            expired,
            "needs-reconfirmation",
            Some("commands-schedule-authorization-expired"),
        ),
        (
            disconnected,
            "needs-reconfirmation",
            Some("commands-agent-unavailable"),
        ),
        (cancelled, "cancelled", None),
        (
            stale,
            "needs-reconfirmation",
            Some("commands-schedule-authorization-expired"),
        ),
    ] {
        let schedule = service.schedule(id).await?.ok_or(Error::NotFound)?;
        assert_eq!(schedule.state, state);
        assert_eq!(schedule.issue.as_deref(), issue);
        assert!(store.get(id).await?.is_none());
    }
    // The unchanged schedule was already queued when the reviewer lost their grant.
    let claimed = store
        .claim_channel(
            "agent-a",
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
        !claimed
            .iter()
            .any(|request| request.request_id == unchanged)
    );
    let blocked = service.schedule(unchanged).await?.ok_or(Error::NotFound)?;
    assert_eq!(blocked.issue.as_deref(), Some("commands-schedule-scope"));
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
    let stale_recheck: Option<Uuid> = sqlx::query_scalar(
        "SELECT recheck_id FROM admin_control_scheduled_commands WHERE intent_id=$1",
    )
    .bind(stale)
    .fetch_one(pool)
    .await?;
    assert!(stale_recheck.is_none());
    Ok(())
}

async fn poll_during_scheduler_tick(
    pool: &PgPool,
    service: &Commands,
    first_due: Uuid,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::control_http::{router_with_dispatch, tests::*};

    sqlx::query("INSERT INTO admin_control_admission(environment, admission_generation, draining, activation_confirmed)
        VALUES ('staging', 7, false, true)").execute(pool).await?;
    sqlx::query(
        "INSERT INTO admin_control_route_owners(environment,route,agent_id,owner_epoch)
        VALUES ('staging','global','agent-a',1)",
    )
    .execute(pool)
    .await?;
    let mut registry = registry_fixture();
    registry[0]["epochs"] = json!([1]);
    let app = router_with_dispatch(
        pool.clone(),
        true,
        vec![test_binding()?],
        service.store.phase2().clone(),
        Some(std::sync::Arc::new(
            crate::control::dispatch::Registry::parse(&registry.to_string())
                .map_err(|error| format!("{error:?}"))?,
        )),
    )
    .map_err(|error| format!("{error:?}"))?;
    let offer = Some(("oteryn-admin-dispatch", DISPATCH_V1));
    let mut hello = game_hello(1, json!([{"operation":"world.restart","version":1}]));
    hello["build_revision"] = json!("phase2");
    let response = post_dispatch(app.clone(), "hello", hello, true, offer).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert_eq!(response.headers()["oteryn-admin-dispatch"], DISPATCH_V1);

    sqlx::query("UPDATE admin_control_scheduled_commands SET next_check_at=due_at-interval '1 second' WHERE intent_id=$1")
        .bind(first_due).execute(pool).await?;
    // Pause the scheduler at the intent row while it holds ownership and RBAC.
    let mut gate = pool.begin().await?;
    sqlx::query("SELECT id FROM admin_control_command_intents WHERE id=$1 FOR UPDATE")
        .bind(first_due)
        .execute(&mut *gate)
        .await?;
    let gate_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    let (tick, poll) = tokio::join!(service.tick(), async move {
        let scheduler_pid = wait_for_blocked_backend(&mut gate, gate_pid).await?;
        let owns: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE pid=$1 AND locktype='advisory' AND granted AND mode='ShareLock' AND objid=(hashtextextended('admin-control-ownership',0) & 4294967295)::oid)")
            .bind(scheduler_pid).fetch_one(&mut *gate).await?;
        assert!(
            owns,
            "scheduler must acquire shared ownership before locking the intent"
        );
        let (response, release) = tokio::join!(
            post_dispatch(app, "channel", game_poll(1, 0), true, offer),
            async move {
                // The channel must reach its RBAC wait while the tick still holds RBAC.
                wait_for_blocked_backend(&mut gate, scheduler_pid).await?;
                gate.commit().await?;
                Ok::<(), Box<dyn std::error::Error>>(())
            },
        );
        release?;
        Ok::<_, Box<dyn std::error::Error>>(response)
    });
    tick?;
    let poll = poll?;
    assert_eq!(poll.status(), axum::http::StatusCode::OK);
    assert_eq!(poll.headers()["oteryn-admin-dispatch"], DISPATCH_V1);
    let schedule = service.schedule(first_due).await?.ok_or(Error::NotFound)?;
    assert_eq!(
        schedule.issue, None,
        "scheduler failed to dispatch its recheck"
    );
    // The subsequent cases exercise the revision-zero channel. Reopen it at
    // a new generation so the negotiated race above still uses a real fence.
    sqlx::query(
        "UPDATE admin_control_admission SET admission_generation=8,activation_confirmed=false
                 WHERE environment='staging'",
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn wait_for_blocked_backend(
    connection: &mut sqlx::PgConnection,
    blocker: i32,
) -> Result<i32, Box<dyn std::error::Error>> {
    Ok(tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if let Some(pid) = sqlx::query_scalar(
                "SELECT DISTINCT pid FROM pg_locks WHERE NOT granted AND $1=ANY(pg_blocking_pids(pid))",
            )
            .bind(blocker)
            .fetch_optional(&mut *connection)
            .await?
            {
                return Ok::<_, sqlx::Error>(pid);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await??)
}

fn test_binding()
-> Result<crate::control_http::AgentBinding, oteryn_internal_api::guard::ConfigError> {
    Ok(crate::control_http::AgentBinding {
        agent_id: "agent-a".into(),
        identity: oteryn_internal_api::guard::Identity::san("urn:test:agent-a")?,
        allowed_worlds: vec!["world-a".into()],
        allowed_nodes: vec![],
        result_key: Some(crate::control_http::tests::result_key()),
    })
}

fn result_router(
    pool: &PgPool,
    store: &Store,
) -> Result<axum::Router, oteryn_internal_api::guard::ConfigError> {
    crate::control_http::router_with_phase2(
        pool.clone(),
        true,
        vec![test_binding()?],
        store.phase2().clone(),
    )
}

async fn record_schedule_preview(
    pool: &PgPool,
    store: &Store,
    id: Uuid,
    validity: signer::Validity,
    revision: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let request = store.get(id).await?.ok_or(Error::NotFound)?;
    let agent_id = if request.operation == "node.drain" {
        "worker"
    } else {
        "agent-a"
    };
    let agent = store
        .agents()
        .await?
        .into_iter()
        .find(|agent| agent.agent_id == agent_id)
        .ok_or(Error::NotFound)?;
    store.heartbeat(agent_id, agent.owner_epoch).await?;
    let requests = store
        .claim_channel(
            agent_id,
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
    let receipt = crate::control_http::tests::sign_envelope(json!({
        "request_id": id,
        "admin_operation_id": request.admin_operation_id,
        "status": "succeeded",
        "error": null,
        "result": null,
        "dry_run_preview": {"digest": "preview-digest", "effects": []},
        "game_ledger_id": null,
        "audit_event_ids": [],
        "effective_revision": revision,
        "progress": null,
        "completed_at": stamp(OffsetDateTime::now_utc())?,
        "agent_id": agent_id,
        "agent_build": "phase2",
        "signature": "",
    }));
    let status = if agent_id == "worker" {
        post_worker_receipt(pool, store, validity, serde_json::from_value(receipt)?).await?
    } else {
        let app = result_router(pool, store)?;
        crate::control_http::tests::post(app, "results", receipt, true)
            .await
            .status()
    };
    assert_eq!(status, axum::http::StatusCode::OK);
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
            allowed_worlds: vec!["world-drain".into()],
            allowed_nodes: vec![],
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
        cancelled: false,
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

#[tokio::test]
async fn adm2_commands_route_requires_read_scope_and_world_revision_wizard()
-> Result<(), Box<dyn std::error::Error>> {
    for (operation, prerequisite) in [
        ("player.kick", Permission::GamePlayerRead),
        ("player.message", Permission::GamePlayerRead),
        ("player.teleport", Permission::GamePlayerRead),
        ("node.drain", Permission::GameNodeRead),
        ("world.state.set", Permission::GameWorldRead),
    ] {
        let op = definitions()
            .find(|op| op.name == operation)
            .ok_or(Error::NotFound)?;
        assert!(
            required_permissions(op)?.contains(&prerequisite),
            "{operation}"
        );
    }
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let store = Store::new(pool.clone(), Config { enabled: true })
        .with_phase2_allowlist(Phase2Allowlist::new(vec!["world.state.set".into()])?);
    let service = Commands::new(pool, store, None, true);
    for params in [
        r#"{"state":"maintenance"}"#,
        r#"{"state":"maintenance","expected_revision":"forged"}"#,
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
                    "world.state.set",
                    target(),
                    params
                )
                .await,
            Err(CommandError::Store(Error::Disabled)),
        ));
    }
    Ok(())
}

#[test]
fn adm2_commands_wire_target_and_semantics() -> Result<(), Box<dyn std::error::Error>> {
    for fixture in [
        include_str!("fixtures/admin-control-v1/vectors/phase-2/sanction.mute-valid.json"),
        include_str!("fixtures/admin-control-v1/vectors/phase-2/sanction.unmute-valid.json"),
        include_str!("fixtures/admin-control-v1/vectors/phase-2/ops.alerts.ack-valid.json"),
        include_str!("fixtures/admin-control-v1/vectors/phase-2/player.kick-valid.json"),
    ] {
        let vector: Value = serde_json::from_str(fixture)?;
        let wire: signer::RequestEnvelope = serde_json::from_value(vector["request"].clone())?;
        let op = definitions()
            .find(|op| op.name == wire.operation)
            .ok_or(Error::NotFound)?;
        let params = parse_params(op, &wire.params.0.to_string())?;
        let target = serde_json::from_value(vector["request"]["target"].clone())?;
        validate_target(op, &target, &params)?;
        validate_reason(op, &wire.reason.ok_or(Error::InvalidInput)?, &params)?;
    }
    let kick = definitions()
        .find(|op| op.name == "player.kick")
        .ok_or(Error::NotFound)?;
    assert!(matches!(
        parse_params(
            kick,
            r#"{"expected_session_generation":"18446744073709551616"}"#
        ),
        Err(Error::InvalidInput)
    ));
    let vector: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/sanction.revoke-valid.json"
    ))?;
    let revoke = definitions()
        .find(|op| op.name == "sanction.revoke")
        .ok_or(Error::NotFound)?;
    assert!(matches!(
        parse_params(revoke, &vector["request"]["params"].to_string()),
        Err(Error::Disabled)
    ));
    let mut params = vector["request"]["params"].clone();
    params["profile"] = json!("ban_character");
    assert!(parse_params(revoke, &params.to_string()).is_ok());
    params["decision_revision"] = params["prior_decision_revision"].clone();
    assert!(matches!(
        parse_params(revoke, &params.to_string()),
        Err(Error::InvalidInput)
    ));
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
        validate_reason(
            op,
            &serde_json::from_value(request["reason"].clone())?,
            &params,
        )?;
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
        cancelled: false,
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

async fn exercise_drain_authority(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    use axum::http::StatusCode;
    let requester = staff(pool, 5, true).await?;
    let approver = staff(pool, 6, true).await?;
    record_test_totp(pool, requester).await?;
    record_test_totp(pool, approver).await?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let validity = signer::Validity {
        not_before: now - 60,
        not_after: now + 3600,
    };
    let mut keys = signer::KeyRing::new(true);
    let key_id = "platform-admin-signer-3";
    keys.add(signer::AdminKey::new(
        key_id.into(),
        ed25519_dalek::SigningKey::from_bytes(&[7; 32]),
        validity,
    )?)?;
    let store = Store::new(pool.clone(), Config { enabled: true })
        .with_phase2_allowlist(Phase2Allowlist::new(vec!["node.drain".into()])?);
    let mut service = Commands::new(
        pool.clone(),
        store.clone(),
        Some((std::sync::Arc::new(keys), key_id.into())),
        true,
    );
    let agent = AgentHello {
        agent_id: "worker".into(),
        build: "phase2".into(),
        catalog_digest: vec![1; 32],
        advertised_operations: vec![AdvertisedOperation {
            operation: "node.drain".into(),
            operation_version: 1,
            kind: Kind::Command,
        }],
        // No fixed node list: the agent serves the live nodes of its World.
        served_worlds: vec!["world-drain".into()],
        served_nodes: vec![],
        owner_epoch: 2,
    };
    let target = Target {
        world_id: Some("world-drain".into()),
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
                    worlds: &agent.served_worlds,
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
        allowed_worlds: agent.served_worlds.clone(),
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

    // A drain closes the World, so a target without it, or of another World, is refused.
    for (world, node) in [
        (None, Some("node-a")),
        (Some("world-drain"), None),
        (Some("world-a"), Some("node-a")),
    ] {
        let target = Target {
            world_id: world.map(Into::into),
            node_id: node.map(Into::into),
            ..Target::default()
        };
        assert!(
            service
                .preview(requester, "node.drain", target, "{}")
                .await
                .is_err(),
            "{world:?} {node:?}"
        );
    }

    let immediate = service
        .preview(requester, "node.drain", target.clone(), "{}")
        .await?;
    advance_test(&service, requester, immediate, reason()).await?;
    assert!(store.get(immediate).await?.is_none());
    assert!(matches!(
        advance_test(&service, requester, immediate, Action::Approve).await,
        Err(CommandError::Store(Error::SelfApproval))
    ));
    service.drain_bindings.clear();
    assert!(matches!(
        advance_test(&service, approver, immediate, Action::Approve).await,
        Err(CommandError::Store(Error::Unavailable))
    ));
    service.drain_bindings.push(binding);
    let preview = service
        .initial_preview_id(immediate, None)
        .await?
        .ok_or(Error::NotFound)?;
    record_schedule_preview(pool, &store, preview, validity, "10").await?;
    let (first, retry) = tokio::join!(
        advance_test(&service, approver, immediate, Action::Approve),
        advance_test(&service, approver, immediate, Action::Approve),
    );
    assert_eq!(first?, immediate);
    assert_eq!(retry?, immediate);

    let delivery = ChannelDelivery {
        worlds: &agent.served_worlds,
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
        "commands-schedule-authorization-expired",
        "commands-agent-unavailable",
        "commands-schedule-scope",
    ] {
        store.heartbeat("worker", 2).await?;
        let id = service
            .preview_with_schedule(requester, "node.drain", target.clone(), "{}", Some(due))
            .await?;
        advance_test(&service, requester, id, reason()).await?;
        let intent = service.intent(id).await?;
        let schedule = service.schedule(id).await?.ok_or(Error::NotFound)?;
        let preview = schedule.preview_id.ok_or(Error::NotFound)?;
        record_schedule_preview(pool, &store, preview, validity, "10").await?;
        assert!(service.reviewable_schedule(&intent, &schedule).await?);
        let mut outdated = service.intent(id).await?;
        outdated.created_at -= Duration::minutes(16);
        assert!(!service.reviewable_schedule(&outdated, &schedule).await?);
        advance_test(&service, approver, id, Action::Approve).await?;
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
                            worlds: &agent.served_worlds,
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
            if issue == "commands-schedule-authorization-expired" {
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
    assert!(requires_preview(op) && requires_second_person(op));
    assert!(required_permissions(op)?.contains(&Permission::GameNodeRead));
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
        served_worlds: vec!["world-a".into()],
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
            allowed_worlds: vec!["world-a".into()],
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
        assert!(required_permissions(op)?.contains(&Permission::GamePlayerRead));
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
            matches!(
                commands.clone().with_console_admission().operation(op.name),
                Err(Error::Disabled)
            ),
            "{}",
            op.name
        );
    }
    Ok(())
}

pub(super) fn scheduled_player_intent(now: OffsetDateTime) -> Result<(Intent, Approval), Error> {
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
            cancelled: false,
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
    let original = intent.acknowledgement(Some(preview), true)?;
    assert_ne!(
        original,
        intent.acknowledgement(Some(Uuid::now_v7()), true)?
    );
    intent.target.character_id = Some("character-b".into());
    assert_ne!(original, intent.acknowledgement(Some(preview), true)?);
    intent.target.character_id = Some("character-a".into());
    intent.operation = "player.kick".into();
    assert_ne!(original, intent.acknowledgement(Some(preview), true)?);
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

#[tokio::test]
async fn adm3_alert_ack_requires_the_verified_list_owner_and_epoch()
-> Result<(), Box<dyn std::error::Error>> {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let store = Store::new(pool.clone(), Config { enabled: true }).with_phase2_allowlist(
        Phase2Allowlist::new(vec![ALERT_LIST.into(), ALERT_ACK.into()])?,
    );
    let keys = std::sync::Arc::new(signer::KeyRing::new(true));
    let service = Commands::new(pool, store, Some((keys, "test".into())), true);
    let op = service.operation(ALERT_ACK)?;
    let authority = ReceiptOwner {
        agent_id: "list-owner".into(),
        owner_epoch: 1,
    };
    let advert = |operation: &str, kind| AdvertisedOperation {
        operation: operation.into(),
        operation_version: catalog::PHASE2_VERSION,
        kind,
    };
    let list = Agent {
        agent_id: authority.agent_id.clone(),
        build: "fixture".into(),
        catalog_digest: vec![],
        advertised_operations: Json(vec![advert(ALERT_LIST, Kind::Query)]),
        served_worlds: vec!["world-a".into()],
        served_nodes: vec![],
        owner_epoch: 1,
        last_seen_at: OffsetDateTime::now_utc(),
        connected: true,
    };
    let ack = Agent {
        agent_id: "different-ack-owner".into(),
        advertised_operations: Json(vec![advert(ALERT_ACK, Kind::Command)]),
        served_worlds: vec!["world-b".into()],
        ..list.clone()
    };
    let global = Target::default();
    assert!(!service.alert_owner_available(op, &[list.clone(), ack], &global, &authority));

    let mut qualified = list;
    qualified
        .advertised_operations
        .0
        .push(advert(ALERT_ACK, Kind::Command));
    for target in [global, target()] {
        assert!(service.alert_owner_available(op, &[qualified.clone()], &target, &authority));
        let stale_authority = ReceiptOwner {
            owner_epoch: 2,
            ..authority.clone()
        };
        assert!(!service.alert_owner_available(
            op,
            &[qualified.clone()],
            &target,
            &stale_authority
        ));
    }
    Ok(())
}

async fn adm3_alert_ack_duplicate_preview_reuses_the_intent(
    pool: &PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let actor = staff(pool, 45, true).await?;
    let keys = std::sync::Arc::new(signer::KeyRing::new(true));
    let store = Store::new(pool.clone(), Config { enabled: true }).with_phase2_allowlist(
        Phase2Allowlist::new(vec![ALERT_LIST.into(), ALERT_ACK.into()])?,
    );
    let hello = AgentHello {
        agent_id: "adm3-alert-owner".into(),
        build: "fixture".into(),
        catalog_digest: vec![1; 32],
        advertised_operations: vec![AdvertisedOperation {
            operation: ALERT_ACK.into(),
            operation_version: catalog::PHASE2_VERSION,
            kind: Kind::Command,
        }],
        served_nodes: vec![],
        served_worlds: vec!["adm3-alert-world".into()],
        owner_epoch: 1,
    };
    store.register_agent(&hello).await?;
    let service = Commands::new(pool.clone(), store, Some((keys, "test".into())), true);
    let request = Uuid::now_v7();
    let source = || AlertSource {
        request,
        owner: ReceiptOwner {
            agent_id: hello.agent_id.clone(),
            owner_epoch: hello.owner_epoch,
        },
        expires_at: OffsetDateTime::now_utc() + Duration::minutes(1),
    };
    let target = Target {
        world_id: Some("adm3-alert-world".into()),
        ..Target::default()
    };
    let (first, duplicate) = tokio::join!(
        service.preview_alert(actor, target.clone(), "alert-1", source()),
        service.preview_alert(actor, target.clone(), "alert-1", source()),
    );
    let id = first?;
    assert_eq!(id, duplicate?);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND action=$2 AND after->>'receipt'=$3",
    )
    .bind(actor.account)
    .bind(ALERT_SOURCE)
    .bind(request.to_string())
    .fetch_one(pool)
    .await?;
    assert_eq!(count, 1);
    let distinct = service
        .preview_alert(actor, target, "alert-2", source())
        .await?;
    assert_ne!(id, distinct);
    Ok(())
}

/// Game's `character.session.disconnect` schemas, pinned in
/// `fixtures/admin-control-v1/SOURCE.md`. Platform does not advertise or
/// dispatch the operation, so only the schema and the fixture shape are
/// checked: there is no Platform path for the generation fence or a replay.
#[test]
fn character_session_disconnect_schema_and_generation_fence()
-> Result<(), Box<dyn std::error::Error>> {
    const OPERATION: &str = "character.session.disconnect";
    const PARAMS: &str =
        include_str!("fixtures/admin-control-v1/character.session.disconnect.params.schema.json");
    const RESULT: &str =
        include_str!("fixtures/admin-control-v1/character.session.disconnect.result.schema.json");
    for (bytes, digest) in [
        (
            PARAMS,
            "ecff991be9f63859268173ef1d5e534f9778ed2114acb998e6857f54d9588e40",
        ),
        (
            RESULT,
            "cfec284b6fc7c097bd2fd480638eb7ffd2996088a2782553ccacb0771a27470e",
        ),
    ] {
        let actual: String = Sha256::digest(bytes.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(actual, digest);
    }
    assert!(definitions().all(|op| op.name != OPERATION));
    assert_eq!(catalog::advertised_kind(OPERATION, 1), None);

    let channel = "019a5f4a-4000-7000-8000-000000000001";
    let session = "019a5f4a-6000-7000-8000-000000000001";
    let params = jsonschema::validator_for(&serde_json::from_str::<Value>(PARAMS)?)
        .map_err(|e| e.to_string())?;
    let valid = json!({
        "channel_id": channel,
        "active_session_id": session,
        "session_generation": "18446744073709551615",
        "expected_session_revision": "7",
    });
    params.validate(&valid).map_err(|e| e.to_string())?;
    let mut previewed = valid.clone();
    previewed["preview_digest"] = json!(null);
    params.validate(&previewed).map_err(|e| e.to_string())?;
    previewed["preview_digest"] = json!("A".repeat(43));
    params.validate(&previewed).map_err(|e| e.to_string())?;
    for required in [
        "channel_id",
        "active_session_id",
        "session_generation",
        "expected_session_revision",
    ] {
        let mut bad = valid.clone();
        bad.as_object_mut().ok_or("params object")?.remove(required);
        assert!(!params.is_valid(&bad), "missing {required}");
    }
    for (key, value) in [
        ("session_generation", json!("0")),
        ("session_generation", json!("07")),
        ("session_generation", json!(7)),
        ("session_generation", json!("1".repeat(21))),
        ("expected_session_revision", json!("0")),
        ("expected_session_revision", json!(7)),
        (
            "active_session_id",
            json!("019a5f4a-6000-4000-8000-000000000001"),
        ),
        ("channel_id", json!("019A5F4A-4000-7000-8000-000000000001")),
        ("preview_digest", json!("A".repeat(42))),
        ("preview_digest", json!("+".repeat(43))),
        // The Game field is `expected_session_revision`; this name is unknown.
        ("expected_session_generation", json!("7")),
        ("character_id", json!(session)),
    ] {
        let mut bad = valid.clone();
        bad[key] = value;
        assert!(!params.is_valid(&bad), "{key}");
    }

    let result = jsonschema::validator_for(&serde_json::from_str::<Value>(RESULT)?)
        .map_err(|e| e.to_string())?;
    let disconnected = json!({
        "world_id": "019a5f4a-3000-7000-8000-000000000004",
        "channel_id": channel,
        "character_id": "019a5f4a-5000-7000-8000-000000000001",
        "active_session_id": session,
        "session_generation": "7",
    });
    let ended = json!({
        "end_state": "ended",
        "session": disconnected,
        "ended_at": "2026-12-09T00:00:00Z",
        "end_event_ref": "019a5f4a-7000-7000-8000-000000000001",
    });
    let offline = json!({"end_state": "already_offline", "session": disconnected});
    result.validate(&ended).map_err(|e| e.to_string())?;
    result.validate(&offline).map_err(|e| e.to_string())?;
    for required in ["end_state", "session", "ended_at", "end_event_ref"] {
        let mut bad = ended.clone();
        bad.as_object_mut().ok_or("result object")?.remove(required);
        assert!(!result.is_valid(&bad), "ended without {required}");
    }
    for (key, value) in [
        ("end_state", json!("disconnected")),
        ("ended_at", json!("2026-12-09T00:00:00Z")),
        (
            "end_event_ref",
            json!("019a5f4a-7000-7000-8000-000000000001"),
        ),
        ("unexpected", json!(true)),
    ] {
        let mut bad = offline.clone();
        bad[key] = value;
        assert!(!result.is_valid(&bad), "already_offline with {key}");
    }
    for required in [
        "world_id",
        "channel_id",
        "character_id",
        "active_session_id",
        "session_generation",
    ] {
        let mut bad = ended.clone();
        bad["session"]
            .as_object_mut()
            .ok_or("session object")?
            .remove(required);
        assert!(!result.is_valid(&bad), "session without {required}");
    }
    let mut bad = ended.clone();
    bad["session"]["session_generation"] = json!("0");
    assert!(!result.is_valid(&bad));
    bad["session"]["session_generation"] = json!("7");
    bad["session"]["expected_session_revision"] = json!("7");
    assert!(!result.is_valid(&bad));
    Ok(())
}

#[tokio::test]
async fn phase3_operations_stay_unexecutable_when_allowlisted()
-> Result<(), Box<dyn std::error::Error>> {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let phase_3: Vec<_> = catalog::GAME_OPERATIONS
        .iter()
        .filter(|op| op.phase == 3)
        .collect();
    assert!(!phase_3.is_empty());
    for op in phase_3 {
        let store = Store::new(pool.clone(), Config { enabled: true })
            .with_phase2_allowlist(Phase2Allowlist::new(vec![op.name.into()])?);
        assert!(
            store.phase2().operation(op.name, 1).is_none(),
            "{}",
            op.name
        );
        assert!(
            store
                .phase2()
                .phase3_operation(op.name, catalog::PHASE3_VERSION)
                .is_some(),
            "{}",
            op.name
        );
        let commands = Commands::new(pool.clone(), store, None, true);
        for commands in [commands.clone(), commands.with_console_admission()] {
            assert!(matches!(commands.operation(op.name), Err(Error::Disabled)));
            // The lazy pool has no server: reaching storage would fail differently.
            assert!(matches!(
                commands
                    .preview(
                        CheckContext {
                            account: Uuid::now_v7(),
                            require_staff_mfa: true,
                            mfa_verified: true,
                            session_proof: None,
                        },
                        op.name,
                        target(),
                        "{}",
                    )
                    .await,
                Err(CommandError::Store(Error::Disabled)),
            ));
        }
        assert!(definitions().all(|definition| definition.name != op.name));
    }
    for name in [
        "db.restore",
        "node.enroll",
        "player.character.restore",
        "unknown.operation",
    ] {
        assert!(Phase2Allowlist::new(vec![name.into()]).is_err(), "{name}");
    }
    Ok(())
}

#[test]
fn sanction_revoke_refuses_namelock_profile() -> Result<(), Box<dyn std::error::Error>> {
    let op = definitions()
        .find(|op| op.name == "sanction.revoke")
        .ok_or(Error::NotFound)?;
    let vector: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/sanction.revoke-valid.json"
    ))?;
    let mut params = vector["request"]["params"].clone();
    params["profile"] = json!("ban_character");
    assert!(parse_params(op, &params.to_string()).is_ok());
    params["profile"] = json!("namelock");
    assert!(result_schema::valid_phase2_params(op.name, &params));
    assert!(matches!(
        parse_params(op, &params.to_string()),
        Err(Error::Disabled)
    ));
    Ok(())
}

#[test]
fn unpinned_analytics_forms_fail_closed() -> Result<(), Box<dyn std::error::Error>> {
    let vector: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/analytics.query.top_wealth-valid.json"
    ))?;
    let params = &vector["request"]["params"];
    let result = &vector["result"];
    assert!(result_schema::valid_phase2_params(
        "analytics.query",
        params
    ));
    assert!(result_schema::valid_operation_result(
        "analytics.query",
        1,
        params,
        result
    ));
    // The bodies carry another form's fields; `kills_by_creature` also has no schema pair here.
    for form in ["house_occupancy", "kills_by_creature"] {
        let mut params = params.clone();
        params["query_id"] = json!(form);
        let mut result = result.clone();
        result["query_id"] = json!(form);
        assert!(
            !result_schema::valid_phase2_params("analytics.query", &params),
            "{form}"
        );
        assert!(
            !result_schema::valid_operation_result("analytics.query", 1, &params, &result),
            "{form}"
        );
    }
    Ok(())
}
