use crate::{
    sanctions::enforcement::{self, Intent, Profile, Profiles},
    tickets::StaffSupport,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use oteryn_admin::{
    rbac::{Authorizer, CheckContext},
    support::{Area, Backend, Command, Error, execute},
    web::PortalIdentity,
};
use serde_json::Value;
use sqlx::{PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn postgres_staff_appeal_revocation_is_atomic() -> TestResult {
    in_schema(appeal_revocation).await
}

async fn in_schema(test: impl AsyncFnOnce(&PgPool) -> TestResult) -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("staff_workflow_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    let result = async {
        oteryn_db::migrate(&pool).await?;
        test(&pool).await
    }
    .await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}

async fn appeal_revocation(pool: &PgPool) -> TestResult {
    let staff = Uuid::now_v7();
    let reviewer = Uuid::now_v7();
    let owner = Uuid::now_v7();
    for id in [staff, reviewer, owner] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'fixture','active','en',now())")
            .bind(id).bind(format!("{id}@example.invalid")).execute(pool).await?;
    }
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT unnest($1::uuid[]),id FROM roles WHERE key='moderator'")
        .bind(&[staff, reviewer][..]).execute(pool).await?;
    let context = CheckContext {
        account: staff,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(crate::test_staff::proof(pool, staff).await?),
    };
    let auth = Authorizer::new(pool.clone(), PortalIdentity::configured(pool.clone()));
    let reviewer = CheckContext {
        account: reviewer,
        session_proof: Some(crate::test_staff::proof(pool, reviewer).await?),
        ..context
    };
    let backend = backend(pool, false)?;
    let sanction = Uuid::now_v7();
    let create = Command::Sanction {
        create: true,
        status: "active".into(),
        target: owner,
        category: "suspension".into(),
        public_reason: "Repeated misconduct".into(),
        moderator_notes: String::new(),
        effective_at: 1794000000,
        expires_at: None,
    };
    execute(pool, &auth, &backend, context, sanction, 1, &create).await?;
    let rows = backend.list(Area::Enforcement, 1).await?;
    assert_eq!(rows.first().map(|row| row.id), Some(sanction));
    assert_eq!(rows[0].status, "pending");
    let approval = Command::ApproveSanction;
    assert_eq!(
        execute(pool, &auth, &backend, context, sanction, 1, &approval).await,
        Err(Error::Denied)
    );
    assert_eq!(
        execute(pool, &auth, &backend, reviewer, sanction, 2, &approval).await,
        Err(Error::Conflict)
    );
    execute(pool, &auth, &backend, reviewer, sanction, 1, &approval).await?;
    assert_eq!(
        execute(pool, &auth, &backend, reviewer, sanction, 1, &approval).await,
        Err(Error::Conflict)
    );
    let approved: (String, i64, Uuid) =
        sqlx::query_as("SELECT status,lock_version,approved_by FROM sanctions WHERE id=$1")
            .bind(sanction)
            .fetch_one(pool)
            .await?;
    assert_eq!(approved, ("active".into(), 2, reviewer.account));
    typed_appeals(pool, &auth, context, owner).await?;
    gm_appeal(pool, &auth, context, owner).await
}

