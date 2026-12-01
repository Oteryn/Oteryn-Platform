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
async fn postgres_closing_report_preserves_private_notes() -> TestResult {
    configured_staff_fixture(
        "postgres_closing_report_preserves_private_notes",
        Some("notes"),
    )
    .await
}

#[tokio::test]
async fn postgres_configured_character_issuance_and_typed_appeals() -> TestResult {
    configured_staff_fixture(
        "postgres_configured_character_issuance_and_typed_appeals",
        Some("typed"),
    )
    .await
}

#[tokio::test]
async fn postgres_committed_issuance_replays_after_feed_expiry_and_transfer() -> TestResult {
    configured_staff_fixture(
        "postgres_committed_issuance_replays_after_feed_expiry_and_transfer",
        Some("replay"),
    )
    .await
}

#[tokio::test]
async fn postgres_typed_revocation_uses_the_typed_stream_and_preserves_appeals() -> TestResult {
    configured_staff_fixture(
        "postgres_typed_revocation_uses_the_typed_stream_and_preserves_appeals",
        Some("revoke"),
    )
    .await
}

#[tokio::test]
async fn postgres_typed_jail_revocation_uses_the_typed_stream() -> TestResult {
    configured_staff_fixture(
        "postgres_typed_jail_revocation_uses_the_typed_stream",
        Some("revoke-jail"),
    )
    .await
}

#[tokio::test]
async fn postgres_reconciles_legacy_revocation_of_a_typed_stream() -> TestResult {
    configured_staff_fixture(
        "postgres_reconciles_legacy_revocation_of_a_typed_stream",
        Some("repair"),
    )
    .await
}

#[tokio::test]
async fn postgres_staff_issuance_requires_the_game_exchange() -> TestResult {
    configured_staff_fixture(
        "postgres_staff_issuance_requires_the_game_exchange",
        Some("unavailable"),
    )
    .await
}

#[tokio::test]
async fn postgres_report_review_preserves_category_and_atlas_publication() -> TestResult {
    configured_staff_fixture(
        "postgres_report_review_preserves_category_and_atlas_publication",
        Some("report-review"),
    )
    .await
}

#[tokio::test]
async fn postgres_localized_staff_mutates_suspended_owner_ticket() -> TestResult {
    configured_staff_fixture(
        "postgres_localized_staff_mutates_suspended_owner_ticket",
        Some("suspended-ticket"),
    )
    .await
}

