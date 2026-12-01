use super::*;
use crate::sanctions::{
    EnforcementAction, EnforcementTarget, EnforcementTerms, EnforcementVersion, Features, Service,
};
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use oteryn_admin::{console::enforcement::Reason, rbac::CheckContext};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn postgres_console_corrects_existing_typed_enforcement() -> TestResult {
    with_database(exercise_corrections).await
}

#[tokio::test]
async fn postgres_staff_accepts_appeal_after_refused_replace() -> TestResult {
    with_database(async |pool| exercise_appeal(pool, Action::Replace, "en", true).await).await
}

#[tokio::test]
async fn postgres_staff_accepts_appeal_after_refused_revoke() -> TestResult {
    with_database(async |pool| exercise_appeal(pool, Action::Revoke, "pl", true).await).await
}

#[tokio::test]
async fn postgres_staff_accepts_appeal_locally_after_refusal_with_game_flag_off() -> TestResult {
    with_database(async |pool| exercise_appeal(pool, Action::Revoke, "en", false).await).await
}

async fn with_database(exercise: impl AsyncFnOnce(&PgPool) -> TestResult) -> TestResult {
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
    let result = async {
        oteryn_db::migrate(&pool).await?;
        exercise(&pool).await
    }
    .await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}

struct TypedMute {
    service: Service,
    context: CheckContext,
    staff_cookie: String,
    target: Target,
    terms: EnforcementTerms<'static>,
    current: EnforcementVersion,
    profiles: Profiles,
}