fn backend(pool: &PgPool, enabled: bool) -> Result<StaffSupport, String> {
    StaffSupport::configured_from(pool.clone(), &|key| match key {
        "OTERYN_ADMIN_PANEL" => Some("true".into()),
        "PORTAL_GAME_ENFORCEMENT_ENABLED" if enabled => Some("true".into()),
        "PORTAL_GAME_ENFORCEMENT_PROFILES" => Some(r#"["MUTE","JAIL"]"#.into()),
        "OTERYN_NOTIFY_UNSUBSCRIBE_KEY" => Some("f".repeat(32)),
        "OTERYN_NOTIFY_UNSUBSCRIBE_URL" => Some("https://portal.example.test/unsubscribe".into()),
        _ => None,
    })
    .map_err(|error| error.to_string())
}

async fn typed_appeals(
    pool: &PgPool,
    auth: &Authorizer<PortalIdentity>,
    context: CheckContext,
    owner: Uuid,
) -> TestResult {
    let accept = Command::Appeal {
        appeal_status: "accepted".into(),
        appeal_outcome: "Review confirmed the restriction should be lifted".into(),
    };

    for (issue, enabled, direct) in [
        (true, true, false),
        (true, false, false),
        (false, true, false),
        (true, true, true),
    ] {
        let should_revoke = issue && enabled;
        let backend = backend(pool, enabled)?;
        let stream = Uuid::now_v7();
        let character = Uuid::now_v7();
        let (kind, profile) = if direct {
            (2_i16, Profile::Jail)
        } else {
            (1_i16, Profile::Mute)
        };
        let (starts, ends): (i64, i64) = sqlx::query_as(
            "SELECT floor(extract(epoch FROM now())*1000)::bigint,
                    floor(extract(epoch FROM now()+interval '1 hour')*1000)::bigint",
        )
        .fetch_one(pool)
        .await?;
        let mut tx = pool.begin().await?;
        sqlx::query(
            "SELECT support_sanction_export_append($1,$2,$3,$4,7,'Chat conduct',$5,$6,false)",
        )
        .bind(stream)
        .bind(owner)
        .bind(character)
        .bind(kind)
        .bind(starts)
        .bind(ends)
        .execute(&mut *tx)
        .await?;
        if issue {
            let correlation_id = Uuid::now_v7();
            let audit_ref = oteryn_admin::audit::append(
                &mut tx,
                oteryn_admin::audit::Entry {
                    context: oteryn_admin::audit::AuditContext {
                        actor: Some(context.account),
                        request_id: correlation_id,
                    },
                    target: &stream.to_string(),
                    action: "support.enforcement_created",
                    before: Value::Null,
                    after: Value::Null,
                },
            )
            .await?;
            enforcement::record(
                &mut tx,
                &Profiles::parse(Some(r#"["MUTE","JAIL"]"#))?,
                &enforcement::Command {
                    operation_id: Uuid::now_v7(),
                    sanction_stream_id: stream,
                    intent: Intent::Apply,
                    profile,
                    decision_revision: 1,
                    prior_decision_revision: None,
                    policy_revision: 9,
                    account_id: owner,
                    character_id: character,
                    effective_at_ms: Some(starts),
                    expires_at_ms: Some(ends),
                    reason_code: Some(7),
                    decided_at_ms: starts,
                    audit_ref,
                    correlation_id,
                },
            )
            .await?;
        }
        sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id,status,message) VALUES($1,$2,'requested','Review my restriction')")
            .bind(stream).bind(owner).execute(&mut *tx).await?;
        tx.commit().await?;

        let rows = backend.list(Area::Enforcement, 1).await?;
        assert_eq!(rows.first().map(|row| row.id), Some(stream));
        assert_eq!(rows[0].appeal_status.as_deref(), Some("requested"));
        let detail = backend.load(Area::Enforcement, stream, None).await?;
        assert_eq!(detail.version, rows[0].version);
        let character_summary = format!("{} · {character}", profile.as_str());
        assert!(
            detail
                .messages
                .iter()
                .any(|message| message.body == character_summary)
        );
        let revoke = Command::Sanction {
            create: false,
            status: "revoked".into(),
            target: owner,
            category: "restriction".into(),
            public_reason: "Chat conduct".into(),
            moderator_notes: String::new(),
            effective_at: starts / 1000,
            expires_at: Some(ends / 1000),
        };
        let command = if direct { &revoke } else { &accept };
        let (version, display_revision) = if should_revoke && !direct {
            let review = Command::Appeal {
                appeal_status: "reviewing".into(),
                appeal_outcome: String::new(),
            };
            execute(
                pool,
                auth,
                &backend,
                context,
                stream,
                detail.version,
                &review,
            )
            .await?;
            let reviewing = backend.load(Area::Enforcement, stream, None).await?;
            assert_eq!(reviewing.appeal_status.as_deref(), Some("reviewing"));
            (reviewing.version, 2)
        } else {
            (detail.version, 1)
        };
        if should_revoke && !direct {
            // An outbox write failure rolls back the workflow, N009 and audit.
            sqlx::query("ALTER TABLE support_enforcement_commands ADD CONSTRAINT fixture_reject_revoke CHECK (intent <> 'REVOKE')")
                .execute(pool).await?;
            assert_eq!(
                execute(pool, auth, &backend, context, stream, version, command).await,
                Err(Error::Unavailable)
            );
            let rolled_back = backend.load(Area::Enforcement, stream, None).await?;
            assert_eq!(rolled_back.version, version);
            assert_eq!(rolled_back.appeal_status.as_deref(), Some("reviewing"));
            let (revision, revoked): (i64, bool) = sqlx::query_as("SELECT decision_revision,revoked FROM support_sanction_export_revisions WHERE sanction_stream_id=$1 ORDER BY decision_revision DESC LIMIT 1")
                .bind(stream).fetch_one(pool).await?;
            assert_eq!((revision, revoked), (display_revision, false));
            let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE target=$1")
                .bind(stream.to_string())
                .fetch_one(pool)
                .await?;
            assert_eq!(audits, 2);
            sqlx::query(
                "ALTER TABLE support_enforcement_commands DROP CONSTRAINT fixture_reject_revoke",
            )
            .execute(pool)
            .await?;
        }

        execute(pool, auth, &backend, context, stream, version, command).await?;
        assert_eq!(
            execute(pool, auth, &backend, context, stream, version, command).await,
            Err(Error::Conflict)
        );
        let after = backend.load(Area::Enforcement, stream, None).await?;
        assert_eq!(
            after.appeal_status.as_deref(),
            Some(if direct { "requested" } else { "accepted" })
        );
        assert_eq!(after.status, "revoked");
        let latest: (i64, bool) = sqlx::query_as("SELECT decision_revision,revoked FROM support_sanction_export_revisions WHERE sanction_stream_id=$1 ORDER BY decision_revision DESC LIMIT 1")
            .bind(stream).fetch_one(pool).await?;
        assert_eq!(latest, (display_revision + 1, true));
        let commands: Vec<(Uuid, Value)> = sqlx::query_as("SELECT operation_id,convert_from(command,'UTF8')::jsonb FROM support_enforcement_commands WHERE sanction_stream_id=$1 AND intent='REVOKE'")
            .bind(stream).fetch_all(pool).await?;
        assert_eq!(commands.len(), usize::from(should_revoke));
        if let [(operation, command)] = commands.as_slice() {
            assert_eq!(command["operation_id"], operation.to_string());
            assert_eq!(command["sanction_stream_id"], stream.to_string());
            assert_eq!(command["decision_revision"], latest.0);
            assert_eq!(command["prior_decision_revision"], 1);
            assert_eq!(command["profile"], profile.as_str());
            assert_eq!(command["character_id"], character.to_string());
            assert_eq!(command["reason_code"], 7);
            assert_eq!(command["policy_revision"], 9);
            let audit_ref = Uuid::parse_str(
                command["audit_ref"]
                    .as_str()
                    .ok_or("audit reference missing")?,
            )?;
            let audit: (Uuid, Uuid) =
                sqlx::query_as("SELECT actor,request_id FROM audit_log WHERE id=$1 AND target=$2")
                    .bind(audit_ref)
                    .bind(stream.to_string())
                    .fetch_one(pool)
                    .await?;
            assert_eq!(audit.0, context.account);
            assert_eq!(command["correlation_id"], audit.1.to_string());
        }
    }
    Ok(())
}

async fn gm_appeal(
    pool: &PgPool,
    auth: &Authorizer<PortalIdentity>,
    context: CheckContext,
    owner: Uuid,
) -> TestResult {
    let game = game_restriction(pool, context.account, owner).await?;
    let GameRestriction {
        stream,
        starts,
        ends,
        operation,
        ref digest,
    } = game;
    let timer = || async {
        sqlx::query_scalar::<_, Option<i64>>(
            "SELECT reconcile_at_ms FROM support_character_enforcement_decisions WHERE operation_id=$1",
        ).bind(operation).fetch_one(pool).await
    };
    for (revision, state, code, stream_state, armed) in [
        (1, "ACCEPTED_PENDING", "PENDING_RUNTIME", "PENDING", None),
        (2, "APPLIED", "OK", "ACTIVE", Some(ends)),
    ] {
        let receipt = game.receipt(revision, state, code, stream_state);
        enforcement::ingest_test_receipt(pool, receipt.as_bytes()).await?;
        assert_eq!(timer().await?, armed);
    }

    let accept = Command::Appeal {
        appeal_status: "accepted".into(),
        appeal_outcome: "Review confirmed the restriction should be lifted".into(),
    };
    let inactive = backend(pool, false)?;
    let before = inactive.load(Area::Enforcement, stream, None).await?;
    let active = backend(pool, true)?;
    let legacy_edit = Command::Sanction {
        create: false,
        status: "revoked".into(),
        target: owner,
        category: "restriction".into(),
        public_reason: "Attempted legacy revoke".into(),
        moderator_notes: String::new(),
        effective_at: starts / 1000,
        expires_at: Some(ends / 1000),
    };
    assert_eq!(
        execute(
            pool,
            auth,
            &active,
            context,
            stream,
            before.version,
            &legacy_edit
        )
        .await,
        Err(Error::Conflict)
    );
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'",
    )
    .bind(context.account)
    .execute(pool)
    .await?;
    assert_eq!(
        execute(
            pool,
            auth,
            &active,
            context,
            stream,
            before.version,
            &accept,
        )
        .await,
        Err(Error::Denied)
    );
    let proof = context.session_proof.ok_or("staff session proof missing")?;
    sqlx::query(
        "UPDATE web_sessions SET data=jsonb_set(data,'{admin_control_step_up}',
            jsonb_build_object('account',account_id,'step_up_at',
                floor(extract(epoch FROM clock_timestamp()))::bigint))
         WHERE id_hash=$1 AND account_id=$2",
    )
    .bind(proof.session_hash.as_slice())
    .bind(context.account)
    .execute(pool)
    .await?;
    sqlx::query(
        "DELETE FROM account_roles WHERE account_id=$1 AND role_id=(SELECT id FROM roles WHERE key='game_master_senior')",
    )
    .bind(context.account)
    .execute(pool)
    .await?;
    assert_eq!(
        execute(
            pool,
            auth,
            &active,
            context,
            stream,
            before.version,
            &accept
        )
        .await,
        Err(Error::Denied)
    );
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'",
    )
    .bind(context.account)
    .execute(pool)
    .await?;
    assert_eq!(
        execute(
            pool,
            auth,
            &inactive,
            context,
            stream,
            before.version,
            &accept
        )
        .await,
        Err(Error::Unavailable)
    );
    let (pending, pending_game) = active.load_enforcement(stream, None).await?;
    assert_eq!(pending.appeal_status.as_deref(), Some("requested"));
    assert_eq!(pending.status, "active");
    assert!(matches!(
        pending_game.ok_or("character enforcement missing")?.outcome,
        oteryn_admin::support::EnforcementOutcome::StoredResult(receipt)
            if matches!(receipt.state, oteryn_admin::support::EnforcementResultState::Applied)
    ));
    assert_eq!(timer().await?, Some(ends));
    execute(
        pool,
        auth,
        &active,
        context,
        stream,
        pending.version,
        &accept,
    )
    .await?;
    let (approved, approved_game) = active.load_enforcement(stream, None).await?;
    assert_eq!(approved.appeal_status.as_deref(), Some("accepted"));
    assert_eq!(approved.status, "revoked");
    let approved_game = approved_game.ok_or("character enforcement missing after appeal")?;
    assert!(matches!(
        approved_game.outcome,
        oteryn_admin::support::EnforcementOutcome::Pending
    ));
    assert!(matches!(
        approved_game.confirmed,
        oteryn_admin::console::enforcement::StateLabel::Applied
    ));
    let (intent, prior, revoked): (String, i64, bool) = sqlx::query_as(
        "SELECT d.intent,(convert_from(c.command,'UTF8')::jsonb->>'prior_decision_revision')::bigint,
                n.revoked
         FROM support_character_enforcement_decisions d
         JOIN support_enforcement_commands c ON c.operation_id = d.operation_id
         JOIN support_sanction_export_revisions n
           ON n.sanction_stream_id = d.sanction_id AND n.decision_revision = d.decision_revision
         WHERE d.sanction_id = $1 AND d.decision_revision = 2",
    )
    .bind(stream).fetch_one(pool).await?;
    assert_eq!((intent.as_str(), prior, revoked), ("REVOKE", 1, true));
    // Publishing a command is not a Game confirmation.
    assert_eq!(timer().await?, Some(ends));

    let event = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO character_restore_notices
        (restore_event_id,notice_json,new_recovery_generation) VALUES($1,$2,'00000000000000000002')")
        .bind(event)
        .bind(format!(
            r#"{{"contract_version":1,"operation":"PublishGameRestoreNoticeV1","source_authority":"oteryn-game/restore","restore_event_id":"{event}","restored_generation":"1","new_recovery_generation":"2","restore_point":"1792757050","backup_label":"gm-test"}}"#
        ))
        .execute(&mut *tx)
        .await?;
    assert_eq!(enforcement::reopen_in_tx(&mut tx, event, 1, 2).await?, 1);
    tx.commit().await?;
    let replacement = format!(
        concat!(
            r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","sanction_stream_id":"{}","#,
            r#""command_digest":"{}","receipt_revision":1,"state":"REJECTED","result_code":"TARGET_NOT_APPLICABLE","#,
            r#""accepted_decision_revision":0,"stream_state":"NONE","effective_until_ms":null,"#,
            r#""runtime_effect":"NONE","capability_revision":"enforcement.1","recovery_generation":2,"decided_at_ms":{}}}"#,
        ),
        operation,
        stream,
        digest,
        starts + 500,
    );
    enforcement::ingest_test_receipt(pool, replacement.as_bytes()).await?;
    let active_state: String = sqlx::query_scalar(
        "SELECT state FROM support_enforcement_current_results WHERE operation_id=$1 AND terminal",
    )
    .bind(operation)
    .fetch_one(pool)
    .await?;
    assert_eq!(active_state, "REJECTED");
    assert_eq!(timer().await?, None);
    Ok(())
}

