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
    let result = appeal_revocation(&pool).await;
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
    postgres_staff_withdraw_pending_sanction(pool, &auth, context, reviewer, owner, &create)
        .await?;
    typed_appeals(pool, &auth, context, owner).await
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
        let token = format!("{:x}", Sha256::digest(Uuid::now_v7().as_bytes()));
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
