use crate::{
    sanctions::enforcement::{self, Intent, Profile, Profiles},
    tickets::StaffSupport,
};
use oteryn_admin::{
    rbac::{Authorizer, CheckContext},
    support::{Area, Backend, Command, Error, execute},
    web::PortalIdentity,
};
use serde_json::Value;
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn postgres_staff_appeal_revocation_is_atomic() -> TestResult {
    with_staff_workflow_db(appeal_revocation).await
}

#[tokio::test]
async fn postgres_game_appeal_totp_round_trip() -> TestResult {
    with_staff_workflow_db(game_appeal_totp_round_trip).await
}

async fn with_staff_workflow_db(
    test: impl for<'a> AsyncFnOnce(&'a PgPool) -> TestResult,
) -> TestResult {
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
    let result = test(&pool).await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}

async fn appeal_revocation(pool: &PgPool) -> TestResult {
    oteryn_db::migrate(pool).await?;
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

async fn game_appeal_timer(pool: &PgPool, operation: Uuid) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT reconcile_at_ms FROM support_character_enforcement_decisions WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(pool)
    .await
}

struct AppliedGameAppeal {
    stream: Uuid,
    operation: Uuid,
    starts: i64,
    ends: i64,
    command_digest: String,
}

async fn seed_gm_appeal(
    pool: &PgPool,
    staff: Uuid,
    owner: Uuid,
) -> Result<AppliedGameAppeal, Box<dyn std::error::Error>> {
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
    .bind(staff)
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
                actor: Some(staff),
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

    for (revision, state, code, stream_state, armed) in [
        (1, "ACCEPTED_PENDING", "PENDING_RUNTIME", "PENDING", None),
        (2, "APPLIED", "OK", "ACTIVE", Some(ends)),
    ] {
        let receipt = format!(
            concat!(
                r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","sanction_stream_id":"{}","#,
                r#""command_digest":"{}","receipt_revision":{},"state":"{}","result_code":"{}","#,
                r#""accepted_decision_revision":1,"stream_state":"{}","effective_until_ms":{},"#,
                r#""runtime_effect":"ONLINE_APPLIED","capability_revision":"enforcement.1","#,
                r#""recovery_generation":1,"decided_at_ms":{}}}"#,
            ),
            operation,
            stream,
            recorded.command_digest,
            revision,
            state,
            code,
            stream_state,
            ends,
            starts + 500,
        );
        enforcement::ingest_test_receipt(pool, receipt.as_bytes()).await?;
        assert_eq!(game_appeal_timer(pool, operation).await?, armed);
    }

    Ok(AppliedGameAppeal {
        stream,
        operation,
        starts,
        ends,
        command_digest: recorded.command_digest,
    })
}

