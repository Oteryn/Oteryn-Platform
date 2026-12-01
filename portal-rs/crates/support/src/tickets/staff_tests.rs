use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use tower::ServiceExt;
type TestResult = std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
async fn postgres_configured_staff_support_domain_actions() -> TestResult {
    configured_staff_fixture("postgres_configured_staff_support_domain_actions", None).await
}

#[tokio::test]
async fn postgres_staff_report_notes_and_appeal_review() -> TestResult {
    configured_staff_fixture(
        "postgres_staff_report_notes_and_appeal_review",
        Some("review"),
    )
    .await
}

#[tokio::test]
async fn postgres_staff_game_issuance_uses_policy_and_notifies_once() -> TestResult {
    configured_staff_fixture(
        "postgres_staff_game_issuance_uses_policy_and_notifies_once",
        Some("game-issuance"),
    )
    .await
}

#[tokio::test]
async fn postgres_report_links_sanctions_to_verified_target() -> TestResult {
    configured_staff_fixture(
        "postgres_report_links_sanctions_to_verified_target",
        Some("report_link"),
    )
    .await
}

#[tokio::test]
async fn postgres_staff_applies_duration_and_lifts_without_rewriting_reason() -> TestResult {
    configured_staff_fixture(
        "postgres_staff_applies_duration_and_lifts_without_rewriting_reason",
        Some("duration"),
    )
    .await
}

#[tokio::test]
async fn postgres_configured_character_issuance_and_typed_appeals() -> TestResult {
    configured_staff_fixture(
        "postgres_configured_character_issuance_and_typed_appeals",
        Some("character_issuance"),
    )
    .await
}

#[tokio::test]
async fn postgres_closing_report_preserves_private_notes() -> TestResult {
    configured_staff_fixture(
        "postgres_closing_report_preserves_private_notes",
        Some("report_close"),
    )
    .await
}

#[tokio::test]
async fn postgres_staff_message_pagination() -> TestResult {
    configured_staff_fixture("postgres_staff_message_pagination", Some("messages")).await
}
#[tokio::test]
async fn postgres_staff_moderation_ticket_lock_order() -> TestResult {
    configured_staff_fixture("postgres_staff_moderation_ticket_lock_order", Some("locks")).await
}
#[tokio::test]
async fn postgres_permanent_sanction_expiry_conflict() -> TestResult {
    configured_staff_fixture(
        "postgres_permanent_sanction_expiry_conflict",
        Some("expiry"),
    )
    .await
}

#[tokio::test]
async fn postgres_staff_game_sanction_notifies_once() -> TestResult {
    configured_staff_fixture(
        "postgres_staff_game_sanction_notifies_once",
        Some("game_sanction_notice"),
    )
    .await
}

#[tokio::test]
async fn postgres_support_game_appeal_steps_up_without_console_or_adm_control() -> TestResult {
    configured_staff_fixture(
        "postgres_support_game_appeal_steps_up_without_console_or_adm_control",
        Some("game_sanction_notice"),
    )
    .await
}

#[tokio::test]
async fn postgres_console_replace_and_revoke_keep_support_policy() -> TestResult {
    configured_staff_fixture(
        "postgres_console_replace_and_revoke_keep_support_policy",
        Some("game_sanction_notice"),
    )
    .await
}

const GAME_REVIEW_SECRET: [u8; 20] = [42; 20];

#[tokio::test]
async fn postgres_staff_game_sanction_requires_configured_policy_revision() -> TestResult {
    configured_staff_fixture(
        "postgres_staff_game_sanction_requires_configured_policy_revision",
        Some("game_sanction"),
    )
    .await
}

