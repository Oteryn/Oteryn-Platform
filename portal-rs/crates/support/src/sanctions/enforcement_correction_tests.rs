use super::*;
use crate::sanctions::{EnforcementAction, EnforcementTarget, EnforcementTerms, Features, Service};
use oteryn_admin::{console::enforcement::Reason, rbac::CheckContext};
use sqlx::postgres::PgPoolOptions;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[tokio::test]
async fn postgres_console_corrects_existing_typed_enforcement() -> TestResult {
    with_schema(exercise_corrections).await
}

#[tokio::test]
async fn postgres_console_revoke_keeps_staff_policy_revision() -> TestResult {
    with_schema(revoke_staff_sanction).await
}

#[tokio::test]
async fn postgres_console_step_up_expiry_wins_over_publication_timeout() -> TestResult {
    with_schema(expire_step_up_during_publication).await
}

async fn expire_step_up_during_publication(pool: &PgPool) -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use oteryn_admin::console::enforcement::configured_router_from;
    use tower::ServiceExt;

    let (actor, target, world) = character_fixture(pool, "game_master_senior").await?;
    sqlx::query(
        "INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,
            character_revision,from_projection_revision,to_projection_revision,projection_epoch,
            recovery_generation,accepted_at) VALUES($1,$2,$3,1,1,1,1,1,now()-interval '1 hour')",
    )
    .bind(target.character)
    .bind(target.account)
    .bind(world)
    .execute(pool)
    .await?;
    let (proof, cookie) = crate::test_staff::proof_with_cookie(pool, actor).await?;
    let set_step_up_age = |age: i64| async move {
        sqlx::query_scalar::<_, i64>(
            "UPDATE web_sessions SET data=jsonb_set(data,'{admin_control_step_up}',
                jsonb_build_object('account',account_id,'step_up_at',
                    floor(extract(epoch FROM clock_timestamp()))::bigint-$2))
             WHERE id_hash=$1
             RETURNING (data#>>'{admin_control_step_up,step_up_at}')::bigint+300",
        )
        .bind(proof.session_hash.as_slice())
        .bind(age)
        .fetch_one(pool)
        .await
    };
    set_step_up_age(0).await?;
    let app = configured_router_from(
        pool.clone(),
        BrowserJournal {
            profiles: Profiles::parse(Some(r#"["MUTE"]"#))?,
            exchange_available: true,
            authority: Some("game".into()),
        },
        &|key| match key {
            "OTERYN_ADMIN_CONSOLE" | "OTERYN_ADMIN_PANEL" | "OTERYN_ACCOUNT_MFA" => {
                Some("true".into())
            }
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            "OTERYN_MFA_KEY" => Some("07".repeat(32)),
            _ => None,
        },
    )?;
    let path = format!(
        "/admin/console/enforcement?lang=en&character={}",
        target.character
    );
    let page = app
        .clone()
        .oneshot(
            Request::get(&path)
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(page.into_body(), 128 * 1024).await?.to_vec())?;
    let field = |name: &str| {
        html.split_once(&format!("name=\"{name}\" value=\""))
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(value, _)| value)
            .ok_or("missing enforcement form field")
    };
    let operation: Uuid = field("operation")?.parse()?;
    let body = serde_urlencoded::to_string([
        ("_csrf", field("_csrf")?),
        ("profile", "MUTE"),
        ("intent", "apply"),
        ("operation", field("operation")?),
        ("proof", field("proof")?),
        ("version", field("version")?),
        ("minutes", "15"),
        ("reason", "disruptive_behavior"),
    ])?;
    let post = || {
        Request::post(&path)
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body.clone()))
    };

    let mut locker = pool.begin().await?;
    lock_publication(&mut locker).await?;
    let blocker = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *locker)
        .await?;
    // The proof is current at admission and expires before the three-second
    // mutation lock timeout. Keep the counter locked until the POST returns.
    let request = post()?;
    let deadline = set_step_up_age(298).await?;
    let response =
        async { Ok::<_, Box<dyn std::error::Error>>(app.clone().oneshot(request).await?) };
    let waiting = super::enforcement_tests::wait_for_waiter(
        pool,
        blocker,
        "SELECT 1 FROM support_enforcement_counter WHERE singleton FOR UPDATE",
    );
    let (response, _) = tokio::try_join!(response, waiting)?;
    locker.rollback().await?;
    assert!(database_now(&mut pool.begin().await?).await? >= deadline * 1000);
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    assert!(html.contains("Confirm with a fresh TOTP code"));

    let mut locker = pool.begin().await?;
    sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR UPDATE")
        .execute(&mut *locker)
        .await?;
    let expired = app.clone().oneshot(post()?).await?;
    assert_eq!(expired.status(), StatusCode::FORBIDDEN);
    set_step_up_age(0).await?;
    let current = app.clone().oneshot(post()?).await?;
    assert_eq!(current.status(), StatusCode::SERVICE_UNAVAILABLE);
    locker.rollback().await?;

    let wrote: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM support_enforcement_commands WHERE operation_id=$1)
             OR EXISTS (SELECT 1 FROM audit_log WHERE request_id=$1)",
    )
    .bind(operation)
    .fetch_one(pool)
    .await?;
    assert!(!wrote);
    assert_eq!(app.oneshot(post()?).await?.status(), StatusCode::SEE_OTHER);
    Ok(())
}