struct GameRestriction {
    stream: Uuid,
    starts: i64,
    ends: i64,
    operation: Uuid,
    digest: String,
}

impl GameRestriction {
    fn receipt(&self, revision: i32, state: &str, code: &str, stream_state: &str) -> String {
        format!(
            concat!(
                r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","sanction_stream_id":"{}","#,
                r#""command_digest":"{}","receipt_revision":{},"state":"{}","result_code":"{}","#,
                r#""accepted_decision_revision":1,"stream_state":"{}","effective_until_ms":{},"#,
                r#""runtime_effect":"ONLINE_APPLIED","capability_revision":"enforcement.1","#,
                r#""recovery_generation":1,"decided_at_ms":{}}}"#,
            ),
            self.operation,
            self.stream,
            self.digest,
            revision,
            state,
            code,
            stream_state,
            self.ends,
            self.starts + 500,
        )
    }
}

async fn game_restriction(
    pool: &PgPool,
    actor: Uuid,
    owner: Uuid,
) -> Result<GameRestriction, Box<dyn std::error::Error>> {
    let stream = Uuid::now_v7();
    let character = Uuid::now_v7();
    let operation = Uuid::now_v7();
    let (starts, ends): (i64, i64) = sqlx::query_as(
        "SELECT floor(extract(epoch FROM now())*1000)::bigint,
                floor(extract(epoch FROM now()+interval '1 hour')*1000)::bigint",
    )
    .fetch_one(pool)
    .await?;
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO sanctions(id,account_id,category,status,public_reason,effective_at,expires_at,
                               created_by,enforcement_profile,enforcement_character_id)
         VALUES($1,$2,'restriction','active','Chat conduct',to_timestamp($3::float8/1000),
                to_timestamp($4::float8/1000),$5,'MUTE',$6)",
    )
    .bind(stream)
    .bind(owner)
    .bind(starts)
    .bind(ends)
    .bind(actor)
    .bind(character)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "SELECT support_sanction_export_append($1,$2,$3,1::smallint,7,'Chat conduct',$4,$5,false)",
    )
    .bind(stream)
    .bind(owner)
    .bind(character)
    .bind(starts)
    .bind(ends)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id,status,message) VALUES($1,$2,'requested','Review my restriction')")
        .bind(stream).bind(owner).execute(&mut *tx).await?;
    let audit_ref = oteryn_admin::audit::append(
        &mut tx,
        oteryn_admin::audit::Entry {
            context: oteryn_admin::audit::AuditContext {
                actor: Some(actor),
                request_id: operation,
            },
            target: &stream.to_string(),
            action: "game.enforcement.requested",
            before: Value::Null,
            after: Value::Null,
        },
    )
    .await?;
    let apply = enforcement::Command {
        operation_id: operation,
        sanction_stream_id: stream,
        intent: Intent::Apply,
        profile: Profile::Mute,
        decision_revision: 1,
        prior_decision_revision: None,
        policy_revision: 1,
        account_id: owner,
        character_id: character,
        effective_at_ms: Some(starts),
        expires_at_ms: Some(ends),
        reason_code: Some(7),
        decided_at_ms: starts,
        audit_ref,
        correlation_id: operation,
    };
    let profiles = Profiles::parse(Some(r#"["MUTE"]"#))?;
    enforcement::persist_typed_decision(&mut tx, &apply).await?;
    let recorded = enforcement::record(&mut tx, &profiles, &apply)
        .await?
        .ok_or("apply not issued")?;
    tx.commit().await?;

    Ok(GameRestriction {
        stream,
        starts,
        ends,
        operation,
        digest: recorded.command_digest,
    })
}

const ENFORCEMENT: &str = "/admin/moderation/enforcement";
const APPEALS: &str = "/admin/moderation/enforcement/appeals";
const PASSWORD: &str = "Disposable test password";
const TOTP_SECRET: [u8; 20] = [42; 20];

async fn browser_accounts(pool: &PgPool) -> Result<(Uuid, Uuid, Uuid), Box<dyn std::error::Error>> {
    let moderator = Uuid::now_v7();
    let gm = Uuid::now_v7();
    let owner = Uuid::now_v7();
    let password_hash = oteryn_identity::password::hash(PASSWORD)?;
    for account in [moderator, gm, owner] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,$3,'active','en',now())")
            .bind(account).bind(format!("{account}@test.invalid")).bind(&password_hash).execute(pool).await?;
    }
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT unnest($1::uuid[]),id FROM roles WHERE key='moderator'")
        .bind(&[moderator, gm][..]).execute(pool).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'")
        .bind(gm).execute(pool).await?;
    Ok((moderator, gm, owner))
}