async fn configured_staff_fixture(test_name: &str, scenario: Option<&str>) -> TestResult {
    // Exercise the configured production composition with an isolated, explicit
    // fixture environment; never mutate process-global environment in the suite.
    if std::env::var("OTERYN_LK_STAFF_SUPPORT_FIXTURE").as_deref() != Ok("1") {
        let mut child = std::process::Command::new(std::env::current_exe()?);
        if scenario == Some("game_sanction_notice") {
            child
                .env("PORTAL_GAME_ENFORCEMENT_ENABLED", "true")
                .env("PORTAL_GAME_ENFORCEMENT_POLICY_REVISION", "9")
                .env("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["MUTE"]"#)
                .env(
                    "OTERYN_ADMIN_CONSOLE",
                    if test_name == "postgres_console_replace_and_revoke_keep_support_policy" {
                        "true"
                    } else {
                        "false"
                    },
                )
                .env("PORTAL_ADMIN_CONTROL_ENABLED", "false")
                .env("OTERYN_LCFA_ENABLED", "true")
                .env("OTERYN_LCFA_SOURCE_AUTHORITY", "fixture");
        }
        child
            .args([
                "--exact",
                &format!("tickets::staff_tests::{test_name}"),
                "--nocapture",
            ])
            .env("OTERYN_LK_STAFF_SUPPORT_FIXTURE", "1")
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", "staff.test")
            .env("OTERYN_SUPPORT_TICKETS", "true")
            .env("OTERYN_REPORTS_ENABLED", "true")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "07".repeat(32))
            .env(
                "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                "https://portal.example.test/unsubscribe",
            );
        if scenario == Some("character_issuance") {
            child
                .env("PORTAL_STAFF_CHARACTER_ENFORCEMENT_ENABLED", "true")
                .env("PORTAL_GAME_ENFORCEMENT_ENABLED", "true")
                .env("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["MUTE"]"#)
                .env("PORTAL_GAME_ENFORCEMENT_POLICY_REVISION", "9");
        }
        let status = child.status()?;
        assert!(
            status.success(),
            "configured staff support fixture failed: {status}"
        );
        return Ok(());
    }
    // Acquire in the child that owns the database fixture, never its launcher.
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("staff_support_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(if scenario == Some("appeals") { 8 } else { 1 })
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false),set_config('application_name',$1,false)")
                    .bind(path)
                    .execute(c)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let staff = Uuid::now_v7();
    let owner = Uuid::now_v7();
    for id in [staff, owner] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'synthetic-hash','active','en',now())")
            .bind(id).bind(format!("{id}@example.invalid")).execute(&pool).await?;
    }
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key IN ('support','moderator')").bind(staff).execute(&pool).await?;
    if scenario == Some("game_sanction") {
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'")
            .bind(staff).execute(&pool).await?;
    }
    let (credential, generation): (_, Uuid) = if scenario == Some("game_sanction_notice")
        && test_name != "postgres_staff_game_sanction_notifies_once"
    {
        let password = "synthetic-test-staff-password";
        let hash = oteryn_identity::password::hash(password)?;
        sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
            .bind(staff)
            .bind(&hash)
            .execute(&pool)
            .await?;
        oteryn_identity::mfa::Mfa::configured(pool.clone())?
            .enroll_with_secret(staff, password, GAME_REVIEW_SECRET)
            .await?
            .ok_or("fixture TOTP enrollment failed")?;
        let generation = sqlx::query_scalar(
            "UPDATE account_mfa_totp SET confirmed=true WHERE account_id=$1 RETURNING generation",
        )
        .bind(staff)
        .fetch_one(&pool)
        .await?;
        (hash, generation)
    } else {
        let generation = sqlx::query_scalar("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,decode('01','hex'),true) RETURNING generation")
            .bind(staff).fetch_one(&pool).await?;
        ("synthetic-hash".to_owned(), generation)
    };
    let grant = oteryn_identity::mfa::random_token()?;
    sqlx::query("INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at) VALUES($1,$2,$3,$4,'grant',now()+interval '1 hour')")
        .bind(oteryn_identity::mfa::digest(&grant)).bind(staff).bind(generation).bind(oteryn_identity::mfa::digest(&credential)).execute(&pool).await?;
    let bearer = oteryn_identity::mfa::random_token()?;
    let csrf = "a".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,data,authorization_generation) VALUES($1,$2,now()+interval '1 hour',now()+interval '1 hour','test',$3,$4,(SELECT native_security_generation FROM accounts WHERE id=$2))")
        .bind(oteryn_identity::mfa::digest(&bearer)).bind(staff).bind(&csrf).bind(serde_json::json!({"mfa_grant":grant})).execute(&pool).await?;
    let cookie = format!("__Host-oteryn_session={bearer}");
    if scenario == Some("game_sanction_notice") {
        let result = game_sanction_notice(&pool, staff, owner, &cookie, &csrf, test_name).await;
        pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
        return result;
    }
    let ticket: Uuid = sqlx::query_scalar("INSERT INTO tickets(account_id,request_key,category,subject) VALUES($1,$2,'account','Existing ticket') RETURNING id").bind(owner).bind(Uuid::now_v7()).fetch_one(&pool).await?;
    let report: Uuid = sqlx::query_scalar("INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference) VALUES($1,$2,'player','conduct','Existing report') RETURNING id").bind(owner).bind(Uuid::now_v7()).fetch_one(&pool).await?;
    let sanction: Uuid = sqlx::query_scalar("INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES($1,'warning','active','Existing sanction',to_timestamp(1794000000),to_timestamp(1894000000),$2) RETURNING id").bind(owner).bind(staff).fetch_one(&pool).await?;
    sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id,status,message) VALUES($1,$2,'requested','Please review')").bind(sanction).bind(owner).execute(&pool).await?;
    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled) VALUES($1,'support',true,true)").bind(owner).execute(&pool).await?;
    let host = "staff.test".to_owned();
    let lookup = |key: &str| match key {
        "OTERYN_SUPPORT_TICKETS" | "OTERYN_REPORTS_ENABLED" | "OTERYN_ADMIN_PANEL" => {
            Some("true".to_owned())
        }
        "PORTAL_STAFF_CHARACTER_ENFORCEMENT_ENABLED" => Some("true".into()),
        "OTERYN_ADMIN_HOST" => Some(host.clone()),
        // Synthetic test keys; grant checks never decrypt the fixture secret.
        "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
        "OTERYN_NOTIFY_UNSUBSCRIBE_KEY" => Some("k".repeat(32)),
        "OTERYN_NOTIFY_UNSUBSCRIBE_URL" => Some("https://portal.test/unsubscribe".to_owned()),
        _ => None,
    };
    if scenario == Some("game_sanction") {
        let result = async {
            sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '5 minutes' WHERE account_id=$1")
                .bind(staff).execute(&pool).await?;
            let character = Uuid::now_v7();
            let world = Uuid::now_v7();
            let now: i64 =
                sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                    .fetch_one(&pool)
                    .await?;
            sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='fixture',complete_through=$1,observed_at=$1 WHERE id=1")
                .bind(now).execute(&pool).await?;
            sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'fixture','1','1',$2,decode(repeat('00',32),'hex'))")
                .bind(owner).bind(now).execute(&pool).await?;
            sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Fixture','AVAILABLE')")
                .bind(owner).bind(character).bind(world).execute(&pool).await?;
            sqlx::query("INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,from_projection_revision,to_projection_revision,projection_epoch,recovery_generation) VALUES($1,$2,$3,1,1,1,1,1)")
                .bind(character).bind(owner).bind(world).execute(&pool).await?;

            let profiles = crate::sanctions::enforcement::Profiles::parse(Some(r#"["MUTE"]"#))?;
            let form = format!(
                "lock_version=1&action=issue_game_sanction&target={owner}&character={character}&profile=MUTE&reason_code=42&public_reason=Repeated+disruption&moderator_notes=&effective_at={now}&expires_at={}",
                now + 3600,
            );
            for (revision, status) in [
                (None, StatusCode::NOT_FOUND),
                (Some("9"), StatusCode::SEE_OTHER),
            ] {
                let app = staff::compose_support_router(
                    pool.clone(),
                    "https://portal.test",
                    &|key| match key {
                        "PORTAL_GAME_ENFORCEMENT_ENABLED" => Some("true".into()),
                        "PORTAL_GAME_ENFORCEMENT_PROFILES" => Some(r#"["MUTE"]"#.into()),
                        "PORTAL_GAME_ENFORCEMENT_POLICY_REVISION" => revision.map(str::to_owned),
                        _ => lookup(key),
                    },
                    Some(profiles),
                )
                .map_err(|error| error.to_string())?;
                let page = app.clone().oneshot(
                    Request::get("/admin/moderation/enforcement/create")
                        .header("host", &host)
                        .header("cookie", &cookie)
                        .body(Body::empty())?,
                ).await?;
                assert_eq!(page.status(), StatusCode::OK);
                let html = String::from_utf8(to_bytes(page.into_body(), 128 * 1024).await?.to_vec())?;
                assert_eq!(html.contains("value=\"issue_game_sanction\""), revision.is_some());

                let request = Uuid::now_v7();
                assert_eq!(
                    staff_post(app, &host, &cookie, &csrf, "moderation/enforcement", request, &form).await?,
                    status
                );
                let bytes = crate::sanctions::enforcement::read_command(&pool, request).await?;
                if revision.is_some() {
                    let command: serde_json::Value =
                        serde_json::from_slice(&bytes.ok_or("missing Apply command")?)?;
                    assert_eq!(command["intent"], "APPLY");
                    assert_eq!(command["policy_revision"], 9);
                } else {
                    assert!(bytes.is_none());
                }
            }
            Ok(())
        }
        .await;
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        return result;
    }
    let app =
        configured_staff_router_from(pool.clone(), &lookup).map_err(|error| error.to_string())?;
    if scenario == Some("game-issuance") {
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'")
            .bind(staff).execute(&pool).await?;
        let profiles = crate::sanctions::enforcement::Profiles::parse(Some(r#"["MUTE"]"#))?;
        let make_app = |revision: Option<&str>| {
            super::staff::compose_support_router(
                pool.clone(),
                "https://portal.test",
                &|key| match key {
                    "PORTAL_GAME_ENFORCEMENT_ENABLED" => Some("true".into()),
                    "PORTAL_GAME_ENFORCEMENT_POLICY_REVISION" => revision.map(str::to_owned),
                    _ => lookup(key),
                },
                Some(profiles),
            )
            .map_err(|error| error.to_string())
        };
        game_issuance(
            &pool,
            make_app(None)?,
            make_app(Some("9"))?,
            &cookie,
            &csrf,
            owner,
        )
        .await?;
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        return Ok(());
    }
    if scenario == Some("report_link") {
        let enforcement_lookup = |key: &str| match key {
            "PORTAL_GAME_ENFORCEMENT_ENABLED" => Some("true".into()),
            "PORTAL_GAME_ENFORCEMENT_PROFILES" => Some(r#"["MUTE"]"#.into()),
            _ => lookup(key),
        };
        let enabled_app = configured_staff_router_from(pool.clone(), &enforcement_lookup)
            .map_err(|error| error.to_string())?;
        check_report_sanction_links(
            &pool,
            enabled_app,
            app,
            &cookie,
            &csrf,
            (report, owner, sanction),
        )
        .await?;
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        return Ok(());
    }
    if scenario == Some("character_issuance") {
        let result = character_issuance(&pool, staff, owner, &cookie, &csrf).await;
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        return result;
    }
    if scenario == Some("typed appeals") {
        let result = browser_typed_appeals(&pool, owner, &cookie, &csrf).await;
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        return result;
    }
    if scenario == Some("report_close") {
        let result = close_reports(&pool, app, owner, (&host, &cookie, &csrf)).await;
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        return result;
    }
    if matches!(scenario, None | Some("review")) {
        let page = app
            .clone()
            .oneshot(
                Request::get("/admin/moderation/enforcement/create")
                    .header("host", &host)
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(page.into_body(), 100_000).await?.to_vec())?;
        assert!(!html.contains("value=\"character_sanction\""));
        let form = format!(
            "lock_version=1&action=character_sanction&create=true&profile=MUTE&target={owner}&character_id={}&status=active&public_reason=Legacy&moderator_notes=&effective_at=1794000000&expires_at=1894000000",
            Uuid::now_v7()
        );
        assert_eq!(
            staff_post(
                app.clone(),
                &host,
                &cookie,
                &csrf,
                "moderation/enforcement",
                Uuid::now_v7(),
                &form
            )
            .await?,
            StatusCode::NOT_FOUND
        );
    }
    if matches!(scenario, Some("appeals" | "appeal_versions")) {
        if scenario == Some("appeal_versions") {
            browser_appeal_versions(&pool, app, owner, staff, &cookie, &csrf).await?;
        } else {
            browser_appeals(&pool, app.clone(), owner, staff, &cookie, &csrf).await?;
            appeal_decision_race(&pool, app, owner, staff, sanction, &cookie, &csrf).await?;
        }
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        return Ok(());
    }
    if scenario == Some("locks") {
        let path = schema.clone();
        let concurrent_pool = sqlx::postgres::PgPoolOptions::new().max_connections(8)
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false),set_config('application_name',$1,false)").bind(path).execute(c).await?;
                Ok(())
            })
        }).connect(&url).await?;
        let concurrent_app = configured_staff_router_from(concurrent_pool.clone(), &lookup)
            .map_err(|e| e.to_string())?;
        for enforcement in [false, true] {
            let mut fence = concurrent_pool.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(71010)")
                .execute(&mut *fence)
                .await?;
            let area = if enforcement {
                "moderation/enforcement"
            } else {
                "moderation/reports"
            };
            let id = if enforcement { sanction } else { report };
            let form = if enforcement {
                format!(
                    "lock_version=1&action=sanction&status=active&target={owner}&category=warning&public_reason=Existing+sanction&moderator_notes=&effective_at=1794000000&expires_at=1894000000"
                )
            } else {
                "lock_version=1&action=moderate&status=reviewing&public_outcome=&moderator_notes=Escalated+for+review"
                    .into()
            };
            let a = concurrent_app.clone();
            let h = host.clone();
            let c = cookie.clone();
            let token = csrf.clone();
            let moderation =
                tokio::spawn(async move { staff_post(a, &h, &c, &token, area, id, &form).await });
            wait_staff_locks(&concurrent_pool, &schema, 1).await?;
            let a = concurrent_app.clone();
            let h = host.clone();
            let c = cookie.clone();
            let token = csrf.clone();
            let ticket_version = 1;
            let reply = tokio::spawn(async move {
                staff_post(
                a,
                &h,
                &c,
                &token,
                "support/tickets",
                ticket,
                &format!(
                    "lock_version={ticket_version}&action=reply&reason=Reviewed+ticket&body=Concurrent+reply&internal=true"
                ),
            )
            .await
            });
            wait_staff_locks(&concurrent_pool, &schema, 2).await?;
            fence.commit().await?;
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(5), moderation).await???,
                StatusCode::SEE_OTHER
            );
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(5), reply).await???,
                StatusCode::SEE_OTHER
            );
            // Restore fixture versions for the existing route assertions below.
            sqlx::query("UPDATE tickets SET lock_version=1 WHERE id=$1")
                .bind(ticket)
                .execute(&pool)
                .await?;
            sqlx::query("UPDATE player_reports SET lock_version=1,status='submitted' WHERE id=$1")
                .bind(report)
                .execute(&pool)
                .await?;
            sqlx::query("UPDATE sanctions SET lock_version=1 WHERE id=$1")
                .bind(sanction)
                .execute(&pool)
                .await?;
        }
        // A duplicate create must wait on the existing resource before it
        // acquires the global role-writer fence.
        let mut resource = concurrent_pool.begin().await?;
        sqlx::query("SELECT id FROM sanctions WHERE id=$1 FOR UPDATE")
            .bind(sanction)
            .execute(&mut *resource)
            .await?;
        let a = concurrent_app.clone();
        let h = host.clone();
        let c = cookie.clone();
        let token = csrf.clone();
        let duplicate = tokio::spawn(async move {
            let form = format!(
                "lock_version=1&action=apply_sanction&target={owner}&category=warning&public_reason=Duplicate&moderator_notes=&duration_hours=1"
            );
            staff_post(a, &h, &c, &token, "moderation/enforcement", sanction, &form).await
        });
        wait_staff_locks(&concurrent_pool, &schema, 1).await?;
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock(71010)")
                .fetch_one(&mut *resource)
                .await?
        );
        resource.commit().await?;
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), duplicate).await???,
            StatusCode::CONFLICT
        );
        concurrent_pool.close().await;
    }
    if scenario == Some("messages") {
        for internal in [false, true] {
            sqlx::query("DELETE FROM ticket_messages WHERE ticket_id=$1")
                .bind(ticket)
                .execute(&pool)
                .await?;
            let mut cursor = Uuid::nil();
            for n in 1..=51 {
                let message = Uuid::now_v7();
                if n == 50 {
                    cursor = message;
                }
                sqlx::query("INSERT INTO ticket_messages(id,ticket_id,author_account_id,author_kind,body,internal) VALUES($1,$2,$3,'staff',$4,$5)")
                .bind(message).bind(ticket).bind(staff).bind(format!("Distinct message {n}")).bind(internal && n==51).execute(&pool).await?;
            }
            let mut next = format!("/admin/support/tickets/{ticket}");
            for page in 0..2 {
                let response = app
                    .clone()
                    .oneshot(
                        Request::get(&next)
                            .header("accept-language", "en")
                            .header("host", &host)
                            .header("cookie", &cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::OK);
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
                if page == 0 {
                    assert!(!html.contains("Distinct message 51"));
                    next = format!("/admin/support/tickets/{ticket}?after={cursor}");
                    assert!(
                        html.contains(&format!("href=\"{next}\"")),
                        "missing message continuation"
                    );
                } else {
                    assert!(html.contains("Distinct message 51"));
                    if internal {
                        assert!(html.contains("Internal"));
                    }
                }
            }
        }
    }
    for (area, id, title) in [
        ("support/tickets", ticket, "Existing ticket"),
        ("moderation/reports", report, "Existing report"),
        ("moderation/enforcement", sanction, "Existing sanction"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/admin/{area}/{id}"))
                    .header("host", &host)
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
        assert!(body.contains(title));
    }
    let post = |area: &'static str, id: Uuid, form: String| {
        let app = app.clone();
        let host = host.clone();
        let cookie = cookie.clone();
        let csrf = csrf.clone();
        async move { staff_post(app, &host, &cookie, &csrf, area, id, &form).await }
    };
    if scenario == Some("duration") {
        check_timed_sanction(&pool, &app, &host, &cookie, &csrf, owner).await?;
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        root.close().await;
        return Ok(());
    }
    assert_eq!(
        post(
            "support/tickets",
            ticket,
            "lock_version=1&action=reply&reason=Reviewed+ticket&body=Staff+reply&internal=false"
                .into()
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM tickets WHERE id=$1")
            .bind(ticket)
            .fetch_one(&pool)
            .await?,
        "waiting_user"
    );
    assert_eq!(
        post(
            "support/tickets",
            ticket,
            "lock_version=1&action=ticket_status&reason=Reviewed+ticket&status=closed".into()
        )
        .await?,
        StatusCode::CONFLICT
    );
    let before_notes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM notifications WHERE account_id=$1")
            .bind(owner)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        post(
            "support/tickets",
            ticket,
            "lock_version=2&action=reply&reason=Reviewed+ticket&body=Private+internal+note&internal=true".into()
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM notifications WHERE account_id=$1")
            .bind(owner)
            .fetch_one(&pool)
            .await?,
        before_notes
    );
    assert_eq!(
        post(
            "support/tickets",
            ticket,
            "lock_version=3&action=ticket_status&reason=Reviewed+ticket&status=resolved".into()
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    let report_snapshot = || {
        sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT to_jsonb(r) FROM player_reports r WHERE id=$1",
        )
        .bind(report)
        .fetch_one(&pool)
    };
    let audit_count = || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_log WHERE target=$1")
            .bind(report.to_string())
            .fetch_one(&pool)
    };
    let before_report = report_snapshot().await?;
    let before_audit = audit_count().await?;
    assert_eq!(
        post(
            "moderation/reports",
            report,
            "lock_version=1&action=moderate&status=reviewing&public_outcome=&moderator_notes=Replacement&clear_moderator_notes=true"
                .into(),
        )
        .await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(report_snapshot().await?, before_report);
    assert_eq!(audit_count().await?, before_audit);
    assert_eq!(post("moderation/reports",report,"lock_version=1&action=moderate&status=rejected&public_outcome=Reviewed&moderator_notes=Private".into()).await?,StatusCode::SEE_OTHER);
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT status FROM player_reports WHERE id=$1 AND rejected_at IS NOT NULL"
        )
        .bind(report)
        .fetch_one(&pool)
        .await?,
        "rejected"
    );
    let atlas_report: Uuid = sqlx::query_scalar(
        "INSERT INTO atlas_map_reports(account_id,x,y,floor,description,created_at)
         VALUES($1,123,456,7,'Correct the trail marker',now()-interval '35 days') RETURNING id",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    sqlx::query("UPDATE accounts SET locale='pl' WHERE id=$1")
        .bind(owner)
        .execute(&pool)
        .await?;
    for (version, status, note, expected) in [
        (1, "actioned", "", StatusCode::UNPROCESSABLE_ENTITY),
        (1, "reviewing", "", StatusCode::SEE_OTHER),
        (1, "rejected", "Missing+detail", StatusCode::CONFLICT),
        (2, "rejected", "Missing+detail", StatusCode::SEE_OTHER),
        (3, "actioned", "Marker+updated", StatusCode::CONFLICT),
    ] {
        let form = format!(
            "lock_version={version}&action=moderate&status={status}&public_outcome={note}&moderator_notes=Map+review"
        );
        assert_eq!(
            post("moderation/reports", atlas_report, form).await?,
            expected
        );
    }
    let reports = crate::reports::Reports::new(
        pool.clone(),
        crate::reports::Policy {
            enabled: true,
            ..Default::default()
        },
    );
    let atlas = reports
        .list(owner, 1)
        .await?
        .into_iter()
        .find(|row| row.id == atlas_report)
        .ok_or("recently decided Atlas report missing from history")?;
    assert_eq!(atlas.status, "rejected");
    assert_eq!(atlas.public_outcome.as_deref(), Some("Missing detail"));
    let notice: String = sqlx::query_scalar(
        "SELECT body FROM notifications WHERE account_id=$1 AND body LIKE '%Missing detail%'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert!(notice.contains("Odrzucone\nMissing detail"));
    assert!(matches!(
        reports.get(staff, atlas_report).await,
        Err(crate::reports::Error::NotFound)
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log WHERE action='support.report_status_changed' AND target=$1"
        )
        .bind(atlas_report.to_string())
        .fetch_one(&pool)
        .await?,
        2
    );
    let detail = app
        .clone()
        .oneshot(
            Request::get(format!("/admin/moderation/enforcement/{sanction}"))
                .header("host", &host)
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(detail.into_body(), 100_000).await?.to_vec())?;
    let (_, appeal_form) = html
        .split_once("name=\"action\" value=\"appeal\"")
        .ok_or("missing appeal action")?;
    let (appeal_form, _) = appeal_form
        .split_once("</form>")
        .ok_or("missing appeal form end")?;
    assert!(appeal_form.contains("<option value=\"reviewing\""));
    assert_eq!(post("moderation/enforcement",sanction,format!("lock_version=1&action=sanction&status=active&target={owner}&category=warning&public_reason=Updated&moderator_notes=Private&effective_at=1794000000&expires_at=1894000000")).await?,StatusCode::SEE_OTHER);
    assert_eq!(
        post(
            "moderation/enforcement",
            sanction,
            "lock_version=2&action=appeal&reason=Reviewed+appeal&appeal_status=reviewing&appeal_outcome=".into()
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    let reviewing: (String, Option<String>) =
        sqlx::query_as("SELECT status,outcome FROM support_appeal_workflows WHERE sanction_id=$1")
            .bind(sanction)
            .fetch_one(&pool)
            .await?;
    assert_eq!(reviewing, ("reviewing".into(), None));
    sqlx::query("CREATE FUNCTION reject_appeal_audit() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''audit unavailable''; END'").execute(&pool).await?;
    sqlx::query("CREATE TRIGGER reject_appeal_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION reject_appeal_audit()").execute(&pool).await?;
    let notification_count: i64 = sqlx::query_scalar("SELECT count(*) FROM notifications")
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        post(
            "moderation/enforcement",
            sanction,
            "lock_version=4&action=appeal&reason=Reviewed+appeal&appeal_status=accepted&appeal_outcome=Accepted".into()
        )
        .await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM sanctions WHERE id=$1")
            .bind(sanction)
            .fetch_one(&pool)
            .await?,
        "active"
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT status FROM support_appeal_workflows WHERE sanction_id=$1"
        )
        .bind(sanction)
        .fetch_one(&pool)
        .await?,
        "reviewing"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM notifications")
            .fetch_one(&pool)
            .await?,
        notification_count
    );
    sqlx::query("DROP TRIGGER reject_appeal_audit ON audit_log")
        .execute(&pool)
        .await?;
    assert_eq!(
        post(
            "moderation/enforcement",
            sanction,
            "lock_version=4&action=appeal&reason=Reviewed+appeal&appeal_status=accepted&appeal_outcome=Accepted".into()
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM sanctions WHERE id=$1")
            .bind(sanction)
            .fetch_one(&pool)
            .await?,
        "revoked"
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT status FROM support_appeal_workflows WHERE sanction_id=$1"
        )
        .bind(sanction)
        .fetch_one(&pool)
        .await?,
        "accepted"
    );
    let (prior, decided): (String, String) = sqlx::query_as(
        "SELECT before->>'appeal_status', after->>'appeal_status' FROM audit_log
         WHERE action='support.enforcement_appeal_updated' AND target=$1
           AND after->>'appeal_status'='accepted'",
    )
    .bind(sanction.to_string())
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        (prior.as_str(), decided.as_str()),
        ("reviewing", "accepted")
    );
    let start: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await?;
    let create_legacy = |effective_at, expires_at| {
        format!(
            "lock_version=1&action=sanction&create=true&status=active&target={owner}&category=warning&public_reason=Original+public+reason&moderator_notes=Original+private+notes&effective_at={effective_at}&expires_at={expires_at}"
        )
    };
    if scenario == Some("expiry") {
        let oversized = Uuid::now_v7();
        assert_eq!(
            post(
                "moderation/enforcement",
                oversized,
                create_legacy(start, start + 8760 * 3600 + 1)
            )
            .await?,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            post(
                "moderation/enforcement",
                oversized,
                create_legacy(start, start + 3599)
            )
            .await?,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            post(
                "moderation/enforcement",
                oversized,
                create_legacy(start - 7200, start - 3600)
            )
            .await?,
            StatusCode::CONFLICT
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sanctions WHERE id=$1")
                .bind(oversized)
                .fetch_one(&pool)
                .await?,
            0
        );
    }
    let created = Uuid::now_v7();
    let end = start + 8760 * 3600;
    assert_eq!(
        post("moderation/enforcement", created, create_legacy(start, end)).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sanctions WHERE id=$1")
            .bind(created)
            .fetch_one(&pool)
            .await?,
        1
    );
    assert!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM notifications WHERE account_id=$1")
            .bind(owner)
            .fetch_one(&pool)
            .await?
            >= 4
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM email_outbox WHERE account_id=$1 AND text_body LIKE '%Private%'"
        )
        .bind(owner)
        .fetch_one(&pool)
        .await?,
        0
    );
    assert!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM email_outbox WHERE account_id=$1")
            .bind(owner)
            .fetch_one(&pool)
            .await?
            >= 4
    );
    sqlx::query("CREATE FUNCTION reject_staff_support_audit() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''audit unavailable''; END'").execute(&pool).await?;
    sqlx::query("CREATE TRIGGER reject_staff_support_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION reject_staff_support_audit()").execute(&pool).await?;
    assert_eq!(
        post(
            "moderation/reports",
            report,
            "lock_version=2&action=moderate&status=closed&public_outcome=Closed&moderator_notes=Moderation+complete"
                .into()
        )
        .await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM player_reports WHERE id=$1")
            .bind(report)
            .fetch_one(&pool)
            .await?,
        "rejected"
    );
    sqlx::query("DROP TRIGGER reject_staff_support_audit ON audit_log")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(owner)
        .execute(&pool)
        .await?;
    assert_eq!(
        post(
            "support/tickets",
            ticket,
            "lock_version=4&action=ticket_status&status=closed".into()
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM tickets WHERE id=$1")
            .bind(ticket)
            .fetch_one(&pool)
            .await?,
        "closed"
    );
    assert_eq!(post("moderation/enforcement",created,format!("lock_version=1&action=sanction&status=revoked&target={owner}&category=warning&public_reason=Revoked&moderator_notes=&effective_at=1794000000&expires_at=1894000000")).await?,StatusCode::SEE_OTHER);
    assert_eq!(
        post(
            "moderation/reports",
            report,
            "lock_version=2&action=moderate&status=closed&public_outcome=Closed&moderator_notes="
                .into()
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(report_snapshot().await?["moderator_notes"], "Private");
    let detail = app
        .clone()
        .oneshot(
            Request::get(format!("/admin/moderation/reports/{atlas_report}"))
                .header("host", &host)
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(detail.into_body(), 100_000).await?.to_vec())?;
    assert!(html.contains("name=\"clear_moderator_notes\""));
    assert_eq!(
        post("moderation/reports", atlas_report,
            "lock_version=3&action=moderate&status=closed&public_outcome=Closed&clear_moderator_notes=true".into()
        ).await?,
        StatusCode::SEE_OTHER
    );
    let notes: Option<String> =
        sqlx::query_scalar("SELECT moderator_notes FROM atlas_map_reports WHERE id=$1")
            .bind(atlas_report)
            .fetch_one(&pool)
            .await?;
    assert_eq!(notes, None);
    if scenario == Some("review") {
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        return Ok(());
    }
    let pending = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'synthetic-hash','pending_verification','en')").bind(pending).bind(format!("{pending}@example.invalid")).execute(&pool).await?;
    let pending_report:Uuid=sqlx::query_scalar("INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference) VALUES($1,$2,'player','conduct','Pending reporter') RETURNING id").bind(pending).bind(Uuid::now_v7()).fetch_one(&pool).await?;
    assert_eq!(post("moderation/reports",pending_report,"lock_version=1&action=moderate&status=rejected&public_outcome=Reviewed&moderator_notes=Reviewed+evidence".into()).await?,StatusCode::SEE_OTHER);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM notifications WHERE account_id=$1")
            .bind(pending)
            .fetch_one(&pool)
            .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM email_outbox WHERE account_id=$1")
            .bind(pending)
            .fetch_one(&pool)
            .await?,
        0
    );
    let permanent:Uuid=sqlx::query_scalar("INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,created_by,approved_by) VALUES($1,'suspension','active','Permanent',now(),$2,$1) RETURNING id").bind(owner).bind(staff).fetch_one(&pool).await?;
    sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id,status,message) VALUES($1,$2,'requested','Please review this decision')").bind(permanent).bind(owner).execute(&pool).await?;
    if scenario == Some("expiry") {
        let audit_before: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log")
            .fetch_one(&pool)
            .await?;
        let notifications_before: i64 = sqlx::query_scalar("SELECT count(*) FROM notifications")
            .fetch_one(&pool)
            .await?;
        let emails_before: i64 = sqlx::query_scalar("SELECT count(*) FROM email_outbox")
            .fetch_one(&pool)
            .await?;
        assert_eq!(post("moderation/enforcement",permanent,format!("lock_version=1&action=sanction&status=expired&target={owner}&category=suspension&public_reason=Permanent&moderator_notes=&effective_at=1794000000&expires_at=1894000000")).await?,StatusCode::CONFLICT);
        assert!(sqlx::query_scalar::<_,bool>("SELECT expires_at IS NULL AND status='active' AND lock_version=1 FROM sanctions WHERE id=$1").bind(permanent).fetch_one(&pool).await?);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_log")
                .fetch_one(&pool)
                .await?,
            audit_before
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM notifications")
                .fetch_one(&pool)
                .await?,
            notifications_before
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM email_outbox")
                .fetch_one(&pool)
                .await?,
            emails_before
        );
    }
    let mut owner_tx = pool.begin().await?;
    sqlx::query("SELECT id FROM sanctions WHERE id=$1 FOR UPDATE")
        .bind(permanent)
        .fetch_one(&mut *owner_tx)
        .await?;
    crate::appeals::Appeals { enabled: true }
        .change(
            &mut owner_tx,
            owner,
            permanent,
            1,
            crate::appeals::Action::Acknowledge,
        )
        .await?;
    owner_tx.commit().await?;
    assert_eq!(post("moderation/enforcement",permanent,format!("lock_version=1&action=sanction&status=revoked&target={owner}&category=suspension&public_reason=Revoked&moderator_notes=&effective_at=1794000000&expires_at=1894000000")).await?,StatusCode::CONFLICT);
    assert_eq!(post("moderation/enforcement",permanent,format!("lock_version=2&action=sanction&status=revoked&target={owner}&category=suspension&public_reason=Revoked&moderator_notes=&effective_at=1794000000&expires_at=1894000000")).await?,StatusCode::SEE_OTHER);
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT expires_at IS NULL AND status='revoked' FROM sanctions WHERE id=$1"
        )
        .bind(permanent)
        .fetch_one(&pool)
        .await?
    );
    let lapsed = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO sanctions(id,account_id,category,status,public_reason,effective_at,expires_at,created_by)
         VALUES ($1,$2,'warning','active','Lapsed sanction',now()-interval '2 hours',now()-interval '1 hour',$3)",
    )
    .bind(lapsed)
    .bind(owner)
    .bind(staff)
    .execute(&pool)
    .await?;
    let response = app
        .clone()
        .oneshot(
            Request::get(format!("/admin/moderation/enforcement/{lapsed}"))
                .header("host", &host)
                .header("accept-language", "en")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains("<p>Expired</p>"));
    assert!(!html.contains("value=\"revoke_sanction\""));
    assert_eq!(
        post(
            "moderation/enforcement",
            lapsed,
            "lock_version=1&action=revoke_sanction&public_reason=Reviewed".into(),
        )
        .await?,
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(
            "moderation/enforcement",
            lapsed,
            format!("lock_version=1&action=sanction&status=revoked&target={owner}&category=warning&public_reason=Reviewed&moderator_notes=&effective_at={start}&expires_at={end}"),
        )
        .await?,
        StatusCode::CONFLICT
    );
    let row: (String, i64) =
        sqlx::query_as("SELECT status,lock_version FROM sanctions WHERE id=$1")
            .bind(lapsed)
            .fetch_one(&pool)
            .await?;
    assert_eq!(row, ("active".into(), 1));
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    root.close().await;
    eprintln!("{test_name} duration: {:?}", started.elapsed());
    Ok(())
}
async fn check_timed_sanction(
    pool: &PgPool,
    app: &Router,
    host: &str,
    cookie: &str,
    csrf: &str,
    owner: Uuid,
) -> TestResult {
    let area = "moderation/enforcement";
    let get = |path: String| async move {
        let request = Request::get(path)
            .header("host", host)
            .header("cookie", cookie)
            .body(Body::empty())?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(app.clone().oneshot(request).await?)
    };
    let create = get(format!("/admin/{area}/create")).await?;
    assert_eq!(create.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(create.into_body(), 100_000).await?.to_vec())?;
    let create_form = html
        .split("<form ")
        .find(|part| part.contains(r#"name="action" value="apply_sanction""#))
        .ok_or("missing timed sanction form")?;
    assert!(create_form.contains(r#"name="duration_hours" min="1" max="8760" required"#));
    let id: Uuid = create_form
        .split_once(&format!(r#"action="/admin/{area}/"#))
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("missing action target")?
        .0
        .parse()?;
    let submit = |form: String| async move {
        staff_post(app.clone(), host, cookie, csrf, area, id, &form).await
    };
    let apply = |hours| {
        format!(
            "lock_version=1&action=apply_sanction&target={owner}&category=warning&public_reason=Original+reason&moderator_notes=&duration_hours={hours}"
        )
    };
    assert_eq!(submit(apply(0)).await?, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        staff_post(app.clone(), host, cookie, "wrong", area, id, &apply(3)).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(submit(apply(3)).await?, StatusCode::SEE_OTHER);
    let row: (Uuid, String, i64) = sqlx::query_as(
        "SELECT account_id,status,extract(epoch FROM expires_at-effective_at)::bigint FROM sanctions WHERE id=$1",
    ).bind(id).fetch_one(pool).await?;
    assert_eq!(row, (owner, "active".into(), 10_800));
    let detail = get(format!("/admin/{area}/{id}")).await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let body = String::from_utf8(to_bytes(detail.into_body(), 100_000).await?.to_vec())?;
    assert!(body.contains(r#"name="action" value="revoke_sanction""#));
    let lift = |version| {
        format!("lock_version={version}&action=revoke_sanction&public_reason=Lift+reason")
    };
    assert_eq!(submit(lift(2)).await?, StatusCode::CONFLICT);
    assert_eq!(submit(lift(1)).await?, StatusCode::SEE_OTHER);
    let row: (String, i64, String) =
        sqlx::query_as("SELECT status,lock_version,public_reason FROM sanctions WHERE id=$1")
            .bind(id)
            .fetch_one(pool)
            .await?;
    assert_eq!(row, ("revoked".into(), 2, "Original reason".into()));
    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_log WHERE target=$1 AND (after->>'reason_sha256') ~ '^[0-9a-f]{64}$' ORDER BY id",
    ).bind(id.to_string()).fetch_all(pool).await?;
    assert_eq!(
        actions,
        [
            "support.enforcement_sanction_applied",
            "support.enforcement_sanction_revoked"
        ]
    );
    Ok(())
}

async fn close_reports(
    pool: &PgPool,
    app: Router,
    owner: Uuid,
    (host, cookie, csrf): (&str, &str, &str),
) -> TestResult {
    let area = "moderation/reports";
    for atlas in [false, true] {
        for (notes_fields, expected_notes) in [
            ("moderator_notes=", Some("Existing private note")),
            ("moderator_notes=+%09%0A", Some("Existing private note")),
            ("moderator_notes=+%09&clear_moderator_notes=true", None),
            ("moderator_notes=++New+note++", Some("New note")),
        ] {
            let id: Uuid = if atlas {
                sqlx::query_scalar(
                    "INSERT INTO atlas_map_reports(account_id,x,y,floor,description)
                     VALUES($1,123,456,7,'Correct the trail marker') RETURNING id",
                )
                .bind(owner)
                .fetch_one(pool)
                .await?
            } else {
                sqlx::query_scalar(
                    "INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference)
                     VALUES($1,$2,'player','conduct','Existing report') RETURNING id",
                )
                .bind(owner)
                .bind(Uuid::now_v7())
                .fetch_one(pool)
                .await?
            };
            assert_eq!(
                staff_post(app.clone(), host, cookie, csrf, area, id,
                    "lock_version=1&action=moderate&status=rejected&public_outcome=Reviewed&moderator_notes=Existing+private+note",
                ).await?,
                StatusCode::SEE_OTHER
            );
            let page = app
                .clone()
                .oneshot(
                    Request::get(format!("/admin/{area}/{id}"))
                        .header("host", host)
                        .header("cookie", cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(page.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(page.into_body(), 100000).await?.to_vec())?;
            let close = "lock_version=2&action=moderate&status=closed&public_outcome=Closed";
            for (token, fields, status) in [
                ("invalid", notes_fields, StatusCode::FORBIDDEN),
                (
                    csrf,
                    "moderator_notes=Replacement&clear_moderator_notes=true",
                    StatusCode::UNPROCESSABLE_ENTITY,
                ),
                (csrf, notes_fields, StatusCode::SEE_OTHER),
            ] {
                assert_eq!(
                    staff_post(
                        app.clone(),
                        host,
                        cookie,
                        token,
                        area,
                        id,
                        &format!("{close}&{fields}")
                    )
                    .await?,
                    status,
                    "atlas={atlas}, fields={fields}"
                );
            }
            assert!(
                html.contains("type=\"checkbox\" name=\"clear_moderator_notes\" value=\"true\"")
            );
            let (status, version, stored_notes): (String, i64, Option<String>) = sqlx::query_as(
                "SELECT status,lock_version,moderator_notes FROM support_report_queue WHERE id=$1",
            )
            .bind(id)
            .fetch_one(pool)
            .await?;
            assert_eq!(
                (status.as_str(), version, stored_notes.as_deref()),
                ("closed", 3, expected_notes)
            );
        }
    }
    Ok(())
}

async fn game_sanction_notice(
    pool: &PgPool,
    staff: Uuid,
    owner: Uuid,
    cookie: &str,
    csrf: &str,
    test_name: &str,
) -> TestResult {
    let character = Uuid::now_v7();
    let world = Uuid::now_v7();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(pool)
            .await?;
    sqlx::query(
        "UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',
                 source_authority='fixture',complete_through=$1,observed_at=$1 WHERE id=1",
    )
    .bind(now)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_character_snapshots(account_id,source_authority,
                 projection_epoch,projection_revision,source_observed_at,content_digest)
                 VALUES($1,'fixture','1','1',$2,decode(repeat('00',32),'hex'))",
    )
    .bind(owner)
    .bind(now)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
                 VALUES($1,$2,$3,'Sanction Fixture','AVAILABLE')",
    )
    .bind(owner)
    .bind(character)
    .bind(world)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,
                 character_revision,from_projection_revision,to_projection_revision,
                 projection_epoch,recovery_generation,accepted_at)
                 VALUES($1,$2,$3,1,1,1,1,1,now()-interval '1 hour')",
    )
    .bind(character)
    .bind(owner)
    .bind(world)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
                 SELECT $1,id FROM roles WHERE key='game_master_senior'",
    )
    .bind(staff)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled)
                 VALUES($1,'support',true,true)",
    )
    .bind(owner)
    .execute(pool)
    .await?;

    let profiles = crate::sanctions::enforcement::Profiles::parse(Some(r#"["MUTE"]"#))?;
    let app = configured_support_router_with_enforcement(
        pool.clone(),
        "https://portal.example.test",
        profiles,
    )
    .map_err(|error| error.to_string())?;
    let key = Uuid::now_v7();
    let form = format!(
        "lock_version=1&action=issue_game_sanction&profile=MUTE&target={owner}&character={character}&reason_code=7&public_reason=Chat+conduct&moderator_notes=Private+staff+note&effective_at={now}&expires_at={}",
        now + 3600
    );
    let submit = |form| {
        staff_post(
            app.clone(),
            "staff.test",
            cookie,
            csrf,
            "moderation/enforcement",
            key,
            form,
        )
    };
    let counts = || {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM support_enforcement_commands),
                    (SELECT count(*) FROM notifications), (SELECT count(*) FROM email_outbox)",
        )
        .fetch_one(pool)
    };
    assert_eq!(submit(&form).await?, StatusCode::FORBIDDEN);
    assert_eq!(
        counts().await?,
        (0, 0, 0),
        "missing sudo must leave no effects"
    );
    sqlx::query(
        "UPDATE web_sessions SET sudo_until=now()+interval '5 minutes' WHERE account_id=$1",
    )
    .bind(staff)
    .execute(pool)
    .await?;

    assert_eq!(submit(&form).await?, StatusCode::SEE_OTHER);
    assert_eq!(
        counts().await?,
        (1, 1, 1),
        "fresh Apply must publish one command and enqueue one Support notice and email"
    );
    assert_eq!(submit(&form).await?, StatusCode::SEE_OTHER);
    let conflicting = form.replace("Chat+conduct", "Changed+reason");
    assert_eq!(submit(&conflicting).await?, StatusCode::CONFLICT);

    let commands: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT operation_id,intent FROM support_enforcement_commands")
            .fetch_all(pool)
            .await?;
    assert_eq!(commands, [(key, "APPLY".to_owned())]);
    let notices: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT account_id,body FROM notifications WHERE category='support'")
            .fetch_all(pool)
            .await?;
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0, owner);
    assert!(notices[0].1.contains("Chat conduct"));
    assert!(!notices[0].1.contains("Private staff note"));
    let emails: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT account_id,text_body FROM email_outbox WHERE template_kind='support'",
    )
    .fetch_all(pool)
    .await?;
    assert_eq!(emails.len(), 1);
    assert_eq!(emails[0].0, owner);
    assert!(emails[0].1.contains("Chat conduct"));
    assert!(!emails[0].1.contains("Private staff note"));
    if test_name != "postgres_staff_game_sanction_notifies_once" {
        let stream = sqlx::query_scalar(
            "SELECT sanction_stream_id FROM support_enforcement_commands WHERE operation_id=$1",
        )
        .bind(key)
        .fetch_one(pool)
        .await?;
        confirm_browser_command(pool, key, 1, "APPLIED").await?;
        let owner_cookie = game_owner_cookie(pool, owner, csrf).await?;
        let owner_path = format!("/en/account/sanctions/{stream}");
        let owner_app = crate::appeals::router(pool.clone(), "https://staff.test");
        let filed = enforcement_browser_request(
            &owner_app,
            &owner_path,
            &owner_cookie,
            "en",
            Some(format!(
                "_csrf={csrf}&version=1&action=submit&message=Please+review"
            )),
        )
        .await?;
        assert_eq!(filed.status(), StatusCode::SEE_OTHER);
        let review = GameReview {
            pool,
            app,
            staff,
            stream,
            cookie,
            csrf,
        };
        if test_name == "postgres_console_replace_and_revoke_keep_support_policy" {
            review.correct_in_console(profiles, character).await?;
        } else {
            record_legacy_expiry_refusal(pool, profiles, key).await?;
            review.approve_without_console().await?;
        }
    }
    Ok(())
}

struct GameReview<'a> {
    pool: &'a PgPool,
    app: Router,
    staff: Uuid,
    stream: Uuid,
    cookie: &'a str,
    csrf: &'a str,
}