async fn seed_typed_mute(
    pool: &PgPool,
    locale: &str,
) -> Result<TypedMute, Box<dyn std::error::Error>> {
    let actor = Uuid::now_v7();
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    for id in [actor, account] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'fixture','active',$3,now())")
            .bind(id).bind(format!("{id}@example.invalid")).bind(locale).execute(pool).await?;
    }
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='moderator'")
        .bind(actor).execute(pool).await?;
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='game',complete_through=extract(epoch FROM clock_timestamp())::bigint,observed_at=extract(epoch FROM clock_timestamp())::bigint WHERE id=1")
        .execute(pool).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES ($1,'game','1','1',0,decode(repeat('00',32),'hex'))")
        .bind(account).execute(pool).await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Test Character','AVAILABLE')")
        .bind(account).bind(character).bind(Uuid::now_v7()).execute(pool).await?;
    let profiles = Profiles::parse(Some(r#"["MUTE"]"#))?;
    let service = Service::new(
        pool.clone(),
        Features {
            sanctions: true,
            game_access: true,
        },
    )
    .with_enforcement_profiles(profiles);
    let (proof, staff_cookie) = crate::test_staff::proof_with_cookie(pool, actor).await?;
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(proof),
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
    store_active_receipt(pool, current.sanction_stream_id, 1, 1, "APPLIED", "OK", 1).await?;
    let target = Target {
        account,
        character,
        name: "Test Character".into(),
    };
    Ok(TypedMute {
        service,
        context,
        staff_cookie,
        target,
        terms,
        current,
        profiles,
    })
}

async fn exercise_corrections(pool: &PgPool) -> TestResult {
    let TypedMute {
        service,
        context,
        target,
        terms,
        current,
        profiles,
        ..
    } = seed_typed_mute(pool, "en").await?;
    let actor = context.account;
    let stream = current.sanction_stream_id;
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
    store_active_receipt(pool, stream, 2, 1, "REJECTED", "STALE_REVISION", 1).await?;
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

    // A local correction while the profile is off advances only the Platform revision.
    let local = service
        .with_enforcement_profiles(Profiles::default())
        .decide_enforcement(
            context,
            Uuid::now_v7(),
            EnforcementAction::Replace {
                current: crate::sanctions::EnforcementVersion {
                    sanction_stream_id: stream,
                    revision: 2,
                },
                terms,
            },
        )
        .await?;
    assert_eq!(local.revision, 3);
    submit(&browser, pool, &target, revocation(replace_position)).await?;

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
    let legacy_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM sanctions WHERE id=$1")
        .bind(stream)
        .fetch_one(pool)
        .await?;
    assert_eq!(legacy_rows, 0);
    Ok(())
}

async fn exercise_appeal(
    pool: &PgPool,
    action: Action,
    lang: &str,
    game_enabled: bool,
) -> TestResult {
    let TypedMute {
        service,
        context,
        staff_cookie,
        target,
        current,
        profiles,
        ..
    } = seed_typed_mute(pool, lang).await?;
    let stream = current.sanction_stream_id;
    let path = format!("/admin/moderation/enforcement/{stream}");
    let browser = BrowserJournal {
        profiles,
        exchange_available: true,
        authority: Some("game".into()),
    };
    let staff = |key: &str| match key {
        "OTERYN_ADMIN_PANEL" => Some("true".into()),
        "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
        "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
        "OTERYN_NOTIFY_UNSUBSCRIBE_KEY" => Some("k".repeat(32)),
        "OTERYN_NOTIFY_UNSUBSCRIBE_URL" => Some("https://portal.test/unsubscribe".into()),
        "PORTAL_GAME_ENFORCEMENT_ENABLED" if game_enabled => Some("true".into()),
        "PORTAL_GAME_ENFORCEMENT_PROFILES" => Some(r#"["MUTE"]"#.into()),
        _ => None,
    };
    let csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(context.account)
            .fetch_one(pool)
            .await?;
    let send = async |method: Method, uri: &str, token: &str, form: &str| {
        let app = crate::tickets::staff::configured_staff_router_from(pool.clone(), &staff)?;
        let response = app
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &staff_cookie)
                    .header("accept-language", lang)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={token}&{form}")))?,
            )
            .await?;
        let status = response.status();
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        Ok::<_, Box<dyn std::error::Error>>((status, html))
    };
    let version = async || {
        sqlx::query_scalar::<_, i64>(
            "SELECT lock_version FROM support_staff_sanction_queue WHERE id=$1",
        )
        .bind(stream)
        .fetch_one(pool)
        .await
    };
    service
        .submit_enforcement_appeal(target.account, stream, version().await?, "Please review")
        .await?;
    let prior_version = version().await?;
    let position = sqlx::query_scalar(
        "SELECT position FROM support_enforcement_commands WHERE sanction_stream_id=$1",
    )
    .bind(stream)
    .fetch_one(pool)
    .await?;
    submit(
        &browser,
        pool,
        &target,
        Decision {
            actor: context.account,
            profile: BrowserProfile::Mute,
            action,
            operation: Uuid::now_v7(),
            version: position,
            minutes: (action == Action::Replace).then_some(20),
            reason: Reason::RuleViolation,
        },
    )
    .await?;
    store_active_receipt(pool, stream, 2, 1, "REJECTED", "STALE_REVISION", 1).await?;
    let generation = if action == Action::Replace {
        // Reopen both receipts and confirm the same Game state in the new generation.
        let event = Uuid::now_v7();
        let mut tx = pool.begin().await?;
        restore::lock_restore(&mut tx, true).await?;
        sqlx::query(
            "INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation)
             VALUES ($1,'{}',$2)",
        )
        .bind(event)
        .bind(format!("{:020}", 2))
        .execute(&mut *tx)
        .await?;
        assert_eq!(reopen_in_tx(&mut tx, event, 1, 2).await?, 2);
        tx.commit().await?;
        store_active_receipt(pool, stream, 1, 1, "APPLIED", "OK", 2).await?;
        2
    } else {
        1
    };
    // Ingest and replay the refusal independently of the staff request.
    for _ in 0..2 {
        store_active_receipt(pool, stream, 2, 1, "REJECTED", "STALE_REVISION", generation).await?;
    }
    let (refused, active, pending, accepted) = if lang == "en" {
        (
            "Refused by Game",
            "Applied in Game",
            "Pending in Game",
            "Appeal accepted",
        )
    } else {
        (
            "Gra odmówiła",
            "Nałożona w grze",
            "Oczekuje na grę",
            "Odwołanie uwzględnione",
        )
    };
    let (status, html) = send(Method::GET, &path, &csrf, "").await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(&format!("data-game-request>{refused}</dd>")));
    assert!(html.contains(&format!("data-game-confirmed>{active}</dd>")));

    let form = |version| {
        format!(
            "lock_version={version}&action=appeal&appeal_status=accepted&appeal_outcome=Appeal+sustained"
        )
    };
    let fresh_version = version().await?;
    let fresh = form(fresh_version);
    assert_eq!(
        send(Method::POST, &path, "invalid", &fresh).await?.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(Method::POST, &path, &csrf, &form(prior_version))
            .await?
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(version().await?, fresh_version);
    let (status, body) = send(Method::POST, &path, &csrf, &fresh).await?;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(
        send(Method::POST, &path, &csrf, &fresh).await?.0,
        StatusCode::CONFLICT
    );

    let (status, html) = send(Method::GET, &path, &csrf, "").await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(accepted));
    assert!(!html.contains(r#"name="action" value="appeal""#));
    let request_state = if game_enabled { pending } else { refused };
    assert!(html.contains(&format!("data-game-request>{request_state}</dd>")));
    assert!(html.contains(&format!("data-game-confirmed>{active}</dd>")));
    let (status, html) = send(Method::GET, "/admin/moderation/enforcement", &csrf, "").await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(&path) && html.contains(accepted));

    let dossier = BrowserJournal {
        profiles: if game_enabled {
            profiles
        } else {
            Profiles::default()
        },
        ..browser
    };
    let mut tx = pool.begin().await?;
    let restrictions = dossier
        .restrictions(&mut tx, &target)
        .await
        .map_err(|err| format!("{err:?}"))?;
    tx.commit().await?;
    let mute = restrictions
        .iter()
        .find(|row| matches!(row.profile, BrowserProfile::Mute))
        .ok_or("missing mute")?;
    assert!(matches!(mute.current, StateLabel::Applied));
    assert!(matches!(
        (game_enabled, mute.state),
        (true, StateLabel::Pending) | (false, StateLabel::Refused)
    ));
    assert!(mute.actions.is_empty());

    // Read back through the Game journal and sanction export using fresh transactions.
    let page = Page {
        after: Some(position + 1),
        limit: 10,
    };
    let journal: serde_json::Value = serde_json::from_slice(&read_stream(pool, page).await?)?;
    let reconcile: serde_json::Value = serde_json::from_slice(&read_reconcile(pool, page).await?)?;
    let export: serde_json::Value = serde_json::from_slice(
        &super::super::export::read_page(
            pool,
            super::super::export::Page {
                after: Some(2),
                limit: 10,
            },
        )
        .await?,
    )?;
    let commands = journal["items"].as_array().ok_or("missing command list")?;
    let revisions = export["items"].as_array().ok_or("missing export list")?;
    assert_eq!(commands.len(), usize::from(game_enabled), "{journal}");
    assert_eq!(revisions.len(), usize::from(game_enabled), "{export}");
    if game_enabled {
        assert_eq!(commands[0]["intent"], "REVOKE");
        assert_eq!(commands[0]["sanction_stream_id"], stream.to_string());
        assert_eq!(commands[0]["prior_decision_revision"], 1);
        assert_eq!(commands[0]["decision_revision"], 3);
        let operation = serde_json::from_value(commands[0]["operation_id"].clone())?;
        let stored = read_command(pool, operation)
            .await?
            .ok_or("missing revoke bytes")?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&stored)?,
            commands[0]
        );
        assert_eq!(
            reconcile["items"][0]["operation_id"],
            commands[0]["operation_id"]
        );
        assert_eq!(reconcile["items"][0]["state"], "PENDING");
        assert_eq!(revisions[0]["sanction_stream_id"], stream.to_string());
        assert_eq!(revisions[0]["decision_revision"], 3);
        assert_eq!(revisions[0]["revoked"], true);
    }
    let persisted: (String, i64, bool, Option<i64>, i64) = sqlx::query_as(
        "SELECT a.status,d.revision,d.revoked,d.command_revision,
                (SELECT count(*) FROM audit_log WHERE target=$1::uuid::text
                 AND action='support.enforcement_appeal_updated')
         FROM support_appeal_workflows a JOIN support_enforcement_decisions d ON d.id=a.sanction_id
         WHERE d.id=$1::uuid",
    )
    .bind(stream)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        persisted,
        (
            "accepted".into(),
            3,
            true,
            Some(if game_enabled { 3 } else { 2 }),
            1
        )
    );
    if game_enabled {
        use oteryn_identity::export::{ExportConfig, stream_download};
        let (_, owner_cookie) = crate::test_staff::proof_with_cookie(pool, target.account).await?;
        crate::test_staff::recent_password(pool, &owner_cookie).await?;
        let (_, session) = owner_cookie
            .split_once('=')
            .ok_or("missing owner session")?;
        let body = stream_download(pool, &ExportConfig { enabled: true }, session)
            .await
            .map_err(|status| format!("owner export returned {status}"))?;
        let download: serde_json::Value = serde_json::from_slice(&to_bytes(body, 100_000).await?)?;
        let decision = &download["support_enforcement_decisions"][0];
        assert_eq!(decision["id"], stream.to_string());
        assert_eq!(decision["command_revision"], 3);
        assert_eq!(decision["revoked"], true);
    }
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
    generation: u64,
) -> TestResult {
    let (operation, digest, now): (Uuid, String, i64) = sqlx::query_as(
        "SELECT operation_id,command_digest,(body->>'decided_at_ms')::bigint
         FROM support_enforcement_commands
         CROSS JOIN LATERAL (SELECT convert_from(command,'UTF8')::jsonb AS body) b
         WHERE sanction_stream_id=$1 AND decision_revision=$2",
    )
    .bind(stream)
    .bind(revision)
    .fetch_one(pool)
    .await?;
    let expires: i64 = sqlx::query_scalar(
        "SELECT (convert_from(command,'UTF8')::jsonb->>'expires_at_ms')::bigint
         FROM support_enforcement_commands WHERE sanction_stream_id=$1 AND decision_revision=$2",
    )
    .bind(stream)
    .bind(accepted)
    .fetch_one(pool)
    .await?;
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
            r#""recovery_generation":{},"decided_at_ms":{}}}"#,
        ),
        operation,
        stream,
        digest,
        state,
        code,
        accepted,
        expires,
        effect,
        generation,
        now + 500,
    );
    ingest_test_receipt(pool, receipt.as_bytes()).await?;
    Ok(())
}