async fn with_schema(run: impl AsyncFnOnce(&PgPool) -> TestResult) -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("typed_corrections_{}", Uuid::now_v7().simple());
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
    let result = run(&pool).await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}

async fn character_fixture(pool: &PgPool, role: &str) -> TestResult<(Uuid, Target, Uuid)> {
    oteryn_db::migrate(pool).await?;
    let actor = Uuid::now_v7();
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    for id in [actor, account] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'fixture','active','en',now())")
            .bind(id).bind(format!("{id}@example.invalid")).execute(pool).await?;
    }
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
    )
    .bind(actor)
    .bind(role)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='game',complete_through=extract(epoch FROM clock_timestamp())::bigint,observed_at=extract(epoch FROM clock_timestamp())::bigint WHERE id=1")
        .execute(pool).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES ($1,'game','1','1',0,decode(repeat('00',32),'hex'))")
        .bind(account).execute(pool).await?;
    let world = Uuid::now_v7();
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Test Character','AVAILABLE')")
        .bind(account).bind(character).bind(world).execute(pool).await?;
    Ok((
        actor,
        Target {
            account,
            character,
            name: "Test Character".into(),
        },
        world,
    ))
}

async fn revoke_staff_sanction(pool: &PgPool) -> TestResult {
    use oteryn_admin::support::{GameSanction, GameSanctionIssuer, GameSanctionProfile};
    use std::num::NonZeroU16;

    let (actor, target, world) = character_fixture(pool, "game_master_senior").await?;
    sqlx::query("INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at) VALUES($1,$2,$3,1,1,1,1,1,now()-interval '1 hour')")
        .bind(target.character).bind(target.account).bind(world).execute(pool).await?;
    let (proof, cookie) = crate::test_staff::proof_with_cookie(pool, actor).await?;
    crate::test_staff::recent_password(pool, &cookie).await?;
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(proof),
    };
    let profiles = Profiles::parse(Some(r#"["MUTE"]"#))?;
    let issuer = StaffIssuer::configured_from(
        pool.clone(),
        profiles,
        Arc::new(oteryn_notify::Notifications {
            pool: pool.clone(),
            accounts: Arc::new(oteryn_notify::DenyAccounts),
            unsubscribe: oteryn_notify::Unsubscribe::new(
                vec![1; 32],
                "https://portal.example.test/unsubscribe".into(),
            )
            .map_err(|error| error.to_string())?,
        }),
        &|key| (key == "PORTAL_GAME_ENFORCEMENT_POLICY_REVISION").then(|| "7".into()),
    )
    .ok_or("staff issuer unavailable")?;
    let apply = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    lock_ownership(&mut tx)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let now = database_now(&mut tx).await? / 1000;
    issuer
        .issue(
            &mut tx,
            context,
            apply,
            &GameSanction {
                profile: GameSanctionProfile::Mute,
                target: target.account,
                character: target.character,
                reason_code: NonZeroU16::MIN,
                public_reason: "Chat moderation".into(),
                moderator_notes: String::new(),
                effective_at: now - 1,
                expires_at: now + 600,
            },
        )
        .await?;
    tx.commit().await?;

    let (stream, position, policy_revision): (Uuid, i64, i64) = sqlx::query_as(
        "SELECT sanction_stream_id,position,(convert_from(command,'UTF8')::jsonb->>'policy_revision')::bigint
         FROM support_enforcement_commands WHERE operation_id=$1",
    ).bind(apply).fetch_one(pool).await?;
    assert_eq!(policy_revision, 7);
    store_active_receipt(pool, stream, 1, 1, "APPLIED", "OK").await?;

    let browser = BrowserJournal {
        profiles,
        exchange_available: true,
        authority: Some("game".into()),
    };
    let revoke = Uuid::now_v7();
    submit(
        &browser,
        pool,
        &target,
        Decision {
            actor,
            profile: BrowserProfile::Mute,
            action: Action::Revoke,
            operation: revoke,
            version: position,
            minutes: None,
            reason: Reason::DisruptiveBehavior,
        },
    )
    .await?;
    let correction_policy_revision: i64 = sqlx::query_scalar(
        "SELECT (convert_from(command,'UTF8')::jsonb->>'policy_revision')::bigint
         FROM support_enforcement_commands WHERE operation_id=$1 AND sanction_stream_id=$2 AND intent='REVOKE'",
    ).bind(revoke).bind(stream).fetch_one(pool).await?;
    assert_eq!(correction_policy_revision, 7);
    Ok(())
}

async fn exercise_corrections(pool: &PgPool) -> TestResult {
    let (actor, target, _) = character_fixture(pool, "moderator").await?;
    let Target {
        account, character, ..
    } = target;
    let profiles = Profiles::parse(Some(r#"["MUTE"]"#))?;
    let service = Service::new(
        pool.clone(),
        Features {
            sanctions: true,
            game_access: true,
        },
    )
    .with_enforcement_profiles(profiles);
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(crate::test_staff::proof(pool, actor).await?),
    };
    let mut tx = pool.begin().await?;
    let now = database_now(&mut tx).await?;
    tx.commit().await?;
    let terms = EnforcementTerms {
        effective_at_ms: now,
        expires_at_ms: now + 600_000,
        reason_code: 7,
        public_reason: "Disruptive behavior",
        policy_revision: 9,
    };
    let current = service
        .decide_enforcement(
            context,
            Uuid::now_v7(),
            EnforcementAction::Apply {
                target: EnforcementTarget {
                    account,
                    character,
                    profile: Profile::Mute,
                },
                terms,
            },
        )
        .await?;
    let stream = current.sanction_stream_id;
    store_active_receipt(pool, stream, 1, 1, "APPLIED", "OK").await?;

    let browser = BrowserJournal {
        profiles,
        exchange_available: true,
        authority: Some("game".into()),
    };
    let profile = BrowserProfile::Mute;
    let mut tx = pool.begin().await?;
    let restrictions = browser
        .restrictions(&mut tx, &target)
        .await
        .map_err(|err| format!("{err:?}"))?;
    let mute = restrictions
        .iter()
        .find(|row| row.profile.name() == profile.name())
        .ok_or("missing mute")?;
    assert_eq!(mute.actions, &[Action::Replace, Action::Revoke]);
    let apply_position = mute.version;
    let replace = Uuid::now_v7();
    let replacement = |operation, version, reason| Decision {
        actor,
        profile,
        action: Action::Replace,
        operation,
        version,
        minutes: Some(20),
        reason,
    };
    let revoke = Uuid::now_v7();
    let revocation = |version| Decision {
        actor,
        profile,
        action: Action::Revoke,
        operation: revoke,
        version,
        minutes: None,
        reason: Reason::DisruptiveBehavior,
    };
    assert!(matches!(
        browser
            .submit(
                &mut tx,
                &target,
                replacement(replace, apply_position - 1, Reason::RuleViolation)
            )
            .await,
        Err(BrowserError::Conflict)
    ));
    let invalid = Decision {
        minutes: Some(0),
        ..replacement(replace, apply_position, Reason::RuleViolation)
    };
    assert!(matches!(
        browser.submit(&mut tx, &target, invalid).await,
        Err(BrowserError::BadInput)
    ));
    tx.rollback().await?;

    submit(
        &browser,
        pool,
        &target,
        replacement(replace, apply_position, Reason::RuleViolation),
    )
    .await?;
    submit(
        &browser,
        pool,
        &target,
        replacement(replace, apply_position, Reason::RuleViolation),
    )
    .await?;
    let mut tx = pool.begin().await?;
    assert!(matches!(
        browser
            .submit(
                &mut tx,
                &target,
                replacement(replace, apply_position, Reason::DisruptiveBehavior)
            )
            .await,
        Err(BrowserError::Conflict)
    ));
    tx.rollback().await?;

    // A refusal leaves Game on revision 1 even though the typed decision advanced to 2.
    store_active_receipt(pool, stream, 2, 1, "REJECTED", "STALE_REVISION").await?;
    let replace_position = sqlx::query_scalar(
        "SELECT position FROM support_enforcement_commands WHERE operation_id=$1",
    )
    .bind(replace)
    .fetch_one(pool)
    .await?;
    let disabled = BrowserJournal {
        profiles: Profiles::default(),
        exchange_available: true,
        authority: browser.authority.clone(),
    };
    let mut tx = pool.begin().await?;
    assert!(
        disabled
            .restrictions(&mut tx, &target)
            .await
            .map_err(|err| format!("{err:?}"))?
            .iter()
            .all(|row| row.actions.is_empty())
    );
    assert!(matches!(
        disabled
            .submit(&mut tx, &target, revocation(replace_position))
            .await,
        Err(BrowserError::Unavailable)
    ));
    tx.rollback().await?;

    let edit = oteryn_admin::support::Command::CharacterSanction {
        create: false,
        status: "active".into(),
        target: account,
        character_id: character,
        profile: oteryn_admin::support::EnforcementProfile::Mute,
        reason_code: None,
        public_reason: terms.public_reason.into(),
        moderator_notes: String::new(),
        effective_at: terms.effective_at_ms / 1_000,
        expires_at: terms.expires_at_ms / 1_000,
    };
    let unavailable = service
        .clone()
        .with_enforcement_profiles(Profiles::default());
    let mut tx = pool.begin().await?;
    assert!(matches!(
        unavailable
            .staff_update_typed(&mut tx, context, (stream, 2), 1, &edit)
            .await,
        Err(crate::sanctions::Error::Unavailable)
    ));
    tx.rollback().await?;

    // Retrying with dispatch enabled still sees Platform revision 2, but
    // the new command must fence against Game's surviving revision 1.
    let mut tx = pool.begin().await?;
    service
        .staff_update_typed(&mut tx, context, (stream, 2), 1, &edit)
        .await?;
    tx.commit().await?;
    store_active_receipt(pool, stream, 3, 1, "REJECTED", "STALE_REVISION").await?;
    let (staff_replace, staff_position): (Uuid, i64) = sqlx::query_as(
        "SELECT operation_id,position FROM support_enforcement_commands
         WHERE sanction_stream_id=$1 AND decision_revision=3",
    )
    .bind(stream)
    .fetch_one(pool)
    .await?;
    submit(&browser, pool, &target, revocation(staff_position)).await?;

    let state: (i64, Option<i64>, bool) = sqlx::query_as(
        "SELECT revision,command_revision,revoked FROM support_enforcement_decisions WHERE id=$1",
    )
    .bind(stream)
    .fetch_one(pool)
    .await?;
    assert_eq!(state, (4, Some(4), true));
    let commands: Vec<(Uuid, Uuid, String, i64, Option<i64>, i64)> = sqlx::query_as(
        "SELECT c.operation_id,c.sanction_stream_id,c.intent,c.decision_revision,
            (convert_from(c.command,'UTF8')::jsonb->>'prior_decision_revision')::bigint,
            (convert_from(c.command,'UTF8')::jsonb->>'policy_revision')::bigint
         FROM support_enforcement_commands c
         JOIN support_sanction_export_revisions e USING(sanction_stream_id,decision_revision)
         JOIN audit_log a ON a.id=(convert_from(c.command,'UTF8')::jsonb->>'audit_ref')::uuid
         JOIN audit_log b ON b.request_id=c.operation_id AND b.action='game.enforcement.requested'
         WHERE a.action='support.typed_enforcement_decided' AND c.decision_revision>1
           AND b.after->'effective_until_ms'=convert_from(c.command,'UTF8')::jsonb->'expires_at_ms'
           AND e.revoked=(c.intent='REVOKE')
         ORDER BY c.position",
    )
    .fetch_all(pool)
    .await?;
    assert_eq!(
        commands,
        [
            (replace, stream, "REPLACE".into(), 2, Some(1), 9),
            (revoke, stream, "REVOKE".into(), 4, Some(1), 9),
        ]
    );
    // The staff correction is audited by the staff handler, not as a typed
    // decision, so it is checked on its own: REPLACE fenced on Game's revision 1.
    let staff: (String, i64, Option<i64>, i64) = sqlx::query_as(
        "SELECT c.intent,c.decision_revision,
            (convert_from(c.command,'UTF8')::jsonb->>'prior_decision_revision')::bigint,
            (convert_from(c.command,'UTF8')::jsonb->>'policy_revision')::bigint
         FROM support_enforcement_commands c WHERE c.operation_id=$1",
    )
    .bind(staff_replace)
    .fetch_one(pool)
    .await?;
    assert_eq!(staff, ("REPLACE".into(), 3, Some(1), 9));
    let legacy_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM sanctions WHERE id=$1")
        .bind(stream)
        .fetch_one(pool)
        .await?;
    assert_eq!(legacy_rows, 0);
    Ok(())
}

async fn submit(
    browser: &BrowserJournal,
    pool: &PgPool,
    target: &Target,
    input: Decision,
) -> TestResult {
    let mut tx = pool.begin().await?;
    browser
        .submit(&mut tx, target, input)
        .await
        .map_err(|err| format!("{err:?}"))?;
    tx.commit().await?;
    Ok(())
}

async fn store_active_receipt(
    pool: &PgPool,
    stream: Uuid,
    revision: i64,
    accepted: i64,
    state: &str,
    code: &str,
) -> TestResult {
    let (operation, digest, now, expires): (Uuid, String, i64, i64) = sqlx::query_as(
        "SELECT operation_id,command_digest,(body->>'decided_at_ms')::bigint,
             (body->>'expires_at_ms')::bigint
         FROM support_enforcement_commands
         CROSS JOIN LATERAL (SELECT convert_from(command,'UTF8')::jsonb AS body) b
         WHERE sanction_stream_id=$1 AND decision_revision=$2",
    )
    .bind(stream)
    .bind(revision)
    .fetch_one(pool)
    .await?;
    let expires = if accepted == revision {
        expires
    } else {
        sqlx::query_scalar(
            "SELECT (convert_from(command,'UTF8')::jsonb->>'expires_at_ms')::bigint
             FROM support_enforcement_commands WHERE sanction_stream_id=$1 AND decision_revision=$2",
        ).bind(stream).bind(accepted).fetch_one(pool).await?
    };
    let effect = if state == "REJECTED" {
        "NONE"
    } else {
        "ONLINE_APPLIED"
    };
    let receipt = format!(
        concat!(
            r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","sanction_stream_id":"{}","#,
            r#""command_digest":"{}","receipt_revision":1,"state":"{}","result_code":"{}","#,
            r#""accepted_decision_revision":{},"stream_state":"ACTIVE","effective_until_ms":{},"#,
            r#""runtime_effect":"{}","capability_revision":"enforcement.1","#,
            r#""recovery_generation":1,"decided_at_ms":{}}}"#,
        ),
        operation,
        stream,
        digest,
        state,
        code,
        accepted,
        expires,
        effect,
        now + 500,
    );
    ingest_test_receipt(pool, receipt.as_bytes()).await?;
    Ok(())
}