impl GameReview<'_> {
    fn path(&self) -> String {
        format!("/admin/moderation/enforcement/{}", self.stream)
    }

    async fn step_up(
        &self,
    ) -> std::result::Result<(String, String), Box<dyn std::error::Error + Send + Sync>> {
        let path = format!("{}/step-up", self.path());
        let page =
            enforcement_browser_request(&self.app, &self.path(), self.cookie, "en", None).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = browser_html(page).await?;
        assert!(html.contains(&path));
        assert!(html.contains("Confirm identity to approve a Game appeal"));

        let code = totp_rs::TOTP::new(
            totp_rs::Algorithm::SHA1,
            6,
            1,
            30,
            GAME_REVIEW_SECRET.to_vec(),
        )?
        .generate_current()?;
        let form = format!("_csrf={}&code={code}", self.csrf);
        let response =
            enforcement_browser_request(&self.app, &path, self.cookie, "en", Some(form)).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()["location"], self.path());
        let rotated = response
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter_map(|value| value.split(';').next())
            .find(|value| value.starts_with("__Host-oteryn_session=") && *value != self.cookie)
            .ok_or("missing rotated session cookie")?
            .to_owned();
        let page =
            enforcement_browser_request(&self.app, &self.path(), &rotated, "pl", None).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = browser_html(page).await?;
        assert!(html.contains("Potwierdź tożsamość"));
        let csrf = browser_field(&html, "_csrf")?.to_owned();
        let replay = format!("_csrf={csrf}&code={code}");
        assert_eq!(
            enforcement_browser_request(&self.app, &path, &rotated, "en", Some(replay))
                .await?
                .status(),
            StatusCode::FORBIDDEN,
        );
        Ok((rotated, csrf))
    }

    async fn approve_without_console(self) -> TestResult {
        use crate::sanctions::enforcement::{Profiles, configured_browser};

        let path = self.path();
        let step = format!("{path}/step-up");
        let app_off = staff::compose_support_router(
            self.pool.clone(),
            "https://staff.test",
            &|key| match key {
                "PORTAL_GAME_ENFORCEMENT_ENABLED" => None,
                _ => std::env::var(key).ok(),
            },
            Some(Profiles::parse(Some(r#"["MUTE"]"#))?),
        )
        .map_err(|error| error.to_string())?;
        let forbidden = format!("_csrf={}&code=bad", self.csrf);
        let page = enforcement_browser_request(&app_off, &path, self.cookie, "en", None).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = browser_html(page).await?;
        assert!(!html.contains(&step) && !html.contains("value=\"accepted\""));
        assert_eq!(
            enforcement_browser_request(
                &app_off,
                &step,
                self.cookie,
                "en",
                Some(forbidden.clone())
            )
            .await?
            .status(),
            StatusCode::NOT_FOUND,
        );
        let console = configured_browser(self.pool.clone(), Profiles::parse(Some(r#"["MUTE"]"#))?)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            enforcement_browser_request(
                &console,
                "/admin/console/enforcement",
                self.cookie,
                "en",
                None
            )
            .await?
            .status(),
            StatusCode::NOT_FOUND
        );
        let accept =
            "lock_version=2&action=appeal&appeal_status=accepted&appeal_outcome=Review+confirmed";
        let approve = async |app, cookie: &str, csrf: &str| {
            staff_post(
                app,
                "staff.test",
                cookie,
                csrf,
                "moderation/enforcement",
                self.stream,
                accept,
            )
            .await
        };
        assert_eq!(
            approve(self.app.clone(), self.cookie, self.csrf).await?,
            StatusCode::FORBIDDEN
        );
        sqlx::query(
            "UPDATE web_sessions SET data=jsonb_set(data, '{admin_control_step_up}',
                    jsonb_build_object('account', account_id, 'step_up_at',
                        floor(extract(epoch FROM clock_timestamp()))::bigint - 301))
             WHERE account_id=$1",
        )
        .bind(self.staff)
        .execute(self.pool)
        .await?;
        assert_eq!(
            approve(self.app.clone(), self.cookie, self.csrf).await?,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            enforcement_browser_request(
                &self.app,
                &step,
                self.cookie,
                "pl",
                Some("code=bad".into())
            )
            .await?
            .status(),
            StatusCode::FORBIDDEN,
        );
        let role = |add| async move {
            let sql = if add {
                "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'"
            } else {
                "DELETE FROM account_roles WHERE account_id=$1 AND role_id=(SELECT id FROM roles WHERE key='game_master_senior')"
            };
            sqlx::query(sql).bind(self.staff).execute(self.pool).await
        };
        role(false).await?;
        let page = enforcement_browser_request(&self.app, &path, self.cookie, "pl", None).await?;
        assert_eq!(page.status(), StatusCode::OK);
        assert!(!browser_html(page).await?.contains(&step));
        assert_eq!(
            enforcement_browser_request(
                &self.app,
                &step,
                self.cookie,
                "en",
                Some(forbidden.clone())
            )
            .await?
            .status(),
            StatusCode::FORBIDDEN,
        );
        role(true).await?;
        assert_eq!(
            enforcement_browser_request(&self.app, &step, self.cookie, "en", Some(forbidden))
                .await?
                .status(),
            StatusCode::BAD_REQUEST,
        );
        let (cookie, csrf) = self.step_up().await?;
        assert_eq!(
            approve(app_off, &cookie, &csrf).await?,
            StatusCode::SERVICE_UNAVAILABLE
        );
        sqlx::query(
            "ALTER TABLE support_enforcement_commands ADD CONSTRAINT fixture_refuses_revoke
             CHECK (intent <> 'REVOKE')",
        )
        .execute(self.pool)
        .await?;
        assert_eq!(
            approve(self.app.clone(), &cookie, &csrf).await?,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let pending: (String, bool) = sqlx::query_as(
            "SELECT a.status,d.revoked
             FROM support_appeal_workflows a JOIN support_sanction_export_revisions d
                 ON d.sanction_stream_id=a.sanction_id
             WHERE a.sanction_id=$1 ORDER BY d.decision_revision DESC LIMIT 1",
        )
        .bind(self.stream)
        .fetch_one(self.pool)
        .await?;
        assert_eq!(pending, ("requested".into(), false));
        sqlx::query(
            "ALTER TABLE support_enforcement_commands DROP CONSTRAINT fixture_refuses_revoke",
        )
        .execute(self.pool)
        .await?;

        assert_eq!(
            approve(self.app.clone(), &cookie, &csrf).await?,
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            approve(self.app.clone(), &cookie, &csrf).await?,
            StatusCode::CONFLICT
        );
        let (appeal, status, exported, wire): (String, String, bool, serde_json::Value) =
            sqlx::query_as(
                "SELECT a.status,s.status,d.revoked,convert_from(c.command,'UTF8')::jsonb
             FROM sanctions s JOIN support_appeal_workflows a ON a.sanction_id=s.id
             JOIN support_sanction_export_revisions d ON d.sanction_stream_id=s.id
             JOIN support_enforcement_commands c ON c.sanction_stream_id=s.id
                AND c.decision_revision=d.decision_revision
             WHERE s.id=$1 AND c.intent='REVOKE'",
            )
            .bind(self.stream)
            .fetch_one(self.pool)
            .await?;
        assert_eq!(
            (appeal.as_str(), status.as_str(), exported),
            ("accepted", "revoked", true)
        );
        assert_eq!(wire["policy_revision"], 9);
        let verified: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='admin.control.totp.verified'",
        ).bind(self.staff).fetch_one(self.pool).await?;
        assert_eq!(verified, 1);
        let html =
            browser_html(enforcement_browser_request(&self.app, &path, &cookie, "en", None).await?)
                .await?;
        assert!(!html.contains(&step));
        Ok(())
    }

    async fn correct_in_console(
        self,
        profiles: crate::sanctions::enforcement::Profiles,
        character: Uuid,
    ) -> TestResult {
        use crate::sanctions::enforcement::{configured_browser, read_command};

        let console =
            configured_browser(self.pool.clone(), profiles).map_err(|error| error.to_string())?;
        let (cookie, _) = self.step_up().await?;
        for (action, lang, revision) in [("replace", "pl", 2), ("revoke", "en", 3)] {
            let path = format!("/admin/console/enforcement?lang={lang}&character={character}");
            let page = enforcement_browser_request(&console, &path, &cookie, lang, None).await?;
            assert_eq!(page.status(), StatusCode::OK);
            let html = browser_html(page).await?;
            let (_, form) = html
                .split_once(&format!("data-action=\"{action}\">"))
                .ok_or("missing correction form")?;
            let operation: Uuid = browser_field(form, "operation")?.parse()?;
            let proof = browser_field(form, "proof")?;
            let csrf = browser_field(form, "_csrf")?;
            let version = browser_field(form, "version")?;
            let form = format!(
                "_csrf={csrf}&profile=MUTE&intent={action}&operation={operation}&proof={proof}&version={version}&reason=rule_violation{}",
                if action == "replace" {
                    "&minutes=20"
                } else {
                    ""
                },
            );
            let forged = form.replace(proof, &"A".repeat(86));
            assert_eq!(
                enforcement_browser_request(&console, &path, &cookie, lang, Some(forged))
                    .await?
                    .status(),
                StatusCode::CONFLICT,
            );
            assert!(read_command(self.pool, operation).await?.is_none());
            for _ in 0..2 {
                assert_eq!(
                    enforcement_browser_request(&console, &path, &cookie, lang, Some(form.clone()))
                        .await?
                        .status(),
                    StatusCode::SEE_OTHER,
                );
            }
            let bytes = read_command(self.pool, operation)
                .await?
                .ok_or("correction command not published")?;
            let wire: serde_json::Value = serde_json::from_slice(&bytes)?;
            assert_eq!(wire["policy_revision"], 9);
            assert_eq!(wire["decision_revision"], revision);
            assert_eq!(wire["prior_decision_revision"], revision - 1);
            assert_eq!(wire["sanction_stream_id"], self.stream.to_string());
            if action == "replace" {
                confirm_browser_command(self.pool, operation, revision, "REPLACED").await?;
            }
        }
        Ok(())
    }
}

async fn enforcement_browser_request(
    app: &Router,
    path: &str,
    cookie: &str,
    lang: &str,
    form: Option<String>,
) -> std::result::Result<axum::response::Response, Box<dyn std::error::Error + Send + Sync>> {
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;

    let request = Request::builder()
        .method(if form.is_some() { "POST" } else { "GET" })
        .uri(path)
        .header("host", "staff.test")
        .header("origin", "https://staff.test")
        .header("cookie", cookie)
        .header("accept-language", lang)
        .header("content-type", "application/x-www-form-urlencoded")
        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
        .body(form.map_or_else(Body::empty, Body::from))?;
    Ok(app.clone().oneshot(request).await?)
}

async fn browser_html(
    response: axum::response::Response,
) -> std::result::Result<String, Box<dyn std::error::Error + Send + Sync>> {
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 128 * 1024).await?.to_vec(),
    )?)
}

