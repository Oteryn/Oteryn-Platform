use super::*;

const STAFF_HOST: &str = "staff.test";
const STAFF_ORIGIN: &str = "https://staff.test";

async fn player_cookie(
    pool: &PgPool,
    owner: Uuid,
    csrf: &str,
) -> std::result::Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let bearer = oteryn_identity::mfa::random_token()?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,authorization_generation) VALUES($1,$2,now()+interval '1 hour',now()+interval '1 hour','test',$3,(SELECT native_security_generation FROM accounts WHERE id=$2))")
        .bind(oteryn_identity::mfa::digest(&bearer)).bind(owner).bind(csrf).execute(pool).await?;
    Ok(format!("__Host-oteryn_session={bearer}"))
}

async fn appeal_page(
    app: &Router,
    cookie: &str,
    path: &str,
    status: StatusCode,
) -> std::result::Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header("host", STAFF_HOST)
                .header(
                    "accept-language",
                    if path.ends_with("lang=en") {
                        "en"
                    } else {
                        "pl"
                    },
                )
                .header("cookie", cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), status, "{path}");
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 200_000).await?.to_vec(),
    )?)
}

async fn player_appeal_post(
    app: &Router,
    cookie: &str,
    path: &str,
    form: &str,
    source: u8,
) -> std::result::Result<StatusCode, Box<dyn std::error::Error + Send + Sync>> {
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;

    Ok(app
        .clone()
        .oneshot(
            Request::post(path)
                .header("host", STAFF_HOST)
                .header("origin", STAFF_ORIGIN)
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, source], 12345))))
                .body(Body::from(form.to_owned()))?,
        )
        .await?
        .status())
}

async fn insert_typed_stream(
    pool: &PgPool,
    owner: Uuid,
    profile: crate::sanctions::enforcement::Profile,
    revision: i64,
) -> std::result::Result<Uuid, sqlx::Error> {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO support_enforcement_decisions(id,account_id,character_id,profile,revision,local_only,revoked,effective_at_ms,expires_at_ms,policy_revision,reason_code,public_reason)
        VALUES($1,$2,$3,$4,$5,true,false,floor(extract(epoch FROM now()-interval '1 minute')*1000)::bigint,
        floor(extract(epoch FROM now()+interval '1 hour')*1000)::bigint,1,7,'Typed character decision')")
        .bind(id).bind(owner).bind(Uuid::now_v7()).bind(profile.as_str()).bind(revision).execute(pool).await?;
    Ok(id)
}

