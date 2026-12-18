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
    with_schema(appeal_revocation).await
}

#[tokio::test]
async fn postgres_restored_replacement_refusal_rearms_surviving_restriction() -> TestResult {
    with_schema(|pool| restored_replacement_refusal(pool, false)).await?;
    with_schema(|pool| restored_replacement_refusal(pool, true)).await
}

async fn with_schema<F>(run: impl FnOnce(PgPool) -> F) -> TestResult
where
    F: Future<Output = TestResult>,
{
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
    let result = run(pool.clone()).await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    result
}

async fn appeal_revocation(pool: PgPool) -> TestResult {
    let pool = &pool;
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
    postgres_staff_withdraw_pending_sanction(pool, &auth, context, reviewer, owner, &create)
        .await?;
    typed_appeals(pool, &auth, context, owner)
        .await
        .map_err(|error| format!("typed appeal: {error}"))?;
    gm_appeal(pool, &auth, context, owner)
        .await
        .map_err(|error| format!("GM appeal: {error}"))?;
    gm_appeal_without_game_hold(pool, &auth, context, owner)
        .await
        .map_err(|error| format!("GM appeal without a Game hold: {error}").into())
}

async fn postgres_staff_withdraw_pending_sanction(
    pool: &PgPool,
    auth: &Authorizer<PortalIdentity>,
    proposer: CheckContext,
    reviewer: CheckContext,
    owner: Uuid,
    create: &Command,
) -> TestResult {
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    let sanction = Uuid::now_v7();
    let backend = backend(pool, false)?;
    execute(pool, auth, &backend, proposer, sanction, 1, create).await?;
    let app = crate::tickets::configured_staff_router_from(
        pool.clone(),
        &|key| match key {
            "OTERYN_ADMIN_PANEL" | "OTERYN_ACCOUNT_MFA" => Some("true".into()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            "OTERYN_MFA_KEY" | "OTERYN_NOTIFY_UNSUBSCRIBE_KEY" => Some("07".repeat(32)),
            "OTERYN_NOTIFY_UNSUBSCRIBE_URL" => {
                Some("https://portal.example.test/unsubscribe".into())
            }
            _ => None,
        },
        false,
    )?;
    let path = format!("/admin/moderation/enforcement/{sanction}");
    let session = |actor| async move {
        let proof = crate::test_staff::proof(pool, actor).await?;
        let token = hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()));
        let csrf: String = sqlx::query_scalar(
            "UPDATE web_sessions SET id_hash=$1 WHERE id_hash=$2 RETURNING csrf_token",
        )
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(proof.session_hash.as_slice())
        .fetch_one(pool)
        .await?;
        Ok::<_, sqlx::Error>((format!("__Host-oteryn_session={token}"), csrf))
    };
    let (review_cookie, csrf) = session(reviewer.account).await?;
    let (owner_cookie, owner_csrf) = session(owner).await?;
    let response = app
        .clone()
        .oneshot(
            Request::get(&path)
                .header("host", "staff.test")
                .header("cookie", &review_cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    assert!(html.contains("name=\"action\" value=\"withdraw_sanction\""));

    let post = |app: Router, cookie: &str, csrf: &str, action: &str, revision| {
        let request = Request::post(&path)
            .header("host", "staff.test")
            .header("cookie", cookie)
            .header("origin", "https://staff.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&action={action}&lock_version={revision}"
            )));
        async move { Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request?).await?.status()) }
    };
    assert_eq!(
        post(
            app.clone(),
            &owner_cookie,
            &owner_csrf,
            "withdraw_sanction",
            1
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(app.clone(), &review_cookie, &csrf, "withdraw_sanction", 2).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(app.clone(), &review_cookie, &csrf, "withdraw_sanction", 1).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(app.clone(), &review_cookie, &csrf, "approve_sanction", 2).await?,
        StatusCode::CONFLICT
    );
    for route in ["/admin/moderation/enforcement", &path] {
        let response = app
            .clone()
            .oneshot(
                Request::get(route)
                    .header("host", "staff.test")
                    .header("cookie", &review_cookie)
                    .header("accept-language", "en")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(html.contains("Withdrawn"));
        assert!(!html.contains("name=\"action\" value=\"approve_sanction\""));
        assert!(!html.contains("name=\"action\" value=\"withdraw_sanction\""));
    }
    let appeal = crate::appeals::router(pool.clone(), "https://staff.test")
        .oneshot(
            Request::post(format!("/en/account/sanctions/{sanction}/appeal"))
                .header("host", "staff.test")
                .header("cookie", owner_cookie)
                .header("origin", "https://staff.test")
                .header("content-type", "application/x-www-form-urlencoded")
                .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                    [127, 0, 0, 1],
                    1234,
                ))))
                .body(Body::from(format!(
                    "_csrf={owner_csrf}&version=2&message=Appeal"
                )))?,
        )
        .await?;
    assert_eq!(appeal.status(), StatusCode::NOT_FOUND);
    let state: (String, i64, Option<Uuid>, bool, bool) = sqlx::query_as(
        "SELECT status,lock_version,approved_by,
                EXISTS(SELECT FROM support_sanction_export_revisions WHERE sanction_stream_id=$1),
                EXISTS(SELECT FROM support_appeal_workflows WHERE sanction_id=$1)
         FROM sanctions WHERE id=$1",
    )
    .bind(sanction)
    .fetch_one(pool)
    .await?;
    assert_eq!(state, ("revoked".into(), 2, None, false, false));
    let audit: (Option<Uuid>, String, String) = sqlx::query_as(
        "SELECT actor,before->>'status',after->>'status' FROM audit_log
         WHERE target=$1 AND action='support.enforcement_withdrawn'",
    )
    .bind(sanction.to_string())
    .fetch_one(pool)
    .await?;
    assert_eq!(
        audit,
        (Some(reviewer.account), "pending".into(), "revoked".into())
    );
    Ok(())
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