fn browser_field<'a>(
    html: &'a str,
    name: &str,
) -> std::result::Result<&'a str, Box<dyn std::error::Error + Send + Sync>> {
    let (_, value) = html
        .split_once(&format!("name=\"{name}\" value=\""))
        .ok_or("missing form field")?;
    let (value, _) = value.split_once('"').ok_or("unterminated form field")?;
    Ok(value)
}

async fn game_owner_cookie(
    pool: &PgPool,
    owner: Uuid,
    csrf: &str,
) -> std::result::Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let bearer = oteryn_identity::mfa::random_token()?;
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                      user_agent_summary,csrf_token,authorization_generation)
                     SELECT $1,id,now()+interval '1 hour',now()+interval '1 hour','test',$3,
                            native_security_generation FROM accounts WHERE id=$2",
    )
    .bind(oteryn_identity::mfa::digest(&bearer))
    .bind(owner)
    .bind(csrf)
    .execute(pool)
    .await?;
    Ok(format!("__Host-oteryn_session={bearer}"))
}

// Retained stream with an incompatible historical EXPIRE policy. The refusal
// keeps the initial Apply active and binds the appeal to that decision's policy.
async fn record_legacy_expiry_refusal(
    pool: &PgPool,
    profiles: crate::sanctions::enforcement::Profiles,
    apply: Uuid,
) -> TestResult {
    use crate::sanctions::enforcement::{Command, Intent, Profile, ingest_test_receipt, record};

    let (stream, account, character, audit, start, end): (Uuid, Uuid, Uuid, Uuid, i64, i64) =
        sqlx::query_as(
            "SELECT sanction_stream_id,account_id,character_id,(body->>'audit_ref')::uuid,
                    (body->>'decided_at_ms')::bigint,(body->>'expires_at_ms')::bigint
             FROM support_enforcement_commands
             CROSS JOIN LATERAL (SELECT convert_from(command,'UTF8')::jsonb AS body) bytes
             WHERE operation_id=$1",
        )
        .bind(apply)
        .fetch_one(pool)
        .await?;
    let operation = Uuid::now_v7();
    let command = Command {
        operation_id: operation,
        sanction_stream_id: stream,
        intent: Intent::Expire,
        profile: Profile::Mute,
        decision_revision: 1,
        prior_decision_revision: None,
        policy_revision: 1,
        account_id: account,
        character_id: character,
        effective_at_ms: None,
        expires_at_ms: None,
        reason_code: None,
        decided_at_ms: start,
        audit_ref: audit,
        correlation_id: operation,
    };
    let mut tx = pool.begin().await?;
    let stored = record(&mut tx, &profiles, &command)
        .await?
        .ok_or("missing expiry")?;
    tx.commit().await?;
    let receipt = format!(
        concat!(
            r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","sanction_stream_id":"{}","#,
            r#""command_digest":"{}","receipt_revision":1,"state":"REJECTED","result_code":"CAPABILITY_CONFLICT","#,
            r#""accepted_decision_revision":1,"stream_state":"ACTIVE","effective_until_ms":{},"#,
            r#""runtime_effect":"NONE","capability_revision":"enforcement.1","recovery_generation":1,"decided_at_ms":{}}}"#,
        ),
        operation, stream, stored.command_digest, end, start,
    );
    ingest_test_receipt(pool, receipt.as_bytes()).await?;
    Ok(())
}