fn browser_router(
    pool: &PgPool,
    game: bool,
    profiles: &str,
) -> Result<Router, Box<dyn std::error::Error>> {
    let app = crate::tickets::configured_staff_router_from(pool.clone(), &|key| match key {
        "OTERYN_ADMIN_PANEL" => Some("true".into()),
        "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
        "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
        "OTERYN_NOTIFY_UNSUBSCRIBE_KEY" => Some("k".repeat(32)),
        "OTERYN_NOTIFY_UNSUBSCRIBE_URL" => Some("https://portal.test/unsubscribe".into()),
        "PORTAL_GAME_ENFORCEMENT_ENABLED" if game => Some("true".into()),
        "PORTAL_GAME_ENFORCEMENT_PROFILES" => Some(profiles.into()),
        _ => None,
    })?;
    Ok(oteryn_admin::support::web::with_browser_deadline(app))
}

async fn browser_request(
    app: &Router,
    path: &str,
    cookie: &str,
    lang: &str,
    form: Option<&str>,
) -> Result<Response, Box<dyn std::error::Error>> {
    let request = match form {
        Some(form) => Request::post(path)
            .header("origin", "https://staff.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(form.to_owned())),
        None => Request::get(path).body(Body::empty()),
    }?;
    let (mut parts, body) = request.into_parts();
    parts.headers.insert("host", "staff.test".parse()?);
    parts.headers.insert(header::COOKIE, cookie.parse()?);
    parts.headers.insert(header::ACCEPT_LANGUAGE, lang.parse()?);
    Ok(app
        .clone()
        .oneshot(Request::from_parts(parts, body))
        .await?)
}

async fn browser_page(
    app: &Router,
    path: &str,
    cookie: &str,
    lang: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = browser_request(app, path, cookie, lang, None).await?;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 128 * 1024).await?.to_vec(),
    )?)
}