#[tokio::test]
async fn postgres_configured_character_issuance_and_typed_appeals() -> TestResult {
    with_schema(|pool| async move {
        oteryn_db::migrate(&pool).await?;
        character_issuance_and_appeals(&pool).await
    })
    .await
}

async fn character_issuance_and_appeals(pool: &PgPool) -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use oteryn_admin::support::{GameSanction, GameSanctionIssuer, GameSanctionProfile};
    use std::num::NonZeroU16;
    use tower::ServiceExt;

    let staff = Uuid::now_v7();
    let owner = Uuid::now_v7();
    let character = Uuid::now_v7();
    let world = Uuid::now_v7();
    for id in [staff, owner] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'fixture','active','en',now())")
            .bind(id).bind(format!("{id}@example.invalid")).execute(pool).await?;
    }
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'")
        .bind(staff).execute(pool).await?;
    let (proof, staff_cookie) = crate::test_staff::proof_with_cookie(pool, staff).await?;
    let (_, owner_cookie) = crate::test_staff::proof_with_cookie(pool, owner).await?;
    crate::test_staff::recent_password(pool, &staff_cookie).await?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='fixture',complete_through=$1,observed_at=$1 WHERE id=1")
        .bind(now).execute(pool).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'fixture','1','1',$2,decode(repeat('00',32),'hex'))")
        .bind(owner).bind(now).execute(pool).await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Appeal Fixture','AVAILABLE')")
        .bind(owner).bind(character).bind(world).execute(pool).await?;
    sqlx::query("INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at) VALUES($1,$2,$3,1,1,1,1,1,now()-interval '1 hour')")
        .bind(character).bind(owner).bind(world).execute(pool).await?;

    let context = CheckContext {
        account: staff,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(proof),
    };
    let operation = Uuid::now_v7();
    let sanction = GameSanction {
        profile: GameSanctionProfile::Mute,
        target: owner,
        character,
        reason_code: NonZeroU16::MIN,
        public_reason: "Chat moderation".into(),
        moderator_notes: "Staff-only moderation note".into(),
        effective_at: now - 1,
        expires_at: now + 600,
    };
    let mut tx = pool.begin().await?;
    let notifications = std::sync::Arc::new(oteryn_notify::Notifications {
        pool: pool.clone(),
        accounts: std::sync::Arc::new(oteryn_notify::DenyAccounts),
        unsubscribe: oteryn_notify::Unsubscribe::new(
            vec![1; 32],
            "https://portal.example.test/unsubscribe".into(),
        )
        .map_err(|error| error.to_string())?,
    });
    let issuer = |profiles| {
        enforcement::StaffIssuer::configured_from(
            pool.clone(),
            profiles,
            notifications.clone(),
            &|key| (key == "PORTAL_GAME_ENFORCEMENT_POLICY_REVISION").then(|| "1".into()),
        )
        .ok_or("staff issuer unavailable")
    };
    let disabled = issuer(Profiles::default())?;
    assert_eq!(
        disabled.issue(&mut tx, context, operation, &sanction).await,
        Err(Error::NotFound)
    );
    let issuer = issuer(Profiles::parse(Some(r#"["MUTE"]"#))?)?;
    enforcement::lock_ownership(&mut tx)
        .await
        .map_err(|error| format!("character ownership fence: {error:?}"))?;
    issuer.issue(&mut tx, context, operation, &sanction).await?;
    tx.commit().await?;
    let (stream, digest): (Uuid, String) = sqlx::query_as(
        "SELECT sanction_stream_id,command_digest FROM support_enforcement_commands WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(pool)
    .await?;
    for (revision, state, code, accepted, stream_state, until) in [
        (
            1,
            "ACCEPTED_PENDING",
            "PENDING_RUNTIME",
            1,
            "PENDING",
            Some((now + 600) * 1000),
        ),
        (2, "REJECTED", "TARGET_NOT_APPLICABLE", 0, "NONE", None),
    ] {
        let receipt = format!(
            concat!(
                r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","sanction_stream_id":"{}","#,
                r#""command_digest":"{}","receipt_revision":{},"state":"{}","result_code":"{}","#,
                r#""accepted_decision_revision":{},"stream_state":"{}","effective_until_ms":{},"#,
                r#""runtime_effect":"NONE","capability_revision":"enforcement.1","recovery_generation":1,"decided_at_ms":{}}}"#,
            ),
            operation,
            stream,
            digest,
            revision,
            state,
            code,
            accepted,
            stream_state,
            serde_json::to_string(&until)?,
            now * 1000 + revision,
        );
        enforcement::ingest_test_receipt(pool, receipt.as_bytes()).await?;
    }

    let app = crate::appeals::router(pool.clone(), "https://portal.example.test");
    let history = "/en/account/sanctions";
    let detail = format!("{history}/{stream}");
    let get = |path: &str, cookie: &str| {
        let app = app.clone();
        let request = Request::get(path)
            .header("cookie", cookie)
            .body(Body::empty());
        async move { Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request?).await?) }
    };
    assert_eq!(
        get(&detail, &staff_cookie).await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&format!("{history}/{}", Uuid::nil()), &owner_cookie)
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    for path in [history, detail.as_str()] {
        let page = get(path, &owner_cookie).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(page.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains("<dt>Latest Game command</dt><dd>Rejected by Game</dd>"));
        assert!(html.contains("<dt>Platform decision</dt><dd>Active</dd>"));
        assert!(html.contains("<dt>Type</dt><dd>Mute</dd>"));
        assert!(html.contains(&format!("<dt>Character</dt><dd>{character}</dd>")));
        assert!(!html.contains("Staff-only moderation note"));
    }
    Ok(())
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
        let should_revoke = issue;
        let configured = backend(pool, enabled)?;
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

        let rows = configured.list(Area::Enforcement, 1).await?;
        assert_eq!(rows.first().map(|row| row.id), Some(stream));
        assert_eq!(rows[0].appeal_status.as_deref(), Some("requested"));
        let detail = configured.load(Area::Enforcement, stream, None).await?;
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
        if issue && !enabled {
            assert_eq!(
                execute(
                    pool,
                    auth,
                    &configured,
                    context,
                    stream,
                    detail.version,
                    command
                )
                .await,
                Err(Error::Unavailable)
            );
            let unchanged = configured.load(Area::Enforcement, stream, None).await?;
            assert_eq!(unchanged.version, detail.version);
            assert_eq!(unchanged.status, "active");
            assert_eq!(unchanged.appeal_status.as_deref(), Some("requested"));
        }
        let backend = backend(pool, issue || enabled)?;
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
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE support_enforcement_commands ADD CONSTRAINT fixture_reject_revoke
                 CHECK (sanction_stream_id <> '{stream}'::uuid OR intent <> 'REVOKE')"
            )))
            .execute(pool)
            .await?;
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
        assert_eq!(commands.len(), usize::from(issue));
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
    .bind(context.account)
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
                actor: Some(context.account),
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

    let timer = || async {
        sqlx::query_scalar::<_, Option<i64>>(
            "SELECT reconcile_at_ms FROM support_character_enforcement_decisions WHERE operation_id=$1",
        ).bind(operation).fetch_one(pool).await
    };
    assert_eq!(timer().await?, Some(ends));
    let game_appeal = || async {
        let (_, game) = backend(pool, true)?.load_enforcement(stream, None).await?;
        Ok::<_, Box<dyn std::error::Error>>(
            game.ok_or("character enforcement missing")?.game_appeal,
        )
    };
    let awaiting = Some(oteryn_admin::support::GameAppeal::AwaitingResult);
    assert_eq!(game_appeal().await?, awaiting);
    assert_eq!(timer().await?, Some(ends));
    for (revision, state, code, stream_state) in [
        (1, "ACCEPTED_PENDING", "PENDING_RUNTIME", "PENDING"),
        (2, "APPLIED", "OK", "ACTIVE"),
    ] {
        if revision == 2 {
            assert_eq!(game_appeal().await?, awaiting);
        }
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
        assert_eq!(timer().await?, Some(ends));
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
    // The staff page offers acceptance only when the Game transaction can accept it.
    let (_, disabled_game) = inactive.load_enforcement(stream, None).await?;
    assert_eq!(
        disabled_game
            .ok_or("character enforcement missing")?
            .game_appeal,
        Some(oteryn_admin::support::GameAppeal::ProfileDisabled)
    );
    let (pending, pending_game) = active.load_enforcement(stream, None).await?;
    assert_eq!(pending.appeal_status.as_deref(), Some("requested"));
    assert_eq!(pending.status, "active");
    let pending_game = pending_game.ok_or("character enforcement missing")?;
    assert_eq!(
        pending_game.game_appeal,
        Some(oteryn_admin::support::GameAppeal::Ready)
    );
    let pending_game = Some(pending_game);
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
        recorded.command_digest,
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

/// A disabled Game profile does not block accepting an appeal for a sanction
/// that Game never applied, because there is nothing for Game to revoke.
async fn gm_appeal_without_game_hold(
    pool: &PgPool,
    auth: &Authorizer<PortalIdentity>,
    context: CheckContext,
    owner: Uuid,
) -> TestResult {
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
    .bind(context.account)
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
                actor: Some(context.account),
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
    // Game refused the command, so it holds no restriction for this stream.
    // The earlier GM appeal scenario restored Game to recovery generation 2.
    for (revision, state, code, accepted, stream_state, until) in [
        (
            1,
            "ACCEPTED_PENDING",
            "PENDING_RUNTIME",
            1,
            "PENDING",
            Some(ends),
        ),
        (2, "REJECTED", "TARGET_NOT_APPLICABLE", 0, "NONE", None),
    ] {
        let receipt = format!(
            concat!(
                r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","sanction_stream_id":"{}","#,
                r#""command_digest":"{}","receipt_revision":{},"state":"{}","result_code":"{}","#,
                r#""accepted_decision_revision":{},"stream_state":"{}","effective_until_ms":{},"#,
                r#""runtime_effect":"NONE","capability_revision":"enforcement.1","recovery_generation":2,"decided_at_ms":{}}}"#,
            ),
            operation,
            stream,
            recorded.command_digest,
            revision,
            state,
            code,
            accepted,
            stream_state,
            serde_json::to_string(&until)?,
            starts + 500 + revision,
        );
        enforcement::ingest_test_receipt(pool, receipt.as_bytes())
            .await
            .map_err(|error| format!("receipt {revision}: {error}"))?;
    }

    // Settle the earlier scenario's restore so its fence no longer applies.
    sqlx::query(
        "UPDATE character_restore_notices SET acknowledged_at=now() WHERE acknowledged_at IS NULL",
    )
    .execute(pool)
    .await?;
    let inactive = backend(pool, false)?;
    let (pending, game) = inactive
        .load_enforcement(stream, None)
        .await
        .map_err(|error| format!("staff page: {error}"))?;
    assert_eq!(
        game.ok_or("character enforcement missing")?.game_appeal,
        Some(oteryn_admin::support::GameAppeal::Ready)
    );
    let accept = Command::Appeal {
        appeal_status: "accepted".into(),
        appeal_outcome: "Review confirmed the restriction should be lifted".into(),
    };
    execute(
        pool,
        auth,
        &inactive,
        context,
        stream,
        pending.version,
        &accept,
    )
    .await
    .map_err(|error| format!("accept: {error}"))?;
    let (accepted, _) = inactive.load_enforcement(stream, None).await?;
    assert_eq!(accepted.appeal_status.as_deref(), Some("accepted"));
    assert_eq!(accepted.status, "revoked");
    let commands: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM support_enforcement_commands WHERE sanction_stream_id=$1",
    )
    .bind(stream)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        commands, 1,
        "no revocation is sent for a stream Game does not hold"
    );
    Ok(())
}