async fn gm_appeal(
    pool: &PgPool,
    auth: &Authorizer<PortalIdentity>,
    context: CheckContext,
    owner: Uuid,
) -> TestResult {
    let AppliedGameAppeal {
        stream,
        operation,
        starts,
        ends,
        command_digest,
    } = seed_gm_appeal(pool, context.account, owner).await?;
    let timer = || game_appeal_timer(pool, operation);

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
        command_digest,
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

async fn game_appeal_totp_round_trip(pool: &PgPool) -> TestResult {
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
        response::Response,
    };
    use sha2::{Digest, Sha256};
    use totp_rs::{Algorithm, TOTP};
    use tower::ServiceExt;

    struct Browser<'a> {
        app: &'a Router,
        lang: &'a str,
        cookie: &'a str,
    }

    impl Browser<'_> {
        async fn get(&self, path: &str) -> Result<String, Box<dyn std::error::Error>> {
            let response = self.request("GET", path, "").await?;
            assert_eq!(response.status(), StatusCode::OK);
            body(response).await
        }

        async fn post(&self, path: &str, form: &str) -> Result<Response, axum::http::Error> {
            self.request("POST", path, form).await
        }

        async fn request(
            &self,
            method: &str,
            path: &str,
            form: &str,
        ) -> Result<Response, axum::http::Error> {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, "staff.test")
                .header(header::ORIGIN, "https://staff.test")
                .header(header::ACCEPT_LANGUAGE, self.lang)
                .header(header::COOKIE, self.cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form.to_owned()))?;
            Ok(match self.app.clone().oneshot(request).await {
                Ok(response) => response,
                Err(impossible) => match impossible {},
            })
        }
    }

    fn browser<'a>(app: &'a Router, lang: &'a str, cookie: &'a str) -> Browser<'a> {
        Browser { app, lang, cookie }
    }

    async fn body(response: Response) -> Result<String, Box<dyn std::error::Error>> {
        Ok(String::from_utf8(
            to_bytes(response.into_body(), 128_000).await?.to_vec(),
        )?)
    }

    async fn csrf(pool: &PgPool, cookie: &str) -> Result<String, Box<dyn std::error::Error>> {
        let (_, bearer) = cookie.split_once('=').ok_or("missing session bearer")?;
        Ok(
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(Sha256::digest(bearer.as_bytes()).to_vec())
                .fetch_one(pool)
                .await?,
        )
    }

    oteryn_db::migrate(pool).await?;
    let staff = Uuid::now_v7();
    let moderator = Uuid::now_v7();
    let game_only = Uuid::now_v7();
    let owner = Uuid::now_v7();
    let password = "game appeal fixture passphrase";
    let hash = oteryn_identity::password::hash(password)?;
    for id in [staff, moderator, game_only, owner] {
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
            VALUES($1,$2,$3,'active','en',now())",
        )
        .bind(id)
        .bind(format!("{id}@example.invalid"))
        .bind(&hash)
        .execute(pool)
        .await?;
    }
    for (actor, role) in [
        (staff, "moderator"),
        (staff, "game_master_senior"),
        (moderator, "moderator"),
        (game_only, "game_master_senior"),
    ] {
        sqlx::query(
            "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
        )
        .bind(actor)
        .bind(role)
        .execute(pool)
        .await?;
    }
    let secret = [27; 20];
    let mfa = oteryn_identity::mfa::Mfa::new(pool.clone(), [18; 32]);
    mfa.enroll_with_secret(staff, password, secret)
        .await?
        .ok_or("TOTP enrollment refused")?;
    // Install the staff browser fixture after enrollment so it preserves the
    // real encrypted secret and leaves its first TOTP counter unused.
    let (proof, cookie) = crate::test_staff::proof_with_cookie(pool, staff).await?;
    crate::test_staff::recent_password(pool, &cookie).await?;
    sqlx::query(
        "UPDATE web_sessions SET data=jsonb_set(data,'{admin_control_step_up}',
            jsonb_build_object('account',account_id,'step_up_at',
                floor(extract(epoch FROM clock_timestamp()))::bigint - 301))
         WHERE id_hash=$1",
    )
    .bind(proof.session_hash.as_slice())
    .execute(pool)
    .await?;
    let token = csrf(pool, &cookie).await?;
    let AppliedGameAppeal { stream, .. } = seed_gm_appeal(pool, staff, owner).await?;
    let build = |enabled, profiles: &str| {
        crate::tickets::configured_staff_router_from(pool.clone(), &|key| match key {
            "OTERYN_ADMIN_PANEL" => Some("true".into()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            "OTERYN_MFA_KEY" => Some("12".repeat(32)),
            "PORTAL_GAME_ENFORCEMENT_ENABLED" if enabled => Some("true".into()),
            "PORTAL_GAME_ENFORCEMENT_PROFILES" => Some(profiles.into()),
            "OTERYN_NOTIFY_UNSUBSCRIBE_KEY" => Some("f".repeat(32)),
            "OTERYN_NOTIFY_UNSUBSCRIBE_URL" => {
                Some("https://portal.example.test/unsubscribe".into())
            }
            _ => None,
        })
        .map(oteryn_admin::support::web::with_browser_deadline)
    };
    let app = build(true, r#"["MUTE"]"#)?;
    let root = "/admin/moderation/enforcement";
    let queue = format!("{root}/appeals");
    let detail = format!("{root}/{stream}");
    let confirmation = format!("{detail}/appeal-step-up");
    let accepts = r#"value="accepted""#;
    let rejects = r#"value="rejected""#;
    let version: i64 = sqlx::query_scalar("SELECT lock_version FROM sanctions WHERE id=$1")
        .bind(stream)
        .fetch_one(pool)
        .await?;
    let decide = |token: &str| {
        format!(
            "_csrf={token}&action=appeal&lock_version={version}&appeal_status=accepted&appeal_outcome=Reviewed+the+sanction",
        )
    };
    let code_form = |token: &str, code: &str| format!("_csrf={token}&code={code}");
    let durable = || async {
        sqlx::query_as::<_, (String, String, i64)>(
            "SELECT a.status,s.status,
                    (SELECT count(*) FROM support_enforcement_commands WHERE sanction_stream_id=s.id)
             FROM sanctions s JOIN support_appeal_workflows a ON a.sanction_id=s.id
             WHERE s.id=$1",
        ).bind(stream).fetch_one(pool).await
    };
    let pending = ("requested".to_owned(), "active".to_owned(), 1);

    let en = browser(&app, "en", &cookie);
    let pl = browser(&app, "pl", &cookie);
    assert!(en.get(&queue).await?.contains(&detail));
    for (client, label) in [(&en, "Fresh TOTP code"), (&pl, "Nowy kod TOTP")] {
        let page = client.get(&detail).await?;
        if !page.contains(&confirmation) {
            return Err(format!("expired Game appeal is missing its {label} form").into());
        }
        assert!(page.contains(label));
        assert!(page.contains(rejects));
        assert!(!page.contains(accepts));
    }

    for disabled in [build(false, r#"["MUTE"]"#)?, build(true, r#"["JAIL"]"#)?] {
        let client = browser(&disabled, "en", &cookie);
        let page = client.get(&detail).await?;
        assert!(!page.contains(&confirmation));
        assert!(!page.contains(accepts));
        assert!(page.contains(rejects));
        for (path, form) in [
            (&confirmation, code_form(&token, "123456")),
            (&detail, decide(&token)),
        ] {
            assert_eq!(
                client.post(path, &form).await?.status(),
                StatusCode::NOT_FOUND
            );
        }
    }

    for actor in [moderator, game_only] {
        let (_, other_cookie) = crate::test_staff::proof_with_cookie(pool, actor).await?;
        let other_token = csrf(pool, &other_cookie).await?;
        let client = browser(&app, "en", &other_cookie);
        if actor == moderator {
            let page = client.get(&detail).await?;
            assert!(!page.contains(&confirmation));
            assert!(!page.contains(accepts));
            assert!(page.contains(rejects));
        }
        assert_eq!(
            client
                .post(&confirmation, &code_form(&other_token, "123456"))
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            client.post(&detail, &decide(&other_token)).await?.status(),
            StatusCode::FORBIDDEN
        );
    }
    let expired = en.post(&detail, &decide(&token)).await?;
    assert_eq!(expired.status(), StatusCode::FORBIDDEN);
    assert!(body(expired).await?.contains(&detail));
    assert_eq!(durable().await?, pending);

    let code = TOTP::new(Algorithm::SHA1, 6, 1, 30, secret.to_vec())?.generate_current()?;
    assert_eq!(
        pl.post(&confirmation, &format!("code={code}"))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let bad_input = pl.post(&confirmation, &code_form(&token, "bad")).await?;
    assert_eq!(bad_input.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body(bad_input).await?.contains("Nowy kod TOTP"));

    let confirmed = en
        .post(
            &format!("{confirmation}?next=//example.invalid"),
            &code_form(&token, &code),
        )
        .await?;
    assert_eq!(confirmed.status(), StatusCode::SEE_OTHER);
    assert_eq!(confirmed.headers()[header::LOCATION], detail);
    let rotated = confirmed
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("no rotated cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("no cookie bearer")?;
    assert_ne!(rotated, cookie);
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE id_hash=$1)"
        )
        .bind(proof.session_hash.as_slice())
        .fetch_one(pool)
        .await?
    );
    assert_eq!(durable().await?, pending);

    // A newly constructed router can use the rotated session from PostgreSQL.
    let restarted = build(true, r#"["MUTE"]"#)?;
    let en = browser(&restarted, "en", rotated);
    let pl = browser(&restarted, "pl", rotated);
    let token = csrf(pool, rotated).await?;
    let page = pl.get(&detail).await?;
    assert!(page.contains(accepts));
    assert!(!page.contains(&confirmation));
    let replay = en.post(&confirmation, &code_form(&token, &code)).await?;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    assert!(body(replay).await?.contains("Try a fresh TOTP code"));
    assert_eq!(durable().await?, pending);

    sqlx::query(
        "ALTER TABLE audit_log ADD CONSTRAINT refuse_appeal
        CHECK (action <> 'support.enforcement_appeal_updated') NOT VALID",
    )
    .execute(pool)
    .await?;
    let acceptance = decide(&token);
    assert_eq!(
        en.post(&detail, &acceptance).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(durable().await?, pending);
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT refuse_appeal")
        .execute(pool)
        .await?;

    let (first, second) =
        tokio::join!(en.post(&detail, &acceptance), pl.post(&detail, &acceptance));
    let results = [first?.status(), second?.status()];
    assert!(results.contains(&StatusCode::SEE_OTHER), "{results:?}");
    assert!(results.contains(&StatusCode::CONFLICT), "{results:?}");
    assert_eq!(
        durable().await?,
        ("accepted".to_owned(), "revoked".to_owned(), 2)
    );

    let detail_page = en.get(&detail).await?;
    assert!(detail_page.contains("Appeal accepted"));
    assert!(detail_page.contains("Applied in Game"));
    assert!(!detail_page.contains(&confirmation));
    assert!(en.get(root).await?.contains("Appeal accepted"));
    assert!(!en.get(&queue).await?.contains(&detail));
    assert_eq!(
        en.post(&confirmation, &code_form(&token, &code))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );

    // Ordinary support staff can reject a Game appeal while the Game writer is disabled.
    let AppliedGameAppeal { stream, .. } = seed_gm_appeal(pool, staff, owner).await?;
    let (_, moderator_cookie) = crate::test_staff::proof_with_cookie(pool, moderator).await?;
    let rejection_token = csrf(pool, &moderator_cookie).await?;
    let disabled = build(false, r#"["MUTE"]"#)?;
    let rejection_version: i64 =
        sqlx::query_scalar("SELECT lock_version FROM sanctions WHERE id=$1")
            .bind(stream)
            .fetch_one(pool)
            .await?;
    let rejection = format!(
        "_csrf={rejection_token}&action=appeal&lock_version={rejection_version}&appeal_status=rejected&appeal_outcome=Sanction+upheld",
    );
    let response = browser(&disabled, "pl", &moderator_cookie)
        .post(&format!("{root}/{stream}"), &rejection)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let rejected: (String, String, i64) = sqlx::query_as(
        "SELECT a.status,s.status,
                (SELECT count(*) FROM support_enforcement_commands WHERE sanction_stream_id=s.id)
         FROM sanctions s JOIN support_appeal_workflows a ON a.sanction_id=s.id
         WHERE s.id=$1",
    )
    .bind(stream)
    .fetch_one(pool)
    .await?;
    assert_eq!(rejected, ("rejected".to_owned(), "active".to_owned(), 1));
    Ok(())
}
