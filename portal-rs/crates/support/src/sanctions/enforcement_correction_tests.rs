use super::*;
use crate::sanctions::{EnforcementAction, EnforcementTarget, EnforcementTerms, Features, Service};
use oteryn_admin::{console::enforcement::Reason, rbac::CheckContext};
use sqlx::postgres::PgPoolOptions;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn postgres_console_corrects_existing_typed_enforcement() -> TestResult {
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
    let result = exercise_corrections(&pool).await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}

async fn exercise_corrections(pool: &PgPool) -> TestResult {
    oteryn_db::migrate(pool).await?;
    let actor = Uuid::now_v7();
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    for id in [actor, account] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'fixture','active','en',now())")
            .bind(id).bind(format!("{id}@example.invalid")).execute(pool).await?;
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
    let target = Target {
        account,
        character,
        name: "Test Character".into(),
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

    // A local correction while the profile is off advances only the Platform revision
    // and cannot change the revision of the moderation policy Game accepted.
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
                terms: EnforcementTerms {
                    policy_revision: 11,
                    ..terms
                },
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

pub(super) async fn store_active_receipt(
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