async fn confirm_browser_command(
    pool: &PgPool,
    operation: Uuid,
    revision: i64,
    state: &str,
) -> TestResult {
    use crate::sanctions::enforcement::{ingest_test_receipt, read_command};

    let bytes = read_command(pool, operation)
        .await?
        .ok_or("missing command")?;
    let command: serde_json::Value = serde_json::from_slice(&bytes)?;
    let receipt = format!(
        concat!(
            r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{operation}","sanction_stream_id":{},"#,
            r#""command_digest":"{}","receipt_revision":1,"state":"{}","result_code":"OK","#,
            r#""accepted_decision_revision":{},"stream_state":"ACTIVE","effective_until_ms":{},"#,
            r#""runtime_effect":"ONLINE_APPLIED","capability_revision":"enforcement.1","#,
            r#""recovery_generation":1,"decided_at_ms":{}}}"#,
        ),
        command["sanction_stream_id"],
        crate::sanctions::enforcement::digest(&bytes),
        state,
        revision,
        command["expires_at_ms"],
        command["decided_at_ms"],
        operation = operation,
    );
    ingest_test_receipt(pool, receipt.as_bytes()).await?;
    Ok(())
}

async fn character_issuance(
    pool: &PgPool,
    staff: Uuid,
    owner: Uuid,
    cookie: &str,
    csrf: &str,
) -> TestResult {
    use crate::sanctions::enforcement::Profiles;

    let flag_off = staff::configured_support_router_from(
        pool.clone(),
        "https://portal.test",
        &|key| match key {
            "PORTAL_GAME_ENFORCEMENT_ENABLED" => None,
            _ => std::env::var(key).ok(),
        },
    )
    .map_err(|error| error.to_string())?;
    let app_for = |profiles| {
        configured_support_router_with_enforcement(pool.clone(), "https://portal.test", profiles)
            .map_err(|error| error.to_string())
    };
    let no_profiles = app_for(Profiles::default())?;
    let enabled = app_for(Profiles::parse(Some(r#"["MUTE"]"#))?)?;
    let area = "moderation/enforcement";
    let base = format!("/admin/{area}");
    let get = |app: Router, path: String| async move {
        let response = app
            .oneshot(
                Request::get(path)
                    .header("host", "staff.test")
                    .header("cookie", cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(String::from_utf8(
            to_bytes(response.into_body(), 65536).await?.to_vec(),
        )?)
    };
    let character = Uuid::now_v7();
    let request_key = Uuid::now_v7();
    let (start, end): (i64, i64) = sqlx::query_as(
        "SELECT floor(extract(epoch FROM now()))::bigint,
                floor(extract(epoch FROM now()))::bigint+900",
    )
    .fetch_one(pool)
    .await?;
    let legacy = format!(
        "action=character_sanction&create=true&status=active&lock_version=1&target={owner}&character_id={character}&profile=MUTE&public_reason=Disruption&moderator_notes=&effective_at={start}&expires_at={end}"
    );
    let game = format!(
        "action=issue_game_sanction&lock_version=1&target={owner}&character={character}&profile=MUTE&reason_code=42&public_reason=Disruption&moderator_notes=&effective_at={start}&expires_at={end}"
    );
    let post = async |app, token: &str, id, form: &str| {
        staff_post(app, "staff.test", cookie, token, area, id, form).await
    };
    for (app, qualified) in [
        (flag_off, false),
        (no_profiles, false),
        (enabled.clone(), true),
    ] {
        let create = get(app.clone(), format!("{base}/create")).await?;
        // The bad version would return 422 if it reached legacy mutation dispatch.
        let invalid = legacy.replace("lock_version=1", "lock_version=2");
        assert_eq!(
            (
                create.contains("value=\"character_sanction\""),
                post(app.clone(), csrf, request_key, &invalid).await?,
            ),
            (false, StatusCode::NOT_FOUND),
            "legacy creation must be hidden and refused before dispatch"
        );
        assert!(create.contains("value=\"sanction\""));
        assert_eq!(create.contains("value=\"issue_game_sanction\""), qualified);
        let worklist = get(app.clone(), base.clone()).await?;
        assert!(worklist.contains(&format!("href=\"{base}/create\"")));
        assert_eq!(
            worklist.contains(&format!("href=\"{base}/create#game-sanction\"")),
            qualified
        );
        assert_eq!(
            post(app.clone(), csrf, request_key, &legacy).await?,
            StatusCode::NOT_FOUND
        );
        if !qualified {
            assert_eq!(
                post(app, csrf, request_key, &game).await?,
                StatusCode::NOT_FOUND
            );
        }
    }
    assert_eq!(
        post(enabled.clone(), "wrong", request_key, &game).await?,
        StatusCode::FORBIDDEN
    );

    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'")
        .bind(staff).execute(pool).await?;
    assert_eq!(
        post(enabled.clone(), csrf, request_key, &game).await?,
        StatusCode::FORBIDDEN
    );
    sqlx::query(
        "UPDATE web_sessions SET sudo_until=now()+interval '5 minutes' WHERE account_id=$1",
    )
    .bind(staff)
    .execute(pool)
    .await?;
    let world = Uuid::now_v7();
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='test',complete_through=floor(extract(epoch FROM now()))::bigint,observed_at=floor(extract(epoch FROM now()))::bigint WHERE id=1")
        .execute(pool).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'test','1','1',0,decode(repeat('00',32),'hex'))")
        .bind(owner).execute(pool).await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Test character','AVAILABLE')")
        .bind(owner).bind(character).bind(world).execute(pool).await?;
    sqlx::query("INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at) VALUES($1,$2,$3,1,1,1,1,1,now()-interval '1 hour')")
        .bind(character).bind(owner).bind(world).execute(pool).await?;
    assert_eq!(
        post(enabled.clone(), csrf, request_key, &game).await?,
        StatusCode::SEE_OTHER
    );
    let stream: Uuid = sqlx::query_scalar("SELECT sanction_stream_id FROM support_enforcement_commands WHERE operation_id=$1 AND account_id=$2 AND character_id=$3 AND profile='MUTE'")
        .bind(request_key).bind(owner).bind(character).fetch_one(pool).await?;
    sqlx::query("UPDATE support_appeal_workflows SET status='requested',message='Please review' WHERE sanction_id=$1 AND owner_id=$2")
        .bind(stream).bind(owner).execute(pool).await?;
    let appeal = "action=appeal&lock_version=1&appeal_status=reviewing&appeal_outcome=";
    assert_eq!(
        post(enabled, csrf, stream, appeal).await?,
        StatusCode::SEE_OTHER
    );
    let status: String = sqlx::query_scalar(
        "SELECT status FROM support_appeal_workflows WHERE sanction_id=$1 AND owner_id=$2",
    )
    .bind(stream)
    .bind(owner)
    .fetch_one(pool)
    .await?;
    assert_eq!(status, "reviewing");
    Ok(())
}

async fn check_report_sanction_links(
    pool: &PgPool,
    enabled: Router,
    disabled: Router,
    cookie: &str,
    csrf: &str,
    (report, owner, legacy): (Uuid, Uuid, Uuid),
) -> TestResult {
    let target: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale)
         VALUES('report-target@example.invalid','synthetic-hash','active','en') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    let decision = Uuid::now_v7();
    let unrelated = Uuid::now_v7();
    let disabled_profile = Uuid::now_v7();
    for (id, account, profile) in [
        (decision, target, "MUTE"),
        (unrelated, owner, "MUTE"),
        (disabled_profile, target, "JAIL"),
    ] {
        sqlx::query(
            "INSERT INTO support_enforcement_decisions
                (id,account_id,character_id,profile,revision,command_revision,local_only,revoked,
                 effective_at_ms,expires_at_ms,policy_revision,reason_code,public_reason)
             VALUES($1,$2,$3,$4,1,1,false,false,1794000000000,1894000000000,1,7,'Reviewed conduct')",
        )
        .bind(id)
        .bind(account)
        .bind(Uuid::now_v7())
        .bind(profile)
        .execute(pool)
        .await?;
    }
    let post = |app, report, form: String| async move {
        staff_post(
            app,
            "staff.test",
            cookie,
            csrf,
            "moderation/reports",
            report,
            &form,
        )
        .await
    };
    let verify = |account| {
        format!(
            "action=verify_report_target&lock_version=1&target={account}&reason=Reviewed+identity"
        )
    };
    let link = |id, version| {
        format!(
            "action=link_sanction&sanction={id}&lock_version={version}&reason=Reviewed+decision&public_outcome=Action+taken"
        )
    };
    assert_eq!(
        post(enabled.clone(), report, verify(target)).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(enabled.clone(), report, link(decision, 2)).await?,
        StatusCode::SEE_OTHER,
        "a typed decision for the verified target must link"
    );

    let other_report: Uuid = sqlx::query_scalar(
        "INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference)
         VALUES($1,$2,'player','conduct','Second report') RETURNING id",
    )
    .bind(owner)
    .bind(Uuid::now_v7())
    .fetch_one(pool)
    .await?;
    let pending: Uuid = sqlx::query_scalar(
        "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,created_by)
         SELECT account_id,'suspension','pending','Pending review',now(),created_by
         FROM sanctions WHERE id=$1 RETURNING id",
    )
    .bind(legacy)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        post(enabled.clone(), other_report, link(unrelated, 1)).await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        post(enabled.clone(), other_report, verify(owner)).await?,
        StatusCode::SEE_OTHER
    );
    for (app, id, version, expected) in [
        (
            enabled.clone(),
            decision,
            2,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (enabled.clone(), decision, 1, StatusCode::CONFLICT),
        (enabled.clone(), disabled_profile, 2, StatusCode::NOT_FOUND),
        (enabled.clone(), pending, 2, StatusCode::NOT_FOUND),
        (enabled.clone(), Uuid::now_v7(), 2, StatusCode::NOT_FOUND),
        (disabled, unrelated, 2, StatusCode::NOT_FOUND),
    ] {
        assert_eq!(post(app, other_report, link(id, version)).await?, expected);
    }
    let audit = |report: Uuid| {
        sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT after FROM audit_log WHERE target=$1 AND action='support.report_sanction_linked'",
        )
        .bind(report.to_string())
        .fetch_optional(pool)
    };
    assert!(audit(other_report).await?.is_none());
    assert_eq!(
        post(enabled.clone(), other_report, link(legacy, 2)).await?,
        StatusCode::SEE_OTHER
    );
    for (report, id, account) in [(report, decision, target), (other_report, legacy, owner)] {
        let after = audit(report).await?.ok_or("link audit missing")?;
        assert_eq!(after["sanction_id"], serde_json::json!(id));
        assert_eq!(
            after["verified_target_account_id"],
            serde_json::json!(account)
        );
        assert_eq!(after["status"], "actioned");
        assert_eq!(after["lock_version"], 3);
        let response = enabled
            .clone()
            .oneshot(
                Request::get(format!("/admin/moderation/reports/{report}"))
                    .header("host", "staff.test")
                    .header("cookie", cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let page = String::from_utf8(to_bytes(response.into_body(), 512 * 1024).await?.to_vec())?;
        assert!(page.contains(&format!("<code>{id}</code>")));
    }
    Ok(())
}

async fn staff_post(
    app: Router,
    host: &str,
    cookie: &str,
    csrf: &str,
    area: &str,
    id: Uuid,
    form: &str,
) -> std::result::Result<StatusCode, Box<dyn std::error::Error + Send + Sync>> {
    Ok(app
        .oneshot(
            Request::post(format!("/admin/{area}/{id}"))
                .header("host", host)
                .header("cookie", cookie)
                .header("origin", format!("https://{host}"))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&{form}")))?,
        )
        .await?
        .status())
}

async fn wait_staff_locks(pool: &PgPool, application: &str, count: i64) -> TestResult {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting:i64=sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE application_name=$1 AND state='active' AND wait_event_type='Lock'")
                .bind(application).fetch_one(pool).await?;
            if waiting >= count { return Ok::<_,sqlx::Error>(()); }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await??;
    Ok(())
}

#[derive(Clone)]
struct PausedPreparation {
    backend: StaffSupport,
    prepared: Arc<tokio::sync::Notify>,
    resume: Arc<tokio::sync::Notify>,
}
impl oteryn_admin::support::Backend for PausedPreparation {
    async fn prepare(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: oteryn_admin::rbac::CheckContext,
        id: Uuid,
        command: &oteryn_admin::support::Command,
    ) -> std::result::Result<(), oteryn_admin::support::Error> {
        self.backend.prepare(tx, context, id, command).await?;
        self.prepared.notify_one();
        self.resume.notified().await;
        Ok(())
    }
    async fn list(
        &self,
        area: oteryn_admin::support::Area,
        page: u32,
    ) -> std::result::Result<Vec<oteryn_admin::support::Record>, oteryn_admin::support::Error> {
        self.backend.list(area, page).await
    }
    async fn load(
        &self,
        area: oteryn_admin::support::Area,
        id: Uuid,
        after: Option<Uuid>,
    ) -> std::result::Result<oteryn_admin::support::Record, oteryn_admin::support::Error> {
        self.backend.load(area, id, after).await
    }
    async fn apply(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        id: Uuid,
        version: i64,
        command: &oteryn_admin::support::Command,
    ) -> std::result::Result<(serde_json::Value, serde_json::Value), oteryn_admin::support::Error>
    {
        self.backend.apply(tx, context, id, version, command).await
    }
}
#[tokio::test]
async fn postgres_ticket_preparation_and_player_note_share_account_order() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    use oteryn_admin::{
        players::{Flags, IdentityAccounts, Players},
        rbac::{Authorizer, CheckContext},
        web::PortalIdentity,
    };
    let started = std::time::Instant::now();
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("account_order_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search = schema.clone();
    let pool=sqlx::postgres::PgPoolOptions::new().max_connections(6).after_connect(move |c,_| {
        let search=search.clone(); Box::pin(async move {
            sqlx::query("SELECT set_config('search_path',$1,false),set_config('application_name',$1,false)").bind(search).execute(c).await?;Ok(())
        })
    }).connect(&url).await?;
    oteryn_db::migrate(&pool).await?;
    let actor = Uuid::now_v7();
    let owner = Uuid::now_v7();
    for id in [actor, owner] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'synthetic-hash','active','en',now())").bind(id).bind(format!("{id}@example.invalid")).execute(&pool).await?;
    }
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='support'",
    )
    .bind(actor)
    .execute(&pool)
    .await?;
    let ticket:Uuid=sqlx::query_scalar("INSERT INTO tickets(account_id,request_key,category,subject) VALUES($1,$2,'account','Identity help') RETURNING id").bind(owner).bind(Uuid::now_v7()).fetch_one(&pool).await?;
    let lookup = |key: &str| match key {
        "OTERYN_SUPPORT_TICKETS" => Some("true".to_owned()),
        "OTERYN_NOTIFY_UNSUBSCRIBE_KEY" => Some("x".repeat(32)),
        "OTERYN_NOTIFY_UNSUBSCRIBE_URL" => Some("https://portal.test/unsubscribe".to_owned()),
        _ => None,
    };
    let prepared = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let backend = PausedPreparation {
        backend: StaffSupport::configured_from(pool.clone(), &lookup).map_err(|e| e.to_string())?,
        prepared: prepared.clone(),
        resume: resume.clone(),
    };
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(crate::test_staff::proof(&pool, actor).await?),
    };
    let reply_pool = pool.clone();
    let reply = tokio::spawn(async move {
        let auth = Authorizer::new(
            reply_pool.clone(),
            PortalIdentity::configured(reply_pool.clone()),
        );
        oteryn_admin::support::execute(
            &reply_pool,
            &auth,
            &backend,
            context,
            ticket,
            1,
            &oteryn_admin::support::Command::Reply {
                body: "Verified reply".into(),
                internal: false,
            },
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), prepared.notified()).await?;
    let players = Players::new(
        pool.clone(),
        Flags {
            players: true,
            ..Flags::default()
        },
        PortalIdentity::configured(pool.clone()),
        IdentityAccounts {
            accounts: oteryn_identity::accounts::Accounts { pool: pool.clone() },
            projection: None,
        },
    );
    let note = tokio::spawn(async move { players.note(context, owner, "Support note").await });
    // Observe the note blocked by prepared ticket locks. Before the fix it holds
    // 71010 while waiting for the actor's SHARE lock, creating the cycle on resume.
    tokio::time::timeout(std::time::Duration::from_secs(2),async {
        loop {
            let waiting:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE application_name=$1 AND wait_event_type='Lock' AND query LIKE '%FROM accounts%')").bind(&schema).fetch_one(&root).await?;
            if waiting {break;}
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok::<(),sqlx::Error>(())
    }).await??;
    resume.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), reply).await???;
    tokio::time::timeout(std::time::Duration::from_secs(2), note).await???;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM player_notes WHERE account_id=$1")
            .bind(owner)
            .fetch_one(&pool)
            .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM ticket_messages WHERE ticket_id=$1")
            .bind(ticket)
            .fetch_one(&pool)
            .await?,
        1
    );
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    root.close().await;
    eprintln!(
        "postgres_ticket_preparation_and_player_note_share_account_order duration={:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_browser_appeal_requires_both_revisions() -> TestResult {
    configured_staff_fixture(
        "postgres_browser_appeal_requires_both_revisions",
        Some("appeal_versions"),
    )
    .await
}