pub(super) async fn typed_player_appeal_routes(
    pool: &PgPool,
    owner: Uuid,
    staff_cookie: &str,
    csrf: &str,
) -> TestResult {
    use crate::sanctions::enforcement::Profile;
    let cookie = player_cookie(pool, owner, csrf).await?;
    let account = crate::appeals::router(pool.clone(), STAFF_ORIGIN);
    let panel = crate::appeals::with_browser_deadline(crate::appeals::panel_web::router(
        pool.clone(),
        STAFF_ORIGIN,
        true,
    ));
    let panel_off = crate::appeals::with_browser_deadline(crate::appeals::panel_web::router(
        pool.clone(),
        STAFF_ORIGIN,
        false,
    ));
    for (lang, profile, category) in [
        ("en", Profile::Mute, "Chat mute"),
        ("pl", Profile::Jail, "Więzienie"),
    ] {
        // Older typed rows can have a decision revision ahead of their workflow
        // and may lack the workflow entirely.
        let id = insert_typed_stream(pool, owner, profile, 3).await?;
        let account_list = format!("/{lang}/account/sanctions");
        let panel_list = format!("/{lang}/support/appeals");
        let account_path = format!("{account_list}/{id}");
        let panel_path = format!("{panel_list}/{id}");
        for (app, list, detail) in [
            (&account, &account_list, &account_path),
            (&panel, &panel_list, &panel_path),
        ] {
            let html = appeal_page(app, &cookie, list, StatusCode::OK).await?;
            assert!(html.contains(detail), "{html}");
            let html = appeal_page(app, &cookie, detail, StatusCode::OK).await?;
            assert!(html.contains("Typed character decision"));
            appeal_page(app, staff_cookie, detail, StatusCode::NOT_FOUND).await?;
            assert!(
                !appeal_page(app, staff_cookie, list, StatusCode::OK)
                    .await?
                    .contains(detail)
            );
        }
        assert!(
            appeal_page(&account, &cookie, &account_path, StatusCode::OK)
                .await?
                .contains(category)
        );
        let action_label = if lang == "en" {
            "Submit appeal"
        } else {
            "Złóż odwołanie"
        };
        assert!(
            appeal_page(&panel, &cookie, &panel_path, StatusCode::OK)
                .await?
                .contains(action_label)
        );
        assert!(
            !appeal_page(&panel_off, &cookie, &panel_path, StatusCode::OK)
                .await?
                .contains(action_label)
        );
        let form = format!("_csrf={csrf}&version=3&message=Please+review");
        assert_eq!(
            player_appeal_post(&panel_off, &cookie, &panel_path, &form, 20).await?,
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            player_appeal_post(&panel, staff_cookie, &panel_path, &form, 21).await?,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            player_appeal_post(&panel, &cookie, &panel_path, "version=3&message=Forged", 22)
                .await?,
            StatusCode::FORBIDDEN
        );
        let acknowledge = if lang == "en" {
            account_path.clone()
        } else {
            format!("{account_path}/acknowledge")
        };
        let ack_form = format!("_csrf={csrf}&version=3&action=acknowledge");
        let ack_alias_form = format!("_csrf={csrf}&version=3");
        let ack_form = if lang == "en" {
            &ack_form
        } else {
            &ack_alias_form
        };
        assert_eq!(
            player_appeal_post(&account, staff_cookie, &acknowledge, ack_form, 23).await?,
            StatusCode::NOT_FOUND
        );
        let (ack, replay) = tokio::join!(
            player_appeal_post(&account, &cookie, &acknowledge, ack_form, 23),
            player_appeal_post(&account, &cookie, &acknowledge, ack_form, 24),
        );
        assert_eq!(ack?, StatusCode::SEE_OTHER);
        assert_eq!(replay?, StatusCode::SEE_OTHER);

        let (submit_app, submit_path, action) = if lang == "en" {
            (&account, account_path.clone(), "&action=submit")
        } else {
            (&panel, panel_path.clone(), "")
        };
        let form =
            |version, message| format!("_csrf={csrf}&version={version}&message={message}{action}");
        assert_eq!(
            player_appeal_post(submit_app, &cookie, &submit_path, &form(3, "Stale"), 25).await?,
            StatusCode::CONFLICT
        );
        assert_eq!(
            player_appeal_post(submit_app, &cookie, &submit_path, &form(4, "+"), 26).await?,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            player_appeal_post(
                submit_app,
                &cookie,
                &submit_path,
                &form(4, "Please+review"),
                27
            )
            .await?,
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            player_appeal_post(submit_app, &cookie, &submit_path, &form(4, "Replay"), 28).await?,
            StatusCode::CONFLICT
        );
        let stored: (bool, bool, String, i64, String) = sqlx::query_as("SELECT typed_enforcement,acknowledged,status,version,message FROM support_appeal_workflows WHERE sanction_id=$1")
            .bind(id).fetch_one(pool).await?;
        assert_eq!(
            stored,
            (true, true, "requested".into(), 3, "Please review".into())
        );
        for (app, path) in [(&account, &account_path), (&panel, &panel_path)] {
            assert!(
                appeal_page(app, &cookie, path, StatusCode::OK)
                    .await?
                    .contains("Please review")
            );
        }
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_log WHERE action='support.enforcement_appeal_submitted' AND target=$1")
            .bind(id.to_string()).fetch_one(pool).await?, 1);
    }

    let expired = insert_typed_stream(pool, owner, Profile::Mute, 1).await?;
    sqlx::query(
        "UPDATE support_enforcement_decisions SET expires_at_ms=effective_at_ms+1 WHERE id=$1",
    )
    .bind(expired)
    .execute(pool)
    .await?;
    let path = format!("/en/account/sanctions/{expired}/appeal");
    let form = format!("_csrf={csrf}&version=1&message=Please+review");
    assert_eq!(
        player_appeal_post(&account, &cookie, &path, &form, 29).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(
        player_appeal_post(
            &panel,
            &cookie,
            &format!("/en/support/appeals/{expired}"),
            &form,
            30
        )
        .await?,
        StatusCode::CONFLICT
    );
    let alias = insert_typed_stream(pool, owner, Profile::Mute, 1).await?;
    let path = format!("/en/account/sanctions/{alias}/appeal");
    assert_eq!(
        player_appeal_post(&account, &cookie, &path, &form, 31).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT status FROM support_appeal_workflows WHERE sanction_id=$1 AND typed_enforcement"
        )
        .bind(alias)
        .fetch_one(pool)
        .await?,
        "requested"
    );
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM support_appeal_workflows WHERE sanction_id=$1)"
        )
        .bind(expired)
        .fetch_one(pool)
        .await?
    );
    // Keep the submission in flight until its exact browser session expires.
    let lease_case = insert_typed_stream(pool, owner, Profile::Jail, 1).await?;
    let application: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(pool)
        .await?;
    let mut audit_lock = pool.begin().await?;
    sqlx::query("LOCK TABLE audit_log IN SHARE MODE")
        .execute(&mut *audit_lock)
        .await?;
    let bearer = oteryn_identity::mfa::random_token()?;
    let hash = oteryn_identity::mfa::digest(&bearer);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,authorization_generation)
        SELECT $1,id,clock_timestamp()+interval '2 seconds',clock_timestamp()+interval '2 seconds','test',$2,native_security_generation FROM accounts WHERE id=$3")
        .bind(&hash).bind(csrf).bind(owner).execute(pool).await?;
    let pending = tokio::spawn(async move {
        player_appeal_post(
            &panel,
            &format!("__Host-oteryn_session={bearer}"),
            &format!("/pl/support/appeals/{lease_case}"),
            &form,
            32,
        )
        .await
    });
    wait_staff_locks(pool, &application, 1).await?;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let expired: bool = sqlx::query_scalar("SELECT absolute_expires_at <= clock_timestamp() FROM web_sessions WHERE id_hash=$1")
                .bind(&hash).fetch_one(pool).await?;
            if expired {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await??;
    audit_lock.commit().await?;
    assert_eq!(pending.await??, StatusCode::FORBIDDEN);
    let (workflow, audit): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM support_appeal_workflows WHERE sanction_id=$1),
                EXISTS(SELECT 1 FROM audit_log WHERE target=$1::uuid::text)",
    )
    .bind(lease_case)
    .fetch_one(pool)
    .await?;
    assert!(!workflow && !audit);
    Ok(())
}