async fn configured_staff_fixture(test_name: &str, scenario: Option<&str>) -> TestResult {
    // Exercise the configured production composition with an isolated, explicit
    // fixture environment; never mutate process-global environment in the suite.
    if std::env::var("OTERYN_LK_STAFF_SUPPORT_FIXTURE").as_deref() != Ok("1") {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                &format!("tickets::staff_tests::{test_name}"),
                "--nocapture",
            ])
            .env("OTERYN_LK_STAFF_SUPPORT_FIXTURE", "1")
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", "staff.test")
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.test")
            .env("OTERYN_SUPPORT_TICKETS", "true")
            .env("OTERYN_REPORTS_ENABLED", "true")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "07".repeat(32))
            .env(
                "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                "https://portal.example.test/unsubscribe",
            )
            .status()?;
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
        .max_connections(1)
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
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
    let grant = oteryn_identity::mfa::random_token()?;
    let generation: Uuid = sqlx::query_scalar("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,decode('01','hex'),true) RETURNING generation").bind(staff).fetch_one(&pool).await?;
    sqlx::query("INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at) VALUES($1,$2,$3,$4,'grant',now()+interval '1 hour')")
        .bind(oteryn_identity::mfa::digest(&grant)).bind(staff).bind(generation).bind(oteryn_identity::mfa::digest("synthetic-hash")).execute(&pool).await?;
    let bearer = oteryn_identity::mfa::random_token()?;
    let csrf = "a".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,data,authorization_generation) VALUES($1,$2,now()+interval '1 hour',now()+interval '1 hour','test',$3,$4,(SELECT native_security_generation FROM accounts WHERE id=$2))")
        .bind(oteryn_identity::mfa::digest(&bearer)).bind(staff).bind(&csrf).bind(serde_json::json!({"mfa_grant":grant})).execute(&pool).await?;
    let cookie = format!("__Host-oteryn_session={bearer}");
    let ticket: Uuid = sqlx::query_scalar("INSERT INTO tickets(account_id,request_key,category,subject) VALUES($1,$2,'account','Existing ticket') RETURNING id").bind(owner).bind(Uuid::now_v7()).fetch_one(&pool).await?;
    let report: Uuid = sqlx::query_scalar("INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference) VALUES($1,$2,'player','conduct','Existing report') RETURNING id").bind(owner).bind(Uuid::now_v7()).fetch_one(&pool).await?;
    let sanction: Uuid = sqlx::query_scalar("INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by) VALUES($1,'warning','active','Existing sanction',to_timestamp(1794000000),to_timestamp(1894000000),$2) RETURNING id").bind(owner).bind(staff).fetch_one(&pool).await?;
    sqlx::query("INSERT INTO support_appeal_workflows(sanction_id,owner_id,status,message) VALUES($1,$2,'requested','Please review')").bind(sanction).bind(owner).execute(&pool).await?;
    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled) VALUES($1,'support',true,true)").bind(owner).execute(&pool).await?;
    let host = "staff.test".to_owned();
    let typed = matches!(
        scenario,
        Some("typed" | "replay" | "revoke" | "revoke-jail" | "repair" | "unavailable")
    );
    let lookup = |key: &str| match key {
        "OTERYN_SUPPORT_TICKETS" | "OTERYN_REPORTS_ENABLED" | "OTERYN_ADMIN_PANEL" => {
            Some("true".to_owned())
        }
        "OTERYN_ADMIN_HOST" => Some(host.clone()),
        // Synthetic test keys; grant checks never decrypt the fixture secret.
        "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
        "PORTAL_STAFF_CHARACTER_ENFORCEMENT_ENABLED" | "PORTAL_GAME_ENFORCEMENT_ENABLED"
            if typed =>
        {
            Some("true".into())
        }
        "PORTAL_GAME_ENFORCEMENT_PROFILES" if scenario == Some("revoke-jail") => {
            Some(r#"["JAIL"]"#.into())
        }
        "PORTAL_GAME_ENFORCEMENT_PROFILES" if typed => Some(r#"["MUTE"]"#.into()),
        "PORTAL_GAME_ENFORCEMENT_POLICY_REVISION" if typed => Some("9".into()),
        "OTERYN_NOTIFY_UNSUBSCRIBE_KEY" => Some("k".repeat(32)),
        "OTERYN_NOTIFY_UNSUBSCRIBE_URL" => Some("https://portal.test/unsubscribe".to_owned()),
        _ => None,
    };
    let app = configured_staff_router_with_exchange(
        pool.clone(),
        &lookup,
        typed && scenario != Some("unavailable"),
    )
    .map_err(|error| error.to_string())?;
    if matches!(
        scenario,
        Some("notes" | "report-review" | "suspended-ticket")
    ) || typed
    {
        match scenario {
            Some("notes") => {
                report_closure_notes(&pool, app, &host, &cookie, &csrf, owner, report).await?
            }
            Some(
                mode @ ("typed" | "replay" | "revoke" | "revoke-jail" | "repair" | "unavailable"),
            ) => {
                let paused = configured_staff_router_from(pool.clone(), &lookup)
                    .map_err(|error| error.to_string())?;
                typed_issuance_and_appeals(
                    &pool,
                    (app, paused),
                    (&host, &cookie, &csrf),
                    staff,
                    owner,
                    mode,
                )
                .await?
            }
            Some("report-review") => {
                let disabled = configured_staff_router_from(pool.clone(), &|key| {
                    if key == "OTERYN_REPORTS_ENABLED" {
                        None
                    } else {
                        lookup(key)
                    }
                })
                .map_err(|error| error.to_string())?;
                report_review(&pool, app, disabled, (&host, &cookie, &csrf), owner, report).await?;
            }
            _ => localized_suspended_ticket(&pool, (&host, &cookie, &csrf), owner, ticket).await?,
        }
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        root.close().await;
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
                "lock_version=1&action=moderate&status=reviewing&public_outcome=&moderator_notes="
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
                    "lock_version={ticket_version}&action=reply&body=Concurrent+reply&internal=true"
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
    assert_eq!(
        post(
            "support/tickets",
            ticket,
            "lock_version=1&action=reply&body=Staff+reply&internal=false".into()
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
            "lock_version=1&action=ticket_status&status=closed".into()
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
            "lock_version=2&action=reply&body=Private+internal+note&internal=true".into()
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
            "lock_version=3&action=ticket_status&status=resolved".into()
        )
        .await?,
        StatusCode::SEE_OTHER
    );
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
    assert!(notice.contains("Odrzucone: Missing detail"));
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
    assert_eq!(post("moderation/enforcement",sanction,format!("lock_version=1&action=sanction&status=active&target={owner}&category=warning&public_reason=Updated&moderator_notes=Private&effective_at=1794000000&expires_at=1894000000")).await?,StatusCode::SEE_OTHER);
    assert_eq!(
        post(
            "moderation/enforcement",
            sanction,
            "lock_version=2&action=appeal&appeal_status=reviewing&appeal_outcome=".into()
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    sqlx::query("CREATE FUNCTION reject_appeal_audit() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''audit unavailable''; END'").execute(&pool).await?;
    sqlx::query("CREATE TRIGGER reject_appeal_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION reject_appeal_audit()").execute(&pool).await?;
    let notification_count: i64 = sqlx::query_scalar("SELECT count(*) FROM notifications")
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        post(
            "moderation/enforcement",
            sanction,
            "lock_version=4&action=appeal&appeal_status=accepted&appeal_outcome=Accepted".into()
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
            "lock_version=4&action=appeal&appeal_status=accepted&appeal_outcome=Accepted".into()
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
    let created = Uuid::now_v7();
    assert_eq!(post("moderation/enforcement",created,format!("lock_version=1&action=sanction&create=true&status=active&target={owner}&category=warning&public_reason=Created&moderator_notes=&effective_at=1794000000&expires_at=1894000000")).await?,StatusCode::SEE_OTHER);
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
            "lock_version=2&action=moderate&status=closed&public_outcome=Closed&moderator_notes="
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
    let pending = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'synthetic-hash','pending_verification','en')").bind(pending).bind(format!("{pending}@example.invalid")).execute(&pool).await?;
    let pending_report:Uuid=sqlx::query_scalar("INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference) VALUES($1,$2,'player','conduct','Pending reporter') RETURNING id").bind(pending).bind(Uuid::now_v7()).fetch_one(&pool).await?;
    assert_eq!(post("moderation/reports",pending_report,"lock_version=1&action=moderate&status=rejected&public_outcome=Reviewed&moderator_notes=".into()).await?,StatusCode::SEE_OTHER);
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
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    root.close().await;
    eprintln!("{test_name} duration: {:?}", started.elapsed());
    Ok(())
}
async fn report_review(
    pool: &PgPool,
    enabled: Router,
    disabled: Router,
    (host, cookie, csrf): (&str, &str, &str),
    owner: Uuid,
    report: Uuid,
) -> TestResult {
    let publication = Uuid::now_v7();
    sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES ($1,$2,'ready')")
        .bind(publication)
        .bind("a".repeat(40))
        .execute(pool)
        .await?;
    sqlx::query("UPDATE player_reports SET category='cheating' WHERE id=$1")
        .bind(report)
        .execute(pool)
        .await?;
    let atlas: Uuid = sqlx::query_scalar(
        "INSERT INTO atlas_map_reports(account_id,x,y,floor,description,world_version_id)
         VALUES($1,12,34,7,'Incorrect trail marker',$2) RETURNING id",
    )
    .bind(owner)
    .bind(publication)
    .fetch_one(pool)
    .await?;
    let get = |app: &Router, path: String| {
        Ok::<_, axum::http::Error>(
            app.clone().oneshot(
                Request::get(path)
                    .header("host", host)
                    .header("cookie", cookie)
                    .body(Body::empty())?,
            ),
        )
    };
    let queue = "/admin/moderation/reports";
    let listing = get(&disabled, queue.to_owned())?.await?;
    assert_eq!(listing.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(listing.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains(&format!("{queue}/{atlas}")));
    assert!(!html.contains(&format!("{queue}/{report}")));
    let atlas_detail = get(&disabled, format!("{queue}/{atlas}"))?.await?;
    assert_eq!(atlas_detail.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(atlas_detail.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains(&format!("<code>{publication}</code>")));
    assert_eq!(
        get(&disabled, format!("{queue}/{report}"))?.await?.status(),
        StatusCode::NOT_FOUND
    );
    let player_detail = get(&enabled, format!("{queue}/{report}"))?.await?;
    assert_eq!(player_detail.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(player_detail.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains("<dd>cheating</dd>"));

    let form =
        "lock_version=1&action=moderate&status=actioned&public_outcome=Fixed&moderator_notes=";
    for (token, id, expected) in [
        ("invalid", atlas, StatusCode::FORBIDDEN),
        (csrf, report, StatusCode::NOT_FOUND),
        (csrf, atlas, StatusCode::SEE_OTHER),
        (csrf, atlas, StatusCode::CONFLICT),
    ] {
        assert_eq!(
            staff_post(
                disabled.clone(),
                host,
                cookie,
                token,
                "moderation/reports",
                id,
                form
            )
            .await?,
            expected,
        );
    }
    let (status, outcome): (String, String) =
        sqlx::query_as("SELECT status,public_outcome FROM atlas_map_reports WHERE id=$1")
            .bind(atlas)
            .fetch_one(pool)
            .await?;
    assert_eq!((status.as_str(), outcome.as_str()), ("resolved", "Fixed"));
    Ok(())
}

async fn localized_suspended_ticket(
    pool: &PgPool,
    (host, cookie, csrf): (&str, &str, &str),
    owner: Uuid,
    ticket: Uuid,
) -> TestResult {
    let app = web::configured_router(pool.clone()).map_err(|error| error.to_string())?;
    sqlx::query("UPDATE accounts SET status='suspended',locale='pl' WHERE id=$1")
        .bind(owner)
        .execute(pool)
        .await?;
    let post = |path, token, form| {
        Ok::<_, axum::http::Error>(
            app.clone().oneshot(
                Request::post(format!("/pl/admin/support/tickets/{ticket}/{path}"))
                    .header("host", host)
                    .header("origin", format!("https://{host}"))
                    .header("cookie", cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                        [127, 0, 0, 1],
                        10001,
                    ))))
                    .body(Body::from(format!("_csrf={token}&{form}")))?,
            ),
        )
    };
    let reply = "lock_version=1&body=Follow+up";
    for (path, token, form, expected) in [
        ("reply", "invalid", reply, StatusCode::FORBIDDEN),
        ("reply", csrf, reply, StatusCode::FOUND),
        (
            "status",
            csrf,
            "lock_version=1&status=closed",
            StatusCode::CONFLICT,
        ),
        (
            "status",
            csrf,
            "lock_version=2&status=closed",
            StatusCode::FOUND,
        ),
    ] {
        let response = post(path, token, form)?.await?;
        assert_eq!(response.status(), expected);
        if expected == StatusCode::FOUND {
            assert_eq!(
                response.headers()["location"],
                format!("/pl/admin/support/tickets/{ticket}")
            );
        }
    }
    let (status, version): (String, i64) =
        sqlx::query_as("SELECT status,lock_version FROM tickets WHERE id=$1")
            .bind(ticket)
            .fetch_one(pool)
            .await?;
    assert_eq!((status.as_str(), version), ("closed", 3));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_log WHERE target=$1 AND action IN ('support.ticket_replied','support.ticket_status_changed')")
            .bind(ticket.to_string()).fetch_one(pool).await?, 2
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM notifications WHERE account_id=$1 AND position($2 in body) > 0"
        )
        .bind(owner)
        .bind(format!("/pl/support/tickets/{ticket}"))
        .fetch_one(pool)
        .await?,
        2
    );
    Ok(())
}

async fn report_closure_notes(
    pool: &PgPool,
    app: Router,
    host: &str,
    cookie: &str,
    csrf: &str,
    owner: Uuid,
    report: Uuid,
) -> TestResult {
    let atlas: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO atlas_map_reports(account_id,x,y,floor,description)
         VALUES($1,1,2,7,'Trail marker'),($1,1,3,7,'Map marker') RETURNING id",
    )
    .bind(owner)
    .fetch_all(pool)
    .await?;
    for (id, clear) in [(report, false), (atlas[0], false), (atlas[1], true)] {
        let post = |token, form| {
            staff_post(
                app.clone(),
                host,
                cookie,
                token,
                "moderation/reports",
                id,
                form,
            )
        };
        assert_eq!(
            post(csrf, "lock_version=1&action=moderate&status=actioned&public_outcome=Reviewed&moderator_notes=Private").await?,
            StatusCode::SEE_OTHER
        );
        let close =
            "lock_version=2&action=moderate&status=closed&public_outcome=Closed&moderator_notes=";
        if clear {
            assert_eq!(
                post("invalid", "lock_version=2&action=moderate&status=closed&public_outcome=Closed&moderator_notes=&clear_moderator_notes=true").await?,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                post(csrf, "lock_version=2&action=moderate&status=closed&public_outcome=Closed&moderator_notes=New&clear_moderator_notes=true").await?,
                StatusCode::UNPROCESSABLE_ENTITY
            );
            let page = app
                .clone()
                .oneshot(
                    Request::get(format!("/admin/moderation/reports/{id}"))
                        .header("host", host)
                        .header("cookie", cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(page.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(page.into_body(), 100000).await?.to_vec())?;
            assert!(html.contains("name=\"clear_moderator_notes\""));
        }
        let close = if clear {
            format!("{close}&clear_moderator_notes=true")
        } else {
            close.to_owned()
        };
        assert_eq!(post(csrf, &close).await?, StatusCode::SEE_OTHER);
        let saved: (String, Option<String>) =
            sqlx::query_as("SELECT status,moderator_notes FROM support_report_queue WHERE id=$1")
                .bind(id)
                .fetch_one(pool)
                .await?;
        assert_eq!(saved.0, "closed");
        assert_eq!(saved.1.as_deref(), (!clear).then_some("Private"));
    }
    Ok(())
}

async fn typed_issuance_and_appeals(
    pool: &PgPool,
    (app, paused): (Router, Router),
    (host, cookie, csrf): (&str, &str, &str),
    staff: Uuid,
    owner: Uuid,
    mode: &str,
) -> TestResult {
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(staff).execute(pool).await?;
    let get_staff = |path: &str| {
        Ok::<_, axum::http::Error>(
            app.clone().oneshot(
                Request::get(path)
                    .header("host", host)
                    .header("cookie", cookie)
                    .body(Body::empty())?,
            ),
        )
    };
    let page = get_staff("/admin/moderation/enforcement/create")?.await?;
    assert_eq!(page.status(), StatusCode::OK);
    let page = String::from_utf8(to_bytes(page.into_body(), 100000).await?.to_vec())?;
    if mode == "unavailable" {
        assert!(!page.contains("value=\"issue_game_sanction\""));
        assert!(page.contains("value=\"sanction\""));
        let form = format!(
            "lock_version=1&action=issue_game_sanction&profile=MUTE&target={owner}&character={}&reason_code=42&public_reason=Reason&moderator_notes=&effective_at=1894000000&expires_at=1894003600",
            Uuid::now_v7()
        );
        assert_eq!(
            staff_post(
                app,
                host,
                cookie,
                csrf,
                "moderation/enforcement",
                Uuid::now_v7(),
                &form
            )
            .await?,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM support_enforcement_commands")
                .fetch_one(pool)
                .await?,
            0
        );
        return Ok(());
    }
    let (profile, disabled_profile) = if mode == "revoke-jail" {
        ("JAIL", "MUTE")
    } else {
        ("MUTE", "JAIL")
    };
    let (before_game_action, _) = page
        .split_once("value=\"issue_game_sanction\"")
        .ok_or("missing Game issuance form")?;
    let (_, action) = before_game_action
        .rsplit_once("action=\"/admin/moderation/enforcement/")
        .ok_or("missing Game issuance target")?;
    let request: Uuid = action
        .split('"')
        .next()
        .ok_or("missing request key")?
        .parse()?;
    assert!(page.contains(&format!("value=\"{profile}\"")));
    assert!(!page.contains(&format!("value=\"{disabled_profile}\"")));
    assert!(!page.contains("value=\"character_sanction\""));

    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='game',complete_through=floor(extract(epoch FROM clock_timestamp()))::bigint,observed_at=floor(extract(epoch FROM clock_timestamp()))::bigint WHERE id=1").execute(pool).await?;
    let character = Uuid::now_v7();
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES ($1,'game','1','1',0,decode(repeat('00',32),'hex'))")
        .bind(owner).execute(pool).await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Fixture Character','AVAILABLE')")
        .bind(owner).bind(character).bind(Uuid::now_v7()).execute(pool).await?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let form = |profile, character| {
        format!(
            "lock_version=1&action=issue_game_sanction&profile={profile}&target={owner}&character={character}&reason_code=42&public_reason=Public+decision&moderator_notes=Private+evidence&effective_at={now}&expires_at={}",
            now + 3600
        )
    };
    let post = async |token: &str, input: &str| {
        staff_post(
            app.clone(),
            host,
            cookie,
            token,
            "moderation/enforcement",
            request,
            input,
        )
        .await
    };
    assert_eq!(
        post(csrf, &form(disabled_profile, character)).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post("invalid", &form(profile, character)).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(csrf, &form(profile, Uuid::now_v7())).await?,
        StatusCode::FORBIDDEN
    );
    let valid = form(profile, character);
    let legacy = format!(
        "lock_version=1&action=character_sanction&create=true&profile=MUTE&target={owner}&character_id={character}&status=active&public_reason=Legacy&moderator_notes=&effective_at={now}&expires_at={}",
        now + 3600
    );
    assert_eq!(post(csrf, &legacy).await?, StatusCode::NOT_FOUND);
    assert_eq!(post(csrf, &valid).await?, StatusCode::SEE_OTHER);
    if mode == "replay" {
        sqlx::query(
            "UPDATE account_character_feed SET complete_through=complete_through-60 WHERE id=1",
        )
        .execute(pool)
        .await?;
        assert_eq!(post(csrf, &valid).await?, StatusCode::SEE_OTHER);
        assert_eq!(
            staff_post(
                app.clone(),
                host,
                cookie,
                csrf,
                "moderation/enforcement",
                Uuid::now_v7(),
                &valid
            )
            .await?,
            StatusCode::SERVICE_UNAVAILABLE
        );
        // Refresh the feed after the original owner loses the character.
        sqlx::query("DELETE FROM account_characters WHERE account_id=$1 AND character_id=$2")
            .bind(owner)
            .bind(character)
            .execute(pool)
            .await?;
        sqlx::query(
            "INSERT INTO account_character_snapshots(
                account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest)
             VALUES($1,'game','1','1',0,decode(repeat('00',32),'hex'))",
        )
        .bind(staff).execute(pool).await?;
        sqlx::query(
            "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
             VALUES($1,$2,$3,'Fixture Character','AVAILABLE')",
        )
        .bind(staff)
        .bind(character)
        .bind(Uuid::now_v7())
        .execute(pool)
        .await?;
        sqlx::query("WITH now AS (SELECT floor(extract(epoch FROM clock_timestamp()))::bigint AS epoch)
            UPDATE account_character_feed SET complete_through=now.epoch,observed_at=now.epoch FROM now WHERE id=1")
            .execute(pool).await?;
        assert_eq!(post(csrf, &valid).await?, StatusCode::SEE_OTHER);
        assert_eq!(
            staff_post(
                app.clone(),
                host,
                cookie,
                csrf,
                "moderation/enforcement",
                Uuid::now_v7(),
                &valid
            )
            .await?,
            StatusCode::FORBIDDEN
        );
    }

    assert_eq!(post(csrf, &valid).await?, StatusCode::SEE_OTHER);
    assert_eq!(post("invalid", &valid).await?, StatusCode::FORBIDDEN);
    assert_eq!(
        post(csrf, &valid.replace("Private+evidence", "Changed+evidence")).await?,
        StatusCode::CONFLICT
    );
    let effects: (i64, i64, i64) = sqlx::query_as(
        "SELECT
            (SELECT count(*) FROM audit_log WHERE request_id=$1),
            (SELECT count(*) FROM notifications WHERE account_id=$2 AND body LIKE '%Public decision%'),
            (SELECT count(*) FROM support_appeal_workflows WHERE owner_id=$2 AND typed_enforcement)",
    )
    .bind(request).bind(owner).fetch_one(pool).await?;
    assert_eq!(effects, (1, 1, 1));
    let (id, note, game): (Uuid, String, serde_json::Value) = sqlx::query_as(
        "SELECT d.id,d.moderator_notes,convert_from(c.command,'UTF8')::jsonb
         FROM support_enforcement_decisions d JOIN support_enforcement_commands c ON c.sanction_stream_id=d.id",
    )
    .fetch_one(pool).await?;
    assert_eq!(note, "Private evidence");
    assert_eq!(game["policy_revision"], 9);
    assert_eq!(game["account_id"], owner.to_string());
    assert!(!game.to_string().contains("Private evidence"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM support_enforcement_commands")
            .fetch_one(pool)
            .await?,
        1
    );

    if mode == "replay" {
        // An older or restore-only stack could commit a fence outside A3's
        // range. It can coexist with retained evidence, but cannot serve a
        // new Game sanction. Restore the owner binding to isolate that check.
        sqlx::query(
            "UPDATE account_characters SET account_id=$1 WHERE account_id=$2 AND character_id=$3",
        )
        .bind(owner)
        .bind(staff)
        .bind(character)
        .execute(pool)
        .await?;
        sqlx::query("INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation) VALUES($1,'{}',$2)")
            .bind(Uuid::now_v7()).bind(format!("{:020}", u64::MAX)).execute(pool).await?;
        assert_eq!(post(csrf, &valid).await?, StatusCode::SEE_OTHER);
        assert_eq!(
            staff_post(
                app.clone(),
                host,
                cookie,
                csrf,
                "moderation/enforcement",
                Uuid::now_v7(),
                &valid
            )
            .await?,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM support_enforcement_commands")
                .fetch_one(pool)
                .await?,
            1
        );
    }

    if mode == "replay" {
        sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
            .bind(staff)
            .execute(pool)
            .await?;
        assert_eq!(post(csrf, &valid).await?, StatusCode::FORBIDDEN);
        return Ok(());
    }

    let staff_detail = get_staff(&format!("/admin/moderation/enforcement/{id}"))?.await?;
    assert_eq!(staff_detail.status(), StatusCode::OK);
    let staff_detail =
        String::from_utf8(to_bytes(staff_detail.into_body(), 100000).await?.to_vec())?;
    assert!(staff_detail.contains("Private evidence"));

    if mode == "repair" {
        return reconcile_legacy_revocation(pool, (app, host, cookie, csrf), id, staff).await;
    }

    if matches!(mode, "revoke" | "revoke-jail") {
        let path = format!("/admin/moderation/enforcement/{id}");
        for (lang, label) in [("en", "Revoke sanction"), ("pl", "Uchyl karę")] {
            for (router, available) in [(&app, true), (&paused, false)] {
                let page = router
                    .clone()
                    .oneshot(
                        Request::get(&path)
                            .header("host", host)
                            .header("cookie", cookie)
                            .header("accept-language", lang)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(page.status(), StatusCode::OK);
                let page = String::from_utf8(to_bytes(page.into_body(), 100000).await?.to_vec())?;
                assert_eq!(page.contains(label), available);
                assert_eq!(page.contains("value=\"revoke_typed_sanction\""), available);
                assert!(!page.contains("value=\"sanction\""));
            }
        }
        return typed_revocation_round_trip(
            pool,
            (app, paused),
            (host, cookie, csrf),
            id,
            owner,
            now,
        )
        .await;
    }

    let bearer = oteryn_identity::mfa::random_token()?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,data,authorization_generation) VALUES($1,$2,now()+interval '1 hour',now()+interval '1 hour','test',$3,'{}',(SELECT native_security_generation FROM accounts WHERE id=$2))")
        .bind(oteryn_identity::mfa::digest(&bearer)).bind(owner).bind(csrf).execute(pool).await?;
    let owner_cookie = format!("__Host-oteryn_session={bearer}");
    let portal = "https://portal.test";
    let player = crate::appeals::router(pool.clone(), portal);
    let disabled = crate::appeals::router_with_appeals(pool.clone(), portal, false);
    let detail = format!("/en/account/sanctions/{id}");
    for path in ["/en/account/sanctions", &detail] {
        let response = player
            .clone()
            .oneshot(
                Request::get(path)
                    .header("cookie", &owner_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
        assert!(html.contains("Public decision"));
        assert!(html.contains("Chat restriction"));
        assert!(html.contains("Awaiting a Game receipt"));
        if path == detail {
            assert!(html.contains(&format!("<code>{character}</code>")));
        }
        assert!(!html.contains("Private evidence"));
    }
    assert_eq!(
        player
            .clone()
            .oneshot(
                Request::get(&detail)
                    .header("cookie", cookie)
                    .body(Body::empty())?
            )
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let (operation, digest): (Uuid, String) = sqlx::query_as(
        "SELECT operation_id,command_digest FROM support_enforcement_commands WHERE sanction_stream_id=$1",
    ).bind(id).fetch_one(pool).await?;
    let body = format!(
        concat!(
            r#"{{"schema":"oteryn.enforcement_result.v1","operation_id":"{}","sanction_stream_id":"{}","#,
            r#""command_digest":"{}","receipt_revision":1,"state":"REJECTED","result_code":"TARGET_NOT_APPLICABLE","#,
            r#""accepted_decision_revision":0,"stream_state":"NONE","effective_until_ms":null,"runtime_effect":"NONE","#,
            r#""capability_revision":"fixture-1","recovery_generation":1,"decided_at_ms":{}}}"#
        ),
        operation,
        id,
        digest,
        now * 1000
    );
    let receipt = oteryn_internal_api::canonical::decode(body.as_bytes(), 1024, 4)?;
    crate::sanctions::enforcement::ingest(
        pool,
        &crate::sanctions::enforcement::Receipt::decode(&receipt)?,
        body.as_bytes(),
    )
    .await?;
    for (app, allow_appeal) in [(&player, true), (&disabled, false)] {
        let response = app
            .clone()
            .oneshot(
                Request::get(&detail)
                    .header("cookie", &owner_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
        assert!(html.contains("Platform decision status"));
        assert!(html.contains("Rejected by Game"));
        assert!(!html.contains("Awaiting a Game receipt"));
        assert_eq!(html.contains("value=\"submit\""), allow_appeal);
        assert!(html.contains("value=\"acknowledge\""));
    }
    let submit_disabled = "version=1&message=Review+this";
    for (path, fields) in [
        (detail.clone(), format!("action=submit&{submit_disabled}")),
        (format!("{detail}/appeal"), submit_disabled.to_owned()),
    ] {
        let response = disabled
            .clone()
            .oneshot(
                Request::post(path)
                    .header("cookie", &owner_cookie)
                    .header("origin", portal)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                        [127, 0, 0, 2],
                        10000,
                    ))))
                    .body(Body::from(format!("_csrf={csrf}&{fields}")))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    let workflow: (String, i64) =
        sqlx::query_as("SELECT status,version FROM support_appeal_workflows WHERE sanction_id=$1")
            .bind(id)
            .fetch_one(pool)
            .await?;
    assert_eq!(workflow, ("none".into(), 1));
    let player_post =
        |path: String, actor_cookie: &str, version: i64| {
            let mut request = Request::post(path)
                .header("cookie", actor_cookie)
                .header("origin", portal)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&action=submit&version={version}&message=Review+this"
                )))?;
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([127, 0, 0, 1], 10000)),
            ));
            Ok::<_, axum::http::Error>(player.clone().oneshot(request))
        };
    assert_eq!(
        player_post(detail.clone(), cookie, 1)?.await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        player_post(detail.clone(), &owner_cookie, 2)?
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        player_post(detail.clone(), &owner_cookie, 1)?
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let inbox = get_staff("/admin/moderation/enforcement/appeals")?.await?;
    assert_eq!(inbox.status(), StatusCode::OK);
    let inbox = String::from_utf8(to_bytes(inbox.into_body(), 100000).await?.to_vec())?;
    assert!(inbox.contains(&format!("/admin/moderation/enforcement/{id}")));
    Ok(())
}

async fn reconcile_legacy_revocation(
    pool: &PgPool,
    (app, host, cookie, csrf): (Router, &str, &str, &str),
    id: Uuid,
    staff: Uuid,
) -> TestResult {
    // Retain the exact lineage the old staff route committed, with a stale typed row.
    let mut tx = pool.begin().await?;
    sqlx::query(
        "SELECT support_sanction_export_append(sanction_stream_id,account_id,character_id,
             kind,reason_code,reason_text,starts_at_ms,ends_at_ms,true)
         FROM support_sanction_export_revisions WHERE sanction_stream_id=$1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let operation = Uuid::now_v7();
    let correlation = Uuid::now_v7();
    let audit_ref = oteryn_admin::audit::append(
        &mut tx,
        oteryn_admin::audit::Entry {
            context: oteryn_admin::audit::AuditContext { actor: Some(staff), request_id: correlation },
            action: "support.enforcement_command_issued",
            target: &id.to_string(),
            before: serde_json::json!({"decision_revision": 1}),
            after: serde_json::json!({"decision_revision": 2, "profile": "MUTE", "intent": "REVOKE", "operation_id": operation}),
        },
    ).await?;
    let (account, character, policy, effective): (Uuid, Uuid, i64, i64) = sqlx::query_as(
        "SELECT account_id,character_id,policy_revision,effective_at_ms FROM support_enforcement_decisions WHERE id=$1",
    ).bind(id).fetch_one(&mut *tx).await?;
    use crate::sanctions::enforcement::{self, Command, Intent, Profile, Profiles};
    enforcement::record(
        &mut tx,
        &Profiles::parse(Some(r#"["MUTE"]"#))?,
        &Command {
            operation_id: operation,
            sanction_stream_id: id,
            intent: Intent::Revoke,
            profile: Profile::Mute,
            decision_revision: 2,
            prior_decision_revision: Some(1),
            policy_revision: policy,
            account_id: account,
            character_id: character,
            effective_at_ms: None,
            expires_at_ms: None,
            reason_code: Some(42),
            decided_at_ms: effective,
            audit_ref,
            correlation_id: correlation,
        },
    )
    .await?
    .ok_or("historical revocation command")?;
    tx.commit().await?;

    let state = || {
        sqlx::query_as::<_, (i64, Option<i64>, bool)>(
        "SELECT revision,command_revision,revoked FROM support_enforcement_decisions WHERE id=$1",
    ).bind(id).fetch_one(pool)
    };
    assert_eq!(state().await?, (1, Some(1), false));
    let migration = include_str!(
        "../../../../migrations/20261215000680_support_reconcile_typed_revocations.sql"
    );
    sqlx::raw_sql(migration).execute(pool).await?;
    assert_eq!(state().await?, (2, Some(2), true));
    sqlx::raw_sql(migration).execute(pool).await?;
    assert_eq!(state().await?, (2, Some(2), true));

    crate::sanctions::Service::new(
        pool.clone(),
        crate::sanctions::Features {
            sanctions: true,
            game_access: false,
        },
    )
    .submit_enforcement_appeal(account, id, 2, "Please review")
    .await?;
    assert_eq!(
        staff_post(
            app,
            host,
            cookie,
            csrf,
            "moderation/enforcement",
            id,
            "lock_version=3&action=appeal&appeal_status=accepted&appeal_outcome=Reviewed"
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(state().await?, (3, Some(2), true));
    let heads: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT max(decision_revision) FROM support_sanction_export_revisions WHERE sanction_stream_id=$1),
                (SELECT max(decision_revision) FROM support_enforcement_commands WHERE sanction_stream_id=$1)",
    ).bind(id).fetch_one(pool).await?;
    assert_eq!(heads, (3, 2));
    Ok(())
}

async fn typed_revocation_round_trip(
    pool: &PgPool,
    (app, paused): (Router, Router),
    (host, cookie, csrf): (&str, &str, &str),
    id: Uuid,
    owner: Uuid,
    now: i64,
) -> TestResult {
    // Simulate a player submission between a staff GET and POST.
    crate::sanctions::Service::new(
        pool.clone(),
        crate::sanctions::Features {
            sanctions: true,
            game_access: false,
        },
    )
    .submit_enforcement_appeal(owner, id, 1, "Please review")
    .await?;
    let count = || {
        sqlx::query_as::<_, (i64, bool, i64, i64, i64)>(
        "SELECT revision,revoked,command_revision,
            (SELECT max(decision_revision) FROM support_sanction_export_revisions WHERE sanction_stream_id=$1),
            (SELECT max(decision_revision) FROM support_enforcement_commands WHERE sanction_stream_id=$1)
         FROM support_enforcement_decisions WHERE id=$1",
    ).bind(id).fetch_one(pool)
    };
    let post = async |router: &Router, token: &str, form: &str| {
        staff_post(
            router.clone(),
            host,
            cookie,
            token,
            "moderation/enforcement",
            id,
            form,
        )
        .await
    };
    let legacy = format!(
        "lock_version=2&action=sanction&status=revoked&target={owner}&category=restriction&public_reason=Public+decision&moderator_notes=&effective_at={now}&expires_at={}",
        now + 3600
    );
    let revoke = "lock_version=2&action=revoke_typed_sanction";
    assert_eq!(post(&app, csrf, &legacy).await?, StatusCode::CONFLICT);
    assert_eq!(post(&app, "invalid", revoke).await?, StatusCode::FORBIDDEN);
    assert_eq!(
        post(&app, csrf, "lock_version=1&action=revoke_typed_sanction").await?,
        StatusCode::CONFLICT
    );
    assert_eq!(post(&paused, csrf, revoke).await?, StatusCode::CONFLICT);
    assert_eq!(count().await?, (1, false, 1, 1, 1));

    assert_eq!(post(&app, csrf, revoke).await?, StatusCode::SEE_OTHER);
    assert_eq!(count().await?, (2, true, 2, 2, 2));
    assert_eq!(post(&app, csrf, revoke).await?, StatusCode::CONFLICT);
    assert_eq!(
        post(
            &app,
            csrf,
            "lock_version=3&action=appeal&appeal_status=accepted&appeal_outcome=Reviewed"
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(count().await?, (3, true, 2, 3, 2));
    let saved: (String, String, Option<String>) = sqlx::query_as(
        "SELECT q.status, q.appeal_status, d.moderator_notes FROM support_staff_sanction_queue q
         JOIN support_enforcement_decisions d USING(id) WHERE id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        saved,
        (
            "revoked".into(),
            "accepted".into(),
            Some("Private evidence".into())
        )
    );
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