async fn browser_appeal_versions(
    pool: &PgPool,
    staff_app: Router,
    owner: Uuid,
    staff: Uuid,
    staff_cookie: &str,
    csrf: &str,
) -> TestResult {
    let host = "staff.test";
    let origin = format!("https://{host}");
    let player_app = crate::appeals::with_browser_deadline(crate::appeals::panel_web::router(
        pool.clone(),
        &origin,
        true,
    ));
    let bearer = oteryn_identity::mfa::random_token()?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,authorization_generation) VALUES($1,$2,now()+interval '1 hour',now()+interval '1 hour','test',$3,(SELECT native_security_generation FROM accounts WHERE id=$2))")
        .bind(oteryn_identity::mfa::digest(&bearer)).bind(owner).bind(csrf).execute(pool).await?;
    let cookie = format!("__Host-oteryn_session={bearer}");
    let (id, start, end): (Uuid, i64, i64) = sqlx::query_as(
        "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by)
         VALUES($1,'warning','active','Original reason',date_trunc('second',now())-interval '1 minute',date_trunc('second',now())+interval '1 hour',$2)
         RETURNING id, extract(epoch FROM effective_at)::bigint, extract(epoch FROM expires_at)::bigint",
    )
    .bind(owner).bind(staff).fetch_one(pool).await?;
    let path = format!("/en/support/appeals/{id}");
    let read_form = || async {
        let response = player_app
            .clone()
            .oneshot(
                Request::get(&path)
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
        let mut form = vec![("message".to_owned(), "New evidence".to_owned())];
        for field in html.split("<input type=\"hidden\" name=\"").skip(1) {
            let (name, value) = field
                .split_once("\" value=\"")
                .ok_or("missing field value")?;
            let (value, _) = value.split_once('"').ok_or("unterminated field value")?;
            form.push((name.to_owned(), value.to_owned()));
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(form)
    };
    let post = |form: &[(String, String)]| {
        let body = serde_urlencoded::to_string(form);
        async {
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                player_app
                    .clone()
                    .oneshot(
                        Request::post(&path)
                            .header("cookie", &cookie)
                            .header("origin", &origin)
                            .header("content-type", "application/x-www-form-urlencoded")
                            .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                                [127, 0, 0, 1],
                                12345,
                            ))))
                            .body(Body::from(body?))?,
                    )
                    .await?,
            )
        }
    };
    let stale_decision = read_form().await?;
    assert_eq!(
        staff_post(
            staff_app,
            host,
            staff_cookie,
            csrf,
            "moderation/enforcement",
            id,
            &format!("lock_version=1&action=sanction&status=active&target={owner}&category=warning&public_reason=Revised+reason&moderator_notes=&effective_at={start}&expires_at={end}"),
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(post(&stale_decision).await?.status(), StatusCode::CONFLICT);
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM support_appeal_workflows WHERE sanction_id=$1)"
        )
        .bind(id)
        .fetch_one(pool)
        .await?
    );

    let stale_workflow = read_form().await?;
    sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id,status,message,outcome,version) VALUES($1,$2,'rejected','Earlier evidence','Upheld',4)")
        .bind(id).bind(owner).execute(pool).await?;
    assert_eq!(post(&stale_workflow).await?.status(), StatusCode::CONFLICT);
    let fresh = read_form().await?;
    let incomplete: Vec<_> = fresh
        .iter()
        .filter(|(name, _)| name != "sanction_version")
        .cloned()
        .collect();
    assert_eq!(
        post(&incomplete).await?.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(post(&fresh).await?.status(), StatusCode::SEE_OTHER);
    let state: (String, String, i64) = sqlx::query_as(
        "SELECT status,message,version FROM support_appeal_workflows WHERE sanction_id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    assert_eq!(state, ("requested".into(), "New evidence".into(), 5));
    assert_eq!(sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM audit_log WHERE target=$1 AND action='support.enforcement_appeal_submitted'",
    ).bind(id.to_string()).fetch_one(pool).await?, 1);
    Ok(())
}

#[tokio::test]
async fn postgres_browser_appeals() -> TestResult {
    configured_staff_fixture("postgres_browser_appeals", Some("appeals")).await
}

#[tokio::test]
async fn postgres_browser_typed_appeals() -> TestResult {
    configured_staff_fixture("postgres_browser_typed_appeals", Some("typed appeals")).await
}

async fn browser_typed_appeals(
    pool: &PgPool,
    owner: Uuid,
    foreign_cookie: &str,
    csrf: &str,
) -> TestResult {
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;

    let origin = "https://staff.test";
    let app = crate::appeals::with_browser_deadline(crate::appeals::panel_web::router(
        pool.clone(),
        origin,
        true,
    ));
    let bearer = oteryn_identity::mfa::random_token()?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,authorization_generation) VALUES($1,$2,now()+interval '1 hour',now()+interval '1 hour','test',$3,(SELECT native_security_generation FROM accounts WHERE id=$2))")
        .bind(oteryn_identity::mfa::digest(&bearer)).bind(owner).bind(csrf).execute(pool).await?;
    let owner_cookie = format!("__Host-oteryn_session={bearer}");
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO support_enforcement_decisions
            (id,account_id,character_id,profile,revision,local_only,revoked,
             effective_at_ms,expires_at_ms,policy_revision,reason_code,public_reason)
         VALUES ($1,$2,$3,'MUTE',3,true,false,
                 (extract(epoch FROM now()-interval '1 minute')*1000)::bigint,
                 (extract(epoch FROM now()+interval '1 hour')*1000)::bigint,
                 1,7,'Typed chat restriction')",
    )
    .bind(id)
    .bind(owner)
    .bind(Uuid::now_v7())
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id,typed_enforcement) VALUES($1,$2,true)")
        .bind(id).bind(owner).execute(pool).await?;

    let index = "/en/support/appeals";
    let path = format!("{index}/{id}");
    let get = |uri: &str, cookie: &str| {
        let request = Request::get(uri)
            .header("cookie", cookie)
            .body(Body::empty());
        let app = app.clone();
        async move { Ok::<_, Box<dyn std::error::Error + Send + Sync>>(app.oneshot(request?).await?) }
    };
    let list = get(index, &owner_cookie).await?;
    assert_eq!(list.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(list.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains(&path), "typed decision missing from the list");
    assert!(html.contains("Existing sanction"));
    let list = get(index, foreign_cookie).await?;
    let html = String::from_utf8(to_bytes(list.into_body(), 100000).await?.to_vec())?;
    assert!(!html.contains(&path));
    assert_eq!(
        get(&path, foreign_cookie).await?.status(),
        StatusCode::NOT_FOUND
    );
    let detail = get(&path, &owner_cookie).await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(detail.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains("Typed chat restriction"));
    assert!(html.contains("name=\"sanction_version\" value=\"3\""));
    assert!(html.contains("name=\"version\" value=\"1\""));

    let post = |cookie: &str, form: String, source: u8| {
        let request = Request::post(&path)
            .header("host", "staff.test")
            .header("cookie", cookie)
            .header("origin", origin)
            .header("content-type", "application/x-www-form-urlencoded")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, source], 12345))))
            .body(Body::from(form));
        let app = app.clone();
        async move {
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(app.oneshot(request?).await?.status())
        }
    };
    let valid = format!("_csrf={csrf}&sanction_version=3&version=1&message=Please+review");
    assert_eq!(
        post(foreign_cookie, valid.clone(), 1).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(
            &owner_cookie,
            "sanction_version=3&version=1&message=Please+review".into(),
            2
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            &owner_cookie,
            format!("_csrf={csrf}&sanction_version=3&version=1&message=+++"),
            3
        )
        .await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        post(
            &owner_cookie,
            format!("_csrf={csrf}&sanction_version=2&version=1&message=Please+review"),
            4
        )
        .await?,
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(&owner_cookie, valid.clone(), 5).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(post(&owner_cookie, valid, 6).await?, StatusCode::CONFLICT);
    let workflow: (String, String, i64, bool) = sqlx::query_as(
        "SELECT status,message,version,typed_enforcement FROM support_appeal_workflows
         WHERE sanction_id=$1 AND owner_id=$2",
    )
    .bind(id)
    .bind(owner)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        workflow,
        ("requested".into(), "Please review".into(), 2, true)
    );

    sqlx::query("UPDATE support_enforcement_decisions SET revoked=true,revision=4 WHERE id=$1")
        .bind(id)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE support_appeal_workflows SET status='rejected',outcome='Appeal reviewed',version=3 WHERE sanction_id=$1")
        .bind(id).execute(pool).await?;
    let detail = get(&path, &owner_cookie).await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(detail.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains("Please review"));
    assert!(!html.contains("Submit appeal"));
    assert!(html.contains("Appeal reviewed"));
    assert_eq!(
        post(
            &owner_cookie,
            format!("_csrf={csrf}&sanction_version=4&version=3&message=Please+review"),
            7
        )
        .await?,
        StatusCode::CONFLICT
    );
    let audit_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE target=$1 AND actor=$2
         AND action='support.enforcement_appeal_submitted'",
    )
    .bind(id.to_string())
    .bind(owner)
    .fetch_one(pool)
    .await?;
    assert_eq!(audit_count, 1);
    Ok(())
}