pub(super) async fn typed_staff_appeal_requires_game_revoke(
    pool: &PgPool,
    owner: Uuid,
    staff: Uuid,
    cookie: &str,
    csrf: &str,
) -> TestResult {
    use crate::sanctions::enforcement::{self, Intent, Profile, Profiles};
    use oteryn_admin::audit::{self, AuditContext, Entry};

    let router = |profiles| {
        super::super::staff::configured_support_router_with_enforcement(
            pool.clone(),
            STAFF_ORIGIN,
            profiles,
        )
        .map_err(|error| error.to_string())
    };
    let profiles = Profiles::parse(Some(r#"["MUTE"]"#))?;
    let id = insert_typed_stream(pool, owner, Profile::Mute, 2).await?;
    let (character_id, effective_at_ms, expires_at_ms): (Uuid, i64, i64) = sqlx::query_as(
        "SELECT character_id,effective_at_ms,expires_at_ms FROM support_enforcement_decisions WHERE id=$1",
    ).bind(id).fetch_one(pool).await?;
    let mut tx = pool.begin().await?;
    let correlation_id = Uuid::now_v7();
    let audit_ref = audit::append(
        &mut tx,
        Entry {
            context: AuditContext {
                actor: Some(staff),
                request_id: correlation_id,
            },
            action: "support.typed_enforcement_decided",
            target: &id.to_string(),
            before: serde_json::Value::Null,
            after: serde_json::Value::Null,
        },
    )
    .await?;
    let command = enforcement::Command {
        operation_id: Uuid::now_v7(),
        sanction_stream_id: id,
        intent: Intent::Apply,
        profile: Profile::Mute,
        decision_revision: 1,
        prior_decision_revision: None,
        policy_revision: 1,
        account_id: owner,
        character_id,
        effective_at_ms: Some(effective_at_ms),
        expires_at_ms: Some(expires_at_ms),
        reason_code: Some(7),
        decided_at_ms: effective_at_ms,
        audit_ref,
        correlation_id,
    };
    let recorded = enforcement::record(&mut tx, &profiles, &command)
        .await?
        .ok_or("missing apply")?;
    // Revision 2 is an older Platform-only update on a stream with Game lineage.
    sqlx::query("UPDATE support_enforcement_decisions SET command_revision=1 WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id,typed_enforcement,status,message) VALUES($1,$2,true,'requested','Please review')")
        .bind(id).bind(owner).execute(&mut *tx).await?;
    tx.commit().await?;
    use oteryn_internal_api::canonical::{self, Value};
    let mut applied = canonical::decode(
        include_bytes!(
            "../../../../../docs/contracts/fixtures/game-enforcement-wire-v1/result-applied.json"
        ),
        4096,
        4,
    )?;
    let Value::Object(fields) = &mut applied else {
        return Err("apply receipt fixture must be an object".into());
    };
    for (key, value) in fields {
        *value = match key.as_str() {
            "operation_id" => Value::String(command.operation_id.to_string()),
            "sanction_stream_id" => Value::String(id.to_string()),
            "command_digest" => Value::String(recorded.command_digest.clone()),
            "effective_until_ms" => Value::Signed(expires_at_ms),
            "decided_at_ms" => Value::Signed(effective_at_ms),
            _ => continue,
        };
    }
    let receipt = enforcement::Receipt::decode(&applied)?;
    enforcement::ingest(pool, &receipt, &canonical::encode(&applied)?).await?;

    let off = configured_staff_router_from(pool.clone(), &|key| {
        if key == "PORTAL_GAME_ENFORCEMENT_PROFILES" {
            Some(r#"["JAIL"]"#.into())
        } else {
            std::env::var(key).ok()
        }
    })
    .map_err(|error| error.to_string())?;
    let post = |app, form| {
        staff_post(
            app,
            STAFF_HOST,
            cookie,
            csrf,
            "moderation/enforcement",
            id,
            form,
        )
    };
    let accept = "lock_version=2&action=appeal&reason=Reviewed+appeal&appeal_status=accepted&appeal_outcome=Upheld";
    let snapshot = || {
        sqlx::query_as::<_, (i64, i64, bool, String, i64, i64, i64)>(
        "SELECT d.revision,d.command_revision,d.revoked,w.status,w.version,
                (SELECT count(*) FROM audit_log WHERE target=d.id::text),
                (SELECT count(*) FROM notifications WHERE account_id=d.account_id)
         FROM support_enforcement_decisions d JOIN support_appeal_workflows w ON w.sanction_id=d.id WHERE d.id=$1",
    ).bind(id).fetch_one(pool)
    };
    let before = snapshot().await?;
    assert_eq!(
        post(off.clone(), accept).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(snapshot().await?, before);
    let unqualified = router(Profiles::default())?;
    assert_eq!(
        post(unqualified, accept).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(snapshot().await?, before);
    let path = format!("/admin/moderation/enforcement/{id}");
    for (lang, rejected) in [("en", "Rejected"), ("pl", "Odrzucone")] {
        let detail = format!("{path}?lang={lang}");
        let html = appeal_page(&off, cookie, &detail, StatusCode::OK).await?;
        assert!(!html.contains("value=\"accepted\""));
        assert!(html.contains(&format!("value=\"rejected\">{rejected}")));
    }

    let on = router(profiles)?;
    for lang in ["en", "pl"] {
        let detail = format!("{path}?lang={lang}");
        assert!(
            appeal_page(&on, cookie, &detail, StatusCode::OK)
                .await?
                .contains("value=\"accepted\"")
        );
    }
    let owner_cookie = player_cookie(pool, owner, csrf).await?;
    assert_eq!(
        staff_post(
            on.clone(),
            STAFF_HOST,
            &owner_cookie,
            csrf,
            "moderation/enforcement",
            id,
            accept
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(snapshot().await?, before);
    sqlx::query("ALTER TABLE support_enforcement_commands ADD CONSTRAINT fixture_reject_revoke CHECK (intent <> 'REVOKE')")
        .execute(pool).await?;
    assert_eq!(
        post(on.clone(), accept).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(snapshot().await?, before);
    sqlx::query("ALTER TABLE support_enforcement_commands DROP CONSTRAINT fixture_reject_revoke")
        .execute(pool)
        .await?;
    assert_eq!(post(on.clone(), accept).await?, StatusCode::SEE_OTHER);
    assert_eq!(post(on.clone(), accept).await?, StatusCode::CONFLICT);
    assert_eq!(
        snapshot().await?,
        (3, 3, true, "accepted".into(), 2, before.5 + 2, before.6 + 1)
    );
    let revokes: Vec<Vec<u8>> = sqlx::query_scalar("SELECT command FROM support_enforcement_commands WHERE sanction_stream_id=$1 AND intent='REVOKE'")
        .bind(id).fetch_all(pool).await?;
    assert_eq!(revokes.len(), 1);
    let revoke: serde_json::Value = serde_json::from_slice(&revokes[0])?;
    assert_eq!(revoke["prior_decision_revision"], 1);
    assert_eq!(revoke["decision_revision"], 3);
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(pool)
        .await?;
    let reader = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _| {
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(schema)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(pool.connect_options().as_ref().clone())
        .await?;
    let operation = serde_json::from_value(revoke["operation_id"].clone())?;
    assert_eq!(
        enforcement::read_command(&reader, operation)
            .await?
            .as_deref(),
        Some(revokes[0].as_slice())
    );
    reader.close().await;
    let export: (i64, bool) = sqlx::query_as("SELECT decision_revision,revoked FROM support_sanction_export_revisions WHERE sanction_stream_id=$1 ORDER BY position DESC LIMIT 1")
        .bind(id).fetch_one(pool).await?;
    assert_eq!(export, (3, true));
    let queue = appeal_page(&on, cookie, "/admin/moderation/enforcement", StatusCode::OK).await?;
    assert!(queue.contains(&path));
    let player = crate::appeals::router(pool.clone(), STAFF_ORIGIN);
    let html = appeal_page(
        &player,
        &owner_cookie,
        &format!("/en/account/sanctions/{id}"),
        StatusCode::OK,
    )
    .await?;
    assert!(html.contains("Appeal accepted") && html.contains("Revoked"));
    for (lang, outcome) in [("en", "Overturned"), ("pl", "Uwzględnione")] {
        let list = format!("/{lang}/support/appeals");
        let detail = format!("{list}/{id}");
        let html = appeal_page(&on, &owner_cookie, &list, StatusCode::OK).await?;
        assert!(html.contains(&detail) && html.contains(outcome));
        let html = appeal_page(&on, &owner_cookie, &detail, StatusCode::OK).await?;
        assert!(html.contains(outcome) && html.contains("Upheld"));
    }
    Ok(())
}