fn form_value<'a>(page: &'a str, field: &str) -> Result<&'a str, Box<dyn std::error::Error>> {
    page.split_once(&format!(r#"name="{field}" value=""#))
        .and_then(|(_, value)| value.split_once('"'))
        .map(|(value, _)| value)
        .ok_or_else(|| format!("missing form field {field}").into())
}

#[tokio::test]
async fn postgres_staff_queue_pages_typed_only_appeals() -> TestResult {
    in_schema(async |pool| {
        let (moderator, _, owner) = browser_accounts(pool).await?;
        let (_, cookie) = crate::test_staff::proof_with_cookie(pool, moderator).await?;
        let (_, visitor) = crate::test_staff::proof_with_cookie(pool, owner).await?;
        let first = Uuid::now_v7();
        let last = Uuid::now_v7();
        let closed = Uuid::now_v7();
        for (id, appeal, age) in [(first, "requested", 0), (last, "reviewing", 32), (closed, "rejected", 0)] {
            sqlx::query(
                "INSERT INTO support_enforcement_decisions
                 (id,account_id,character_id,profile,revision,local_only,revoked,effective_at_ms,expires_at_ms,policy_revision,reason_code,public_reason)
                 VALUES($1,$2,uuidv7(),'MUTE',1,true,false,1794000000000,1894000000000,1,7,'Typed restriction')",
            ).bind(id).bind(owner).execute(pool).await?;
            sqlx::query(
                "INSERT INTO support_appeal_workflows(sanction_id,owner_id,typed_enforcement,status,message,outcome,created_at)
                 VALUES($1,$2,true,$3,'Please review',CASE WHEN $3='rejected' THEN 'Reviewed' END,now()-$4::int*interval '1 minute')",
            ).bind(id).bind(owner).bind(appeal).bind(age).execute(pool).await?;
        }
        sqlx::query(
            "WITH older AS (
                INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by,created_at)
                SELECT $1,'restriction','active','Older restriction',now(),now()+interval '1 hour',$2,now()-interval '1 minute'
                FROM generate_series(1,30) RETURNING id
             )
             INSERT INTO support_appeal_workflows(sanction_id,owner_id,status,message,created_at)
             SELECT id,$1,'requested','Please review',now()-interval '1 minute' FROM older",
        ).bind(owner).bind(moderator).execute(pool).await?;
        for (game, lang) in [(false, "pl"), (true, "en")] {
            let app = browser_router(pool, game, r#"["MUTE"]"#)?;
            let list = browser_page(&app, ENFORCEMENT, &cookie, lang).await?;
            assert!(list.contains(APPEALS));
            assert!(list.contains(&first.to_string()));
            let page = browser_page(&app, APPEALS, &cookie, lang).await?;
            let next = format!("{APPEALS}?page=2");
            assert!(page.contains(&next));
            assert!(page.contains(&format!("{ENFORCEMENT}/{first}")));
            assert!(!page.contains(&last.to_string()));
            assert!(!page.contains(&closed.to_string()));
            let page = browser_page(&app, &next, &cookie, lang).await?;
            assert!(page.contains(&format!("{ENFORCEMENT}/{last}")));
            assert!(!page.contains(&first.to_string()));
            assert!(!page.contains(&closed.to_string()));
            let detail = browser_page(&app, &format!("{ENFORCEMENT}/{last}"), &cookie, lang).await?;
            assert!(detail.contains("Typed restriction"));
            assert!(detail.contains(r#"value="accepted""#));
            assert_eq!(browser_request(&app, APPEALS, &visitor, lang, None).await?.status(), StatusCode::FORBIDDEN);
        }
        let app = browser_router(pool, false, "[]")?;
        let path = format!("{ENFORCEMENT}/{last}");
        let page = browser_page(&app, &path, &cookie, "en").await?;
        let csrf = form_value(&page, "_csrf")?;
        let version = form_value(&page, "lock_version")?;
        let invalid = format!("_csrf={csrf}&lock_version={version}&action=appeal&appeal_status=accepted&appeal_outcome=");
        assert_eq!(browser_request(&app, &path, &cookie, "en", Some(&invalid)).await?.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let form = format!("{invalid}Reviewed");
        assert_eq!(browser_request(&app, &path, &cookie, "en", Some(&form)).await?.status(), StatusCode::SEE_OTHER);
        assert_eq!(browser_request(&app, &path, &cookie, "en", Some(&form)).await?.status(), StatusCode::CONFLICT);
        let stored: (String, bool) = sqlx::query_as(
            "SELECT a.status,d.revoked FROM support_appeal_workflows a
             JOIN support_enforcement_decisions d ON d.id=a.sanction_id WHERE d.id=$1",
        ).bind(last).fetch_one(pool).await?;
        assert_eq!(stored, ("accepted".into(), true));
        assert!(!browser_page(&app, &format!("{APPEALS}?page=2"), &cookie, "en").await?.contains(&path));
        Ok(())
    }).await
}

#[tokio::test]
async fn postgres_game_appeal_requires_fresh_totp_and_enabled_profile() -> TestResult {
    in_schema(async |pool| {
        let (moderator, gm, owner) = browser_accounts(pool).await?;
        let mfa = oteryn_identity::mfa::Mfa::new(pool.clone(), [0xab; 32]);
        assert!(mfa.enroll_with_secret(gm, PASSWORD, TOTP_SECRET).await?.is_some());
        let (proof, gm_cookie) = crate::test_staff::proof_with_cookie(pool, gm).await?;
        let (_, mod_cookie) = crate::test_staff::proof_with_cookie(pool, moderator).await?;
        let game = game_restriction(pool, moderator, owner).await?;
        let path = format!("{ENFORCEMENT}/{}", game.stream);
        let step = format!("{path}/step-up");
        let app = browser_router(pool, true, r#"["MUTE"]"#)?;
        let pending = browser_page(&app, &path, &gm_cookie, "en").await?;
        assert!(pending.contains("until the current Game command has a final result"));
        assert!(!pending.contains(r#"value="accepted""#));
        let receipt = game.receipt(1, "ACCEPTED_PENDING", "PENDING_RUNTIME", "ACTIVE");
        enforcement::ingest_test_receipt(pool, receipt.as_bytes()).await?;
        let pending = browser_page(&app, &path, &gm_cookie, "en").await?;
        assert!(pending.contains("until the current Game command has a final result"));
        assert!(!pending.contains(&step));
        let receipt = game.receipt(2, "APPLIED", "OK", "ACTIVE");
        enforcement::ingest_test_receipt(pool, receipt.as_bytes()).await?;
        sqlx::query(
            "UPDATE web_sessions SET data=jsonb_set(data,'{admin_control_step_up}',
                jsonb_build_object('account',account_id,'step_up_at',
                    floor(extract(epoch FROM clock_timestamp()))::bigint-301))
             WHERE id_hash=$1",
        ).bind(proof.session_hash.as_slice()).execute(pool).await?;

        let mod_page = browser_page(&app, &path, &mod_cookie, "en").await?;
        assert!(mod_page.contains("requires Game sanction permissions"));
        assert!(!mod_page.contains(&step));
        assert!(!mod_page.contains(r#"value="accepted""#));
        let mod_csrf = form_value(&mod_page, "_csrf")?;
        let version = form_value(&mod_page, "lock_version")?;
        let accept = |csrf: &str| format!("_csrf={csrf}&lock_version={version}&action=appeal&appeal_status=accepted&appeal_outcome=Reviewed");
        assert_eq!(browser_request(&app, &path, &mod_cookie, "en", Some(&accept(mod_csrf))).await?.status(), StatusCode::FORBIDDEN);
        assert_eq!(browser_request(&app, &step, &mod_cookie, "en", Some(&format!("_csrf={mod_csrf}&code=000000"))).await?.status(), StatusCode::FORBIDDEN);

        let page = browser_page(&app, &path, &gm_cookie, "pl").await?;
        assert!(page.contains("Potwierdź kod"));
        assert!(page.contains(&step));
        assert!(!page.contains(r#"value="accepted""#));
        let csrf = form_value(&page, "_csrf")?;
        let stale = browser_request(&app, &path, &gm_cookie, "pl", Some(&accept(csrf))).await?;
        assert_eq!(stale.status(), StatusCode::FORBIDDEN);
        let stale = String::from_utf8(to_bytes(stale.into_body(), 16 * 1024).await?.to_vec())?;
        assert!(stale.contains("Wróć do odwołania"));
        assert_eq!(browser_request(&app, &step, &gm_cookie, "pl", Some("_csrf=invalid&code=000000")).await?.status(), StatusCode::FORBIDDEN);
        assert_eq!(browser_request(&app, &step, &gm_cookie, "pl", Some(&format!("_csrf={csrf}&code=bad"))).await?.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let totp = totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, TOTP_SECRET.to_vec())?;
        let code = totp.generate_current()?;
        let form = format!("_csrf={csrf}&code={code}");
        let verified = browser_request(&app, &step, &gm_cookie, "pl", Some(&form)).await?;
        assert_eq!(verified.status(), StatusCode::SEE_OTHER);
        assert_eq!(verified.headers()[header::LOCATION], path);
        let rotated = verified.headers()[header::SET_COOKIE].to_str()?.split(';').next().ok_or("missing rotated cookie")?;
        assert_ne!(rotated, gm_cookie);
        assert!(!browser_request(&app, &step, &gm_cookie, "pl", Some(&form)).await?.status().is_success());
        let (_, other_session) = crate::test_staff::proof_with_cookie(pool, gm).await?;
        let other = browser_page(&app, &path, &other_session, "en").await?;
        let replay = format!("_csrf={}&code={code}", form_value(&other, "_csrf")?);
        assert_eq!(browser_request(&app, &step, &other_session, "en", Some(&replay)).await?.status(), StatusCode::FORBIDDEN);
        assert_eq!(sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='admin.control.totp.verified'",
        ).bind(gm).fetch_one(pool).await?, 1);

        for (flag, profiles, lang, notice) in [
            (false, r#"["MUTE"]"#, "pl", "profil sankcji w grze jest wyłączony"),
            (true, r#"["JAIL"]"#, "en", "profile is disabled"),
        ] {
            let disabled = browser_router(pool, flag, profiles)?;
            let disabled_page = browser_page(&disabled, &path, rotated, lang).await?;
            assert!(disabled_page.contains(notice));
            assert!(disabled_page.contains(r#"value="rejected""#));
            assert!(!disabled_page.contains(&step));
            assert!(!disabled_page.contains(r#"value="accepted""#));
            let csrf = form_value(&disabled_page, "_csrf")?;
            assert_eq!(browser_request(&disabled, &step, rotated, "en", Some(&format!("_csrf={csrf}&code={code}"))).await?.status(), StatusCode::NOT_FOUND);
            assert_eq!(browser_request(&disabled, &path, rotated, "en", Some(&accept(csrf))).await?.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
        let status = || async {
            sqlx::query_as::<_, (String, String, i64)>(
                "SELECT s.status,a.status,(SELECT count(*) FROM support_enforcement_commands WHERE sanction_stream_id=s.id AND intent='REVOKE')
                 FROM sanctions s JOIN support_appeal_workflows a ON a.sanction_id=s.id WHERE s.id=$1",
            ).bind(game.stream).fetch_one(pool).await
        };
        assert_eq!(status().await?, ("active".into(), "requested".into(), 0));
        let restarted = browser_router(pool, true, r#"["MUTE"]"#)?;
        let ready = browser_page(&restarted, &path, rotated, "en").await?;
        assert!(ready.contains(r#"value="accepted""#));
        assert!(!ready.contains(&step));
        let form = accept(form_value(&ready, "_csrf")?);
        let (first, second) = tokio::join!(
            browser_request(&restarted, &path, rotated, "en", Some(&form)),
            browser_request(&app, &path, rotated, "en", Some(&form)),
        );
        let mut results = [first?.status(), second?.status()];
        results.sort_unstable();
        assert_eq!(results, [StatusCode::SEE_OTHER, StatusCode::CONFLICT]);
        assert_eq!(browser_request(&app, &path, rotated, "en", Some(&form)).await?.status(), StatusCode::CONFLICT);
        assert_eq!(status().await?, ("revoked".into(), "accepted".into(), 1));
        let queue = browser_page(&app, APPEALS, rotated, "en").await?;
        assert!(!queue.contains(&path));
        let list = browser_page(&app, ENFORCEMENT, rotated, "en").await?;
        assert!(list.contains(&path));
        let detail = browser_page(&app, &path, rotated, "en").await?;
        assert!(!detail.contains(r#"value="accepted""#));
        assert!(sqlx::query_scalar::<_, bool>(
            "SELECT revoked FROM support_sanction_export_revisions WHERE sanction_stream_id=$1 ORDER BY decision_revision DESC LIMIT 1"
        ).bind(game.stream).fetch_one(pool).await?);
        Ok(())
    }).await
}