async fn browser_appeals(
    pool: &PgPool,
    staff_app: Router,
    owner: Uuid,
    staff: Uuid,
    staff_cookie: &str,
    csrf: &str,
) -> TestResult {
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;

    let host = "staff.test";
    let origin = format!("https://{host}");
    let player_app = crate::appeals::panel_web::router(pool.clone(), &origin, true);
    let bearer = oteryn_identity::mfa::random_token()?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,authorization_generation) VALUES($1,$2,now()+interval '1 hour',now()+interval '1 hour','test',$3,(SELECT native_security_generation FROM accounts WHERE id=$2))")
        .bind(oteryn_identity::mfa::digest(&bearer)).bind(owner).bind(csrf).execute(pool).await?;
    let owner_cookie = format!("__Host-oteryn_session={bearer}");
    // Existing sanctions can predate workflow registration.
    let sanction: Uuid = sqlx::query_scalar("INSERT INTO sanctions(account_id,category,status,public_reason,moderator_notes,effective_at,expires_at,created_by) VALUES($1,'suspension','active','Restriction','Private note',now()-interval '1 minute',now()+interval '1 hour',$2) RETURNING id")
        .bind(owner).bind(staff).fetch_one(pool).await?;
    let game_features = crate::sanctions::Features {
        game_access: true,
        ..Default::default()
    };
    assert!(matches!(
        crate::sanctions::require_game_access(&mut *pool.acquire().await?, owner, game_features)
            .await,
        Err(crate::sanctions::Error::Denied)
    ));
    let path = format!("/en/support/appeals/{sanction}");

    let get = |cookie: &str| {
        let request = Request::get(&path)
            .header("cookie", cookie)
            .body(Body::empty());
        let app = player_app.clone();
        async move { Ok::<_, Box<dyn std::error::Error + Send + Sync>>(app.oneshot(request?).await?) }
    };
    assert_eq!(get(staff_cookie).await?.status(), StatusCode::NOT_FOUND);
    assert_eq!(get("").await?.status(), StatusCode::FORBIDDEN);
    let page = get(&owner_cookie).await?;
    assert_eq!(page.status(), StatusCode::OK);
    assert!(
        page.headers()["content-security-policy"]
            .to_str()?
            .contains("frame-ancestors 'none'")
    );
    assert_eq!(page.headers()["cache-control"], "no-store");
    let html = String::from_utf8(to_bytes(page.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains("Submit appeal"));
    assert!(!html.contains("Private note"));

    let request = |cookie: &str, lang: &str, id: Uuid, form: &str, source: u8| {
        Request::post(format!("/{lang}/support/appeals/{id}"))
            .header("host", host)
            .header("cookie", cookie)
            .header("origin", &origin)
            .header("content-type", "application/x-www-form-urlencoded")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, source], 12345))))
            .body(Body::from(form.to_owned()))
    };
    let send = |cookie: &str, form: &str| {
        let request = request(cookie, "en", sanction, form, 1);
        let app = player_app.clone();
        async move { Ok::<_, Box<dyn std::error::Error + Send + Sync>>(app.oneshot(request?).await?) }
    };
    let valid = format!("_csrf={csrf}&sanction_version=1&version=1&message=Please+review");
    for disabled in [
        "OTERYN_ADMIN_PANEL",
        "OTERYN_ACCOUNT_MFA",
        "OTERYN_ACCOUNT_LOGIN",
    ] {
        let unavailable =
            super::staff::configured_support_router_from(pool.clone(), &origin, &|key| {
                if key == disabled {
                    return Some("false".into());
                }
                match key {
                    "OTERYN_ADMIN_PANEL" | "OTERYN_ACCOUNT_MFA" | "OTERYN_ACCOUNT_LOGIN" => {
                        Some("true".into())
                    }
                    "OTERYN_ADMIN_HOST" => Some(host.into()),
                    "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
                    "OTERYN_NOTIFY_UNSUBSCRIBE_KEY" => Some("k".repeat(32)),
                    "OTERYN_NOTIFY_UNSUBSCRIBE_URL" => {
                        Some("https://portal.test/unsubscribe".into())
                    }
                    _ => None,
                }
            })
            .map_err(|error| error.to_string())?;
        let history = unavailable
            .clone()
            .oneshot(
                Request::get(&path)
                    .header("cookie", &owner_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(history.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(history.into_body(), 100000).await?.to_vec())?;
        assert!(html.contains("Restriction"));
        assert!(!html.contains("Submit appeal"));
        assert_eq!(
            unavailable
                .clone()
                .oneshot(request(&owner_cookie, "en", sanction, &valid, 1)?)
                .await?
                .status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            unavailable
                .oneshot(request("", "en", sanction, "", 1)?)
                .await?
                .status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
    }
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM support_appeal_workflows WHERE sanction_id=$1)"
        )
        .bind(sanction)
        .fetch_one(pool)
        .await?
    );

    let stale_csrf = format!(
        "_csrf={}&sanction_version=1&version=1&message=Please+review",
        "b".repeat(64)
    );
    let stale = player_app
        .clone()
        .oneshot(request(&owner_cookie, "pl", sanction, &stale_csrf, 1)?)
        .await?;
    assert_eq!(stale.status(), StatusCode::FORBIDDEN);
    let html = String::from_utf8(to_bytes(stale.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains("Brak dostępu"));

    sqlx::query(
        "UPDATE accounts SET native_security_generation=native_security_generation+1 WHERE id=$1",
    )
    .bind(owner)
    .execute(pool)
    .await?;
    for stale in [
        get(&owner_cookie).await?,
        send(&owner_cookie, &valid).await?,
    ] {
        assert_eq!(stale.status(), StatusCode::FORBIDDEN);
        let html = String::from_utf8(to_bytes(stale.into_body(), 100000).await?.to_vec())?;
        assert!(html.contains("Sign in again to use appeals."));
        assert!(!html.contains("Submit appeal"));
    }
    // Bind the fixture to the new generation before exercising the successful flow.
    sqlx::query("UPDATE web_sessions s SET authorization_generation=a.native_security_generation FROM accounts a WHERE a.id=s.account_id AND s.id_hash=$1")
        .bind(oteryn_identity::mfa::digest(&bearer)).execute(pool).await?;

    assert_eq!(
        send(
            &owner_cookie,
            "sanction_version=1&version=1&message=Please+review"
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(staff_cookie, &valid).await?.status(),
        StatusCode::NOT_FOUND
    );
    let invalid = format!("_csrf={csrf}&sanction_version=1&version=1&message=+++");
    let response = send(&owner_cookie, &invalid).await?;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains("Please check your input"));
    assert_eq!(
        send(&owner_cookie, &valid).await?.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        send(&owner_cookie, &valid).await?.status(),
        StatusCode::CONFLICT
    );
    // Align with the real fixed-window counter, even if an earlier request crossed the minute.
    let mut limited = false;
    for _ in 0..4 {
        let response = player_app
            .clone()
            .oneshot(request(&owner_cookie, "pl", sanction, &valid, 1)?)
            .await?;
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            let retry = response.headers()["retry-after"].to_str()?.parse::<u32>()?;
            assert!((1..=60).contains(&retry));
            let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
            assert!(html.contains("Zbyt wiele żądań"));
            limited = true;
            break;
        }
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
    assert!(limited);

    let decide = |cookie: &str, form: String| {
        let app = staff_app.clone();
        let cookie = cookie.to_owned();
        async move {
            staff_post(
                app,
                host,
                &cookie,
                csrf,
                "moderation/enforcement",
                sanction,
                &form,
            )
            .await
        }
    };
    let decision = "lock_version=2&action=appeal&appeal_status=accepted&appeal_outcome=Overturned";
    assert_eq!(
        decide(&owner_cookie, decision.into()).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        decide(
            staff_cookie,
            "lock_version=2&action=appeal&appeal_status=accepted&appeal_outcome=+".into()
        )
        .await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        decide(staff_cookie, decision.into()).await?,
        StatusCode::SEE_OTHER
    );
    // Even a fresh lock version cannot reopen or reverse a terminal decision.
    assert_eq!(
        decide(
            staff_cookie,
            "lock_version=4&action=appeal&appeal_status=rejected&appeal_outcome=Different".into()
        )
        .await?,
        StatusCode::CONFLICT
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM sanctions WHERE id=$1")
            .bind(sanction)
            .fetch_one(pool)
            .await?,
        "revoked"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_log WHERE target=$1 AND action IN ('support.enforcement_appeal_submitted','support.enforcement_appeal_updated')")
            .bind(sanction.to_string()).fetch_one(pool).await?,
        2
    );
    crate::sanctions::require_game_access(&mut *pool.acquire().await?, owner, game_features)
        .await?;
    let page = get(&owner_cookie).await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(page.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains("Overturned"));
    assert!(!html.contains("Submit appeal"));

    let fresh: Uuid = sqlx::query_scalar("INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES($1,'restriction','active','Revocation test',now(),now()+interval '1 hour',$2) RETURNING id")
        .bind(owner).bind(staff).fetch_one(pool).await?;
    let application: String = sqlx::query_scalar("SELECT current_setting('application_name')")
        .fetch_one(pool)
        .await?;
    use oteryn_web::ratelimit::{Keys, NamedPolicy, RateLimiter};
    let mut quota_key = Keys::source([127, 0, 0, 7].into());
    quota_key.account = Some(owner.to_string());
    let policy = NamedPolicy::SupportEnforcementAppeal;
    let limiter = RateLimiter::new(pool.clone());
    // Leave enough time in the current fixed window for the row lock to remain relevant.
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        loop {
            if sqlx::query_scalar::<_, bool>("SELECT extract(second FROM clock_timestamp()) < 55")
                .fetch_one(pool)
                .await?
            {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    limiter.check(policy, &[quota_key]).await?;
    let mut quota_lock = pool.begin().await?;
    sqlx::query("SELECT key_hash FROM web_rate_limits WHERE limiter_name=$1 FOR UPDATE")
        .bind(policy.name())
        .execute(&mut *quota_lock)
        .await?;
    let quota =
        tokio::spawn(
            player_app
                .clone()
                .oneshot(request(&owner_cookie, "en", fresh, &valid, 7)?),
        );
    wait_staff_locks(pool, &application, 1).await?;
    let blocked = tokio::time::timeout(std::time::Duration::from_secs(4), quota).await???;
    assert_eq!(blocked.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(blocked.headers().contains_key("retry-after"));
    quota_lock.rollback().await?;

    for (lang, title) in [
        ("en", "Temporarily unavailable"),
        ("pl", "Usługa chwilowo niedostępna"),
    ] {
        let mut session_lock = pool.begin().await?;
        sqlx::query("SELECT id_hash FROM web_sessions WHERE id_hash=$1 FOR UPDATE")
            .bind(oteryn_identity::mfa::digest(&bearer))
            .execute(&mut *session_lock)
            .await?;
        let refresh_timeout = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            player_app
                .clone()
                .oneshot(request(&owner_cookie, lang, fresh, &valid, 5)?),
        )
        .await??;
        assert_eq!(refresh_timeout.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refresh_timeout.headers()["cache-control"], "no-store");
        assert!(
            refresh_timeout.headers()["content-type"]
                .to_str()?
                .starts_with("text/html")
        );
        let body = String::from_utf8(
            to_bytes(refresh_timeout.into_body(), 100000)
                .await?
                .to_vec(),
        )?;
        assert!(body.contains(title));
        assert!(body.contains(&format!("lang=\"{lang}\"")));
        session_lock.rollback().await?;
    }

    let chrome_app = crate::appeals::with_browser_deadline(player_app.clone().layer(
        axum::middleware::from_fn_with_state(
            oteryn_web::chrome::Shell {
                registry: oteryn_ui::Registry::default(),
                sessions: oteryn_web::session::SessionLayer::new(pool.clone()),
            },
            oteryn_web::chrome::middleware,
        ),
    ));
    // Both shared chrome and standalone refresh must refuse while the pool is still exhausted.
    let mut held = Vec::new();
    for _ in 0..pool.options().get_max_connections() {
        held.push(pool.acquire().await?);
    }
    for app in [player_app.clone(), chrome_app.clone()] {
        let pool_timeout = tokio::time::timeout(
            std::time::Duration::from_secs(4),
            app.oneshot(request(&owner_cookie, "en", fresh, &valid, 5)?),
        )
        .await??;
        assert_eq!(pool_timeout.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
    drop(held);

    // Spend part of the same budget in shared chrome, then hold the row lock
    // through the remaining time available to session refresh.
    let mut shared_lock = pool.begin().await?;
    sqlx::query("SELECT id_hash FROM web_sessions WHERE id_hash=$1 FOR UPDATE")
        .bind(oteryn_identity::mfa::digest(&bearer))
        .execute(&mut *shared_lock)
        .await?;
    let mut shared_leases = Vec::new();
    for _ in 1..pool.options().get_max_connections() {
        shared_leases.push(pool.acquire().await?);
    }
    let started_at = tokio::time::Instant::now();
    let response =
        tokio::spawn(chrome_app.oneshot(request(&owner_cookie, "en", fresh, &valid, 5)?));
    while started_at.elapsed() < std::time::Duration::from_millis(1800) {
        assert!(
            !response.is_finished(),
            "chrome must wait for the exhausted pool"
        );
        tokio::task::yield_now().await;
    }
    drop(shared_leases.pop());
    let response =
        tokio::time::timeout_at(started_at + std::time::Duration::from_secs(4), response)
            .await???;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
    assert!(body.contains("Temporarily unavailable"));
    shared_lock.rollback().await?;
    drop(shared_leases);

    // The submission must roll back if the session expires after the write,
    // while the audit append is blocked.
    let expiring_bearer = oteryn_identity::mfa::random_token()?;
    let expiring_hash = oteryn_identity::mfa::digest(&expiring_bearer);
    let expiring_cookie = format!("__Host-oteryn_session={expiring_bearer}");
    let mut audit_lock = pool.begin().await?;
    sqlx::query("LOCK TABLE audit_log IN SHARE MODE")
        .execute(&mut *audit_lock)
        .await?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,authorization_generation) SELECT $1,id,clock_timestamp()+interval '2 seconds',clock_timestamp()+interval '2 seconds','test',$2,native_security_generation FROM accounts WHERE id=$3")
        .bind(&expiring_hash).bind(csrf).bind(owner).execute(pool).await?;
    let pending = tokio::spawn(player_app.clone().oneshot(request(
        &expiring_cookie,
        "en",
        fresh,
        &valid,
        3,
    )?));
    wait_staff_locks(pool, &application, 1).await?;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let expired: bool = sqlx::query_scalar("SELECT absolute_expires_at <= clock_timestamp() FROM web_sessions WHERE id_hash=$1")
                .bind(&expiring_hash).fetch_one(pool).await?;
            if expired {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    }).await??;
    audit_lock.commit().await?;
    assert_eq!(pending.await??.status(), StatusCode::FORBIDDEN);

    let mut sanction_lock = pool.begin().await?;
    sqlx::query("SELECT id FROM sanctions WHERE id=$1 FOR UPDATE")
        .bind(fresh)
        .execute(&mut *sanction_lock)
        .await?;
    let timed_out = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        player_app
            .clone()
            .oneshot(request(&owner_cookie, "en", fresh, &valid, 4)?),
    )
    .await??;
    assert_eq!(timed_out.status(), StatusCode::SERVICE_UNAVAILABLE);
    sanction_lock.rollback().await?;

    // Block deferred work inside COMMIT, after the last application-side session check.
    sqlx::raw_sql(
        "CREATE FUNCTION f4_wait_in_commit() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN PERFORM pg_advisory_xact_lock(84209, 9130); RETURN NEW; END $$;
         CREATE CONSTRAINT TRIGGER f4_wait_in_commit AFTER INSERT ON audit_log
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
         WHEN (NEW.action = 'support.enforcement_appeal_submitted')
         EXECUTE FUNCTION f4_wait_in_commit()",
    )
    .execute(pool)
    .await?;
    let mut commit_lock = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(84209, 9130)")
        .execute(&mut *commit_lock)
        .await?;
    let commit_bearer = oteryn_identity::mfa::random_token()?;
    let commit_cookie = format!("__Host-oteryn_session={commit_bearer}");
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,authorization_generation) SELECT $1,id,clock_timestamp()+interval '1700 milliseconds',clock_timestamp()+interval '1700 milliseconds','test',$2,native_security_generation FROM accounts WHERE id=$3")
        .bind(oteryn_identity::mfa::digest(&commit_bearer)).bind(csrf).bind(owner).execute(pool).await?;
    let committing =
        tokio::spawn(
            player_app
                .clone()
                .oneshot(request(&commit_cookie, "en", fresh, &valid, 6)?),
        );
    wait_for_appeal_commit(pool, &application, &committing).await?;
    // Wait for the session deadline to abort COMMIT while its blocker remains held.
    // A request that only has the three-second mutation timer cannot finish in this window.
    let expired =
        tokio::time::timeout(std::time::Duration::from_millis(2300), committing).await???;
    assert_eq!(expired.status(), StatusCode::SERVICE_UNAVAILABLE);
    commit_lock.rollback().await?;
    sqlx::raw_sql("DROP TRIGGER f4_wait_in_commit ON audit_log; DROP FUNCTION f4_wait_in_commit()")
        .execute(pool)
        .await?;

    let rejected: Uuid = sqlx::query_scalar("INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES($1,'restriction','active','New evidence test',now(),now()+interval '1 hour',$2) RETURNING id")
        .bind(owner).bind(staff).fetch_one(pool).await?;
    sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id,status,message,outcome,version) VALUES($1,$2,'rejected','Initial evidence','Previous decision',4)")
        .bind(rejected).bind(owner).execute(pool).await?;
    let rejected_page = player_app
        .clone()
        .oneshot(
            Request::get(format!("/en/support/appeals/{rejected}"))
                .header("cookie", &owner_cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(rejected_page.status(), StatusCode::OK);
    let body = String::from_utf8(to_bytes(rejected_page.into_body(), 100000).await?.to_vec())?;
    assert!(body.contains("Submit appeal"));
    assert!(body.contains("Previous decision"));
    let retry = format!("_csrf={csrf}&sanction_version=1&version=4&message=New+evidence");
    assert_eq!(
        player_app
            .clone()
            .oneshot(request(&owner_cookie, "en", rejected, &retry, 8)?)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let stored: (String, String, Option<String>, i64) = sqlx::query_as(
        "SELECT status,message,outcome,version FROM support_appeal_workflows WHERE sanction_id=$1",
    )
    .bind(rejected)
    .fetch_one(pool)
    .await?;
    assert_eq!(stored, ("requested".into(), "New evidence".into(), None, 5));
    let prior: (String, i64) = sqlx::query_as("SELECT before->>'status',(before->>'version')::bigint FROM audit_log WHERE action='support.enforcement_appeal_submitted' AND target=$1")
        .bind(rejected.to_string()).fetch_one(pool).await?;
    assert_eq!(prior, ("rejected".into(), 4));

    let mut lock = lock_appeal_owner(pool, owner).await?;
    let pending = tokio::spawn(player_app.oneshot(request(&owner_cookie, "en", fresh, &valid, 2)?));
    wait_staff_locks(pool, &application, 1).await?;
    sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
        .bind(oteryn_identity::mfa::digest(&bearer))
        .execute(&mut *lock)
        .await?;
    lock.commit().await?;
    assert_eq!(pending.await??.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM support_appeal_workflows WHERE sanction_id=$1"
        )
        .bind(fresh)
        .fetch_one(pool)
        .await?,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_log WHERE target=$1 AND action='support.enforcement_appeal_submitted'")
            .bind(fresh.to_string()).fetch_one(pool).await?, 0
    );
    Ok(())
}

async fn lock_appeal_owner(pool: &PgPool, owner: Uuid) -> Result<Transaction<'static, Postgres>> {
    let mut lock = pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(owner)
        .execute(&mut *lock)
        .await?;
    Ok(lock)
}