async fn restored_replacement_refusal(pool: PgPool, upgrade_after_refusal: bool) -> TestResult {
    use oteryn_db::outbox::Cleanup;

    if upgrade_after_refusal {
        oteryn_db::MIGRATOR.run_to(20261202103000, &pool).await?;
    } else {
        oteryn_db::migrate(&pool).await?;
    }
    let staff = Uuid::now_v7();
    let owner = Uuid::now_v7();
    for id in [staff, owner] {
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
                     VALUES($1,$2,'fixture','active','en',now())",
        )
        .bind(id)
        .bind(format!("{id}@example.invalid"))
        .execute(&pool)
        .await?;
    }
    let stream = Uuid::now_v7();
    let character = Uuid::now_v7();
    let ends = time::OffsetDateTime::now_utc().unix_timestamp() * 1000 - 60_000;
    let starts = ends - 3_600_000;
    sqlx::query(
        "INSERT INTO sanctions(id,account_id,category,status,public_reason,effective_at,expires_at,
                               created_by,enforcement_profile,enforcement_character_id)
         VALUES($1,$2,'restriction','active','Chat conduct',to_timestamp($3::bigint/1000),
                to_timestamp($4::bigint/1000),$5,'MUTE',$6)",
    )
    .bind(stream)
    .bind(owner)
    .bind(starts)
    .bind(ends)
    .bind(staff)
    .bind(character)
    .execute(&pool)
    .await?;
    let profiles = Profiles::parse(Some(r#"["MUTE"]"#))?;
    let receipt = |operation,
                   digest: &str,
                   state,
                   code,
                   accepted,
                   stream_state,
                   until: String,
                   runtime,
                   generation| {
        format!(
            concat!(
                r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{0}","sanction_stream_id":"{1}","#,
                r#""command_digest":"{2}","receipt_revision":1,"state":"{3}","result_code":"{4}","#,
                r#""accepted_decision_revision":{5},"stream_state":"{6}","effective_until_ms":{7},"#,
                r#""runtime_effect":"{8}","capability_revision":"enforcement.1","recovery_generation":{9},"decided_at_ms":{10}}}"#,
            ),
            operation,
            stream,
            digest,
            state,
            code,
            accepted,
            stream_state,
            until,
            runtime,
            generation,
            starts + 500,
        )
    };
    let mut operations = Vec::new();
    for (revision, intent, prior, expiry, state, generation) in [
        (1, Intent::Apply, None, ends, "APPLIED", 1),
        (2, Intent::Replace, Some(1), ends + 1_000, "REPLACED", 2),
    ] {
        let operation = Uuid::now_v7();
        let mut tx = pool.begin().await?;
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
        let command = enforcement::Command {
            operation_id: operation,
            sanction_stream_id: stream,
            intent,
            profile: Profile::Mute,
            decision_revision: revision,
            prior_decision_revision: prior,
            policy_revision: 9,
            account_id: owner,
            character_id: character,
            effective_at_ms: Some(starts),
            expires_at_ms: Some(expiry),
            reason_code: Some(7),
            decided_at_ms: starts,
            audit_ref,
            correlation_id: operation,
        };
        enforcement::persist_typed_decision(&mut tx, &command).await?;
        let recorded = enforcement::record(&mut tx, &profiles, &command)
            .await?
            .ok_or("command not published")?;
        tx.commit().await?;
        let body = receipt(
            operation,
            &recorded.command_digest,
            state,
            "OK",
            revision,
            "ACTIVE",
            expiry.to_string(),
            "ONLINE_APPLIED",
            generation,
        );
        enforcement::ingest_test_receipt(&pool, body.as_bytes()).await?;
        operations.push((operation, recorded.command_digest));
    }
    let timers = || {
        sqlx::query_as::<_, (Option<i64>, Option<Uuid>)>(
            "SELECT reconcile_at_ms,expiry_blocked_by FROM support_character_enforcement_decisions
             WHERE sanction_id=$1 ORDER BY decision_revision",
        )
        .bind(stream)
        .fetch_all(&pool)
    };
    assert_eq!(timers().await?, [(None, None), (Some(ends + 1_000), None)]);

    let event = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO character_restore_notices
        (restore_event_id,notice_json,new_recovery_generation) VALUES($1,$2,'00000000000000000003')")
        .bind(event)
        .bind(format!(
            r#"{{"contract_version":1,"operation":"PublishGameRestoreNoticeV1","source_authority":"oteryn-game/restore","restore_event_id":"{event}","restored_generation":"2","new_recovery_generation":"3","restore_point":"1792757050","backup_label":"timer-test"}}"#
        ))
        .execute(&mut *tx).await?;
    assert_eq!(enforcement::reopen_in_tx(&mut tx, event, 2, 3).await?, 1);
    tx.commit().await?;

    let (replacement, digest) = &operations[1];
    let body = receipt(
        *replacement,
        digest,
        "REJECTED",
        "TARGET_NOT_APPLICABLE",
        0,
        "NONE",
        "null".into(),
        "NONE",
        3,
    );
    enforcement::ingest_test_receipt(&pool, body.as_bytes()).await?;
    if upgrade_after_refusal {
        assert_eq!(timers().await?, [(None, None), (None, None)]);
        oteryn_db::migrate(&pool).await?;
    }
    assert_eq!(timers().await?, [(Some(ends), None), (None, None)]);
    sqlx::query("UPDATE character_restore_notices SET acknowledged_at=clock_timestamp() WHERE restore_event_id=$1")
        .bind(event)
        .execute(&pool)
        .await?;
    let due = enforcement::Expiry::new(pool.clone(), profiles);
    due.clean().await.map_err(std::io::Error::other)?;
    assert_eq!(timers().await?, [(None, Some(*replacement)), (None, None)]);
    // A repair also preserves the block recorded by the due scan.
    sqlx::query("SELECT support_rearm_enforcement_timer($1)")
        .bind(stream)
        .execute(&pool)
        .await?;
    assert_eq!(timers().await?, [(None, Some(*replacement)), (None, None)]);
    Ok(())
}