async fn appeal_decision_race(
    pool: &PgPool,
    app: Router,
    owner: Uuid,
    staff: Uuid,
    sanction: Uuid,
    cookie: &str,
    csrf: &str,
) -> TestResult {
    let accepted = "lock_version=1&action=appeal&appeal_status=accepted&appeal_outcome=Overturned";
    let rejected = "lock_version=1&action=appeal&appeal_status=rejected&appeal_outcome=Upheld";
    let host = "staff.test";
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=(SELECT id FROM roles WHERE key='moderator')")
        .bind(staff).execute(pool).await?;
    let allowed = app
        .clone()
        .oneshot(
            Request::get("/admin/support/tickets")
                .header("host", host)
                .header("cookie", cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(
        allowed.status(),
        StatusCode::OK,
        "the support actor has a live MFA staff session"
    );
    assert_eq!(
        staff_post(
            app.clone(),
            host,
            cookie,
            csrf,
            "moderation/enforcement",
            sanction,
            accepted
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='moderator'")
        .bind(staff).execute(pool).await?;

    let application: String = sqlx::query_scalar("SELECT current_setting('application_name')")
        .fetch_one(pool)
        .await?;
    sqlx::raw_sql(
        "CREATE FUNCTION f4_wait_in_commit() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN PERFORM pg_advisory_xact_lock(84209, 9130); RETURN NEW; END $$;
         CREATE CONSTRAINT TRIGGER f4_wait_in_commit AFTER INSERT ON audit_log
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
         WHEN (NEW.action = 'support.enforcement_appeal_updated')
         EXECUTE FUNCTION f4_wait_in_commit()",
    )
    .execute(pool)
    .await?;
    // Stage expiry after the first authorization completes so slow setup does
    // not consume the short proof lifetime before the transition begins.
    sqlx::raw_sql(
        "CREATE FUNCTION f4_expire_staff_proof() RETURNS trigger LANGUAGE plpgsql AS
         $$
         DECLARE expiry timestamptz := LEAST(
             clock_timestamp() + interval '1700 milliseconds',
             to_timestamp(current_setting('oteryn.mutation_deadline')::double precision)
                 - interval '400 milliseconds');
         BEGIN
             IF TG_ARGV[0] = 'session' THEN
                 UPDATE web_sessions SET absolute_expires_at=expiry WHERE account_id=NEW.actor;
             ELSE
                 UPDATE account_mfa_tokens SET expires_at=expiry
                 WHERE account_id=NEW.actor AND purpose='grant';
             END IF;
             RETURN NEW;
         END $$",
    )
    .execute(pool)
    .await?;
    // Make each authorization component the earliest deadline in turn.
    for proof in ["session", "mfa"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE OR REPLACE TRIGGER f4_expire_staff_proof BEFORE INSERT ON audit_log
             FOR EACH ROW WHEN (NEW.action = 'support.enforcement_appeal_updated')
             EXECUTE FUNCTION f4_expire_staff_proof('{proof}')"
        )))
        .execute(pool)
        .await?;
        let mut blocker = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(84209, 9130)")
            .execute(&mut *blocker)
            .await?;
        let staff_app = app.clone();
        let cookie = cookie.to_owned();
        let csrf = csrf.to_owned();
        let started = tokio::time::Instant::now();
        let pending = tokio::spawn(async move {
            staff_post(
                staff_app,
                host,
                &cookie,
                &csrf,
                "moderation/enforcement",
                sanction,
                accepted,
            )
            .await
        });
        wait_for_appeal_commit(pool, &application, &pending).await?;
        // Keep the lock held and require the proof's deadline to win over the
        // three-second request timer. The staged expiry rolls back as well.
        assert_eq!(
            tokio::time::timeout_at(started + std::time::Duration::from_millis(2900), pending)
                .await???,
            StatusCode::SERVICE_UNAVAILABLE
        );
        blocker.rollback().await?;
        let state: (String, String, i64) = sqlx::query_as(
            "SELECT s.status,a.status,a.version FROM sanctions s JOIN support_appeal_workflows a ON a.sanction_id=s.id WHERE s.id=$1")
            .bind(sanction).fetch_one(pool).await?;
        assert_eq!(state, ("active".into(), "requested".into(), 1));
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_log WHERE target=$1 AND action='support.enforcement_appeal_updated'")
            .bind(sanction.to_string()).fetch_one(pool).await?, 0);
    }
    sqlx::raw_sql(
        "DROP TRIGGER f4_wait_in_commit ON audit_log;
         DROP FUNCTION f4_wait_in_commit();
         DROP TRIGGER f4_expire_staff_proof ON audit_log;
         DROP FUNCTION f4_expire_staff_proof()",
    )
    .execute(pool)
    .await?;

    let lock = lock_appeal_owner(pool, owner).await?;
    let start = |form: &'static str| {
        let app = app.clone();
        let cookie = cookie.to_owned();
        let csrf = csrf.to_owned();
        tokio::spawn(async move {
            staff_post(
                app,
                host,
                &cookie,
                &csrf,
                "moderation/enforcement",
                sanction,
                form,
            )
            .await
        })
    };
    let accept = start(accepted);
    let reject = start(rejected);
    wait_staff_locks(pool, &application, 2).await?;
    lock.commit().await?;
    let (accept, reject) = (accept.await??, reject.await??);
    assert!(
        matches!(
            (accept, reject),
            (StatusCode::SEE_OTHER, StatusCode::CONFLICT)
                | (StatusCode::CONFLICT, StatusCode::SEE_OTHER)
        ),
        "opposing decisions returned {accept} and {reject}"
    );
    let (sanction_status, appeal_status): (String, String) = sqlx::query_as(
        "SELECT s.status,a.status FROM sanctions s JOIN support_appeal_workflows a ON a.sanction_id=s.id WHERE s.id=$1"
    ).bind(sanction).fetch_one(pool).await?;
    if accept == StatusCode::SEE_OTHER {
        assert_eq!(
            (sanction_status.as_str(), appeal_status.as_str()),
            ("revoked", "accepted")
        );
    } else {
        assert_eq!(
            (sanction_status.as_str(), appeal_status.as_str()),
            ("active", "rejected")
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_log WHERE target=$1 AND action='support.enforcement_appeal_updated'")
            .bind(sanction.to_string()).fetch_one(pool).await?, 1
    );
    Ok(())
}

async fn wait_for_appeal_commit<T>(
    pool: &PgPool,
    application: &str,
    request: &tokio::task::JoinHandle<T>,
) -> TestResult {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE application_name=$1 AND query='COMMIT' AND wait_event_type='Lock' AND wait_event='advisory')")
                .bind(application).fetch_one(pool).await?;
            if blocked {
                return Ok(());
            }
            if request.is_finished() {
                return Err("request completed before blocking in COMMIT".into());
            }
            tokio::task::yield_now().await;
        }
    })
    .await?
}

async fn game_issuance(
    pool: &PgPool,
    unconfigured: Router,
    configured: Router,
    cookie: &str,
    csrf: &str,
    owner: Uuid,
) -> TestResult {
    let path = "/admin/moderation/enforcement/create";
    let host = "staff.test";
    let get = || {
        Request::get(path)
            .header("host", host)
            .header("cookie", cookie)
            .header("accept-language", "en")
            .body(Body::empty())
    };
    let page = unconfigured.clone().oneshot(get()?).await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(page.into_body(), 100_000).await?.to_vec())?;
    assert!(!html.contains("value=\"issue_game_sanction\""));
    let page = configured.clone().oneshot(get()?).await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(page.into_body(), 100_000).await?.to_vec())?;
    assert!(html.contains("value=\"issue_game_sanction\""));
    assert!(html.contains("/en/admin/moderation/enforcement/confirm"));

    let character = Uuid::now_v7();
    let world = Uuid::now_v7();
    sqlx::query(
        "UPDATE account_character_feed
        SET highest_epoch='1',watermark_epoch='1',source_authority='game',
            complete_through=floor(extract(epoch FROM clock_timestamp()))::bigint,
            observed_at=floor(extract(epoch FROM clock_timestamp()))::bigint WHERE id=1",
    )
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO account_character_snapshots
        (account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest)
        VALUES($1,'game','1','1',0,decode(repeat('00',32),'hex'))")
        .bind(owner).execute(pool).await?;
    sqlx::query(
        "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
                 VALUES($1,$2,$3,'Fixture Character','AVAILABLE')",
    )
    .bind(owner)
    .bind(character)
    .bind(world)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,
            from_projection_revision,to_projection_revision,projection_epoch,recovery_generation)
         VALUES($1,$2,$3,1,1,1,1,1)",
    )
    .bind(character)
    .bind(owner)
    .bind(world)
    .execute(pool)
    .await?;
    let key = Uuid::now_v7();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let form = format!(
        "lock_version=1&action=issue_game_sanction&profile=MUTE&target={owner}&character={character}&reason_code=42&public_reason=Public+decision&moderator_notes=Private+evidence&effective_at={now}&expires_at={}",
        now + 3600,
    );
    let post = |app| {
        staff_post(
            app,
            host,
            cookie,
            csrf,
            "moderation/enforcement",
            key,
            &form,
        )
    };
    assert_eq!(post(unconfigured).await?, StatusCode::NOT_FOUND);
    assert_eq!(post(configured.clone()).await?, StatusCode::FORBIDDEN);
    let bearer = cookie.split_once('=').ok_or("missing session token")?.1;
    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '5 minutes' WHERE id_hash=$1")
        .bind(oteryn_identity::mfa::digest(bearer))
        .execute(pool)
        .await?;
    assert_eq!(post(configured.clone()).await?, StatusCode::SEE_OTHER);
    assert_eq!(post(configured).await?, StatusCode::SEE_OTHER);

    let (revision, audits, notices, emails): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (convert_from(command,'UTF8')::jsonb->>'policy_revision')::bigint,
                (SELECT count(*) FROM audit_log WHERE request_id=$1),
                (SELECT count(*) FROM notifications WHERE account_id=$2 AND body LIKE '%Public decision%'),
                (SELECT count(*) FROM email_outbox WHERE account_id=$2 AND text_body LIKE '%Public decision%')
         FROM support_enforcement_commands WHERE operation_id=$1 AND intent='APPLY'",
    )
    .bind(key).bind(owner).fetch_one(pool).await?;
    assert_eq!((revision, audits, notices, emails), (9, 1, 1, 1));
    Ok(())
}
