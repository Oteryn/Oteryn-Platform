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
async fn postgres_staff_panel_without_support_mail() -> TestResult {
    configured_staff_fixture("postgres_staff_panel_without_support_mail", Some("no-mail")).await
}

#[tokio::test]
async fn postgres_staff_ticket_routes_notify_suspended_owners() -> TestResult {
    configured_staff_fixture(
        "postgres_staff_ticket_routes_notify_suspended_owners",
        Some("suspended"),
    )
    .await
}

async fn configured_staff_fixture(test_name: &str, scenario: Option<&str>) -> TestResult {
    // Exercise the configured production composition with an isolated, explicit
    // fixture environment; never mutate process-global environment in the suite.
    if std::env::var("OTERYN_LK_STAFF_SUPPORT_FIXTURE").as_deref() != Ok("1") {
        let mut child = std::process::Command::new(std::env::current_exe()?);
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
            )
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.test");
        if scenario == Some("no-mail") {
            for key in [
                "OTERYN_SUPPORT_TICKETS",
                "OTERYN_REPORTS_ENABLED",
                "OTERYN_NOTIFY_UNSUBSCRIBE_KEY",
                "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
            ] {
                child.env_remove(key);
            }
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
    if matches!(scenario, Some("no-mail" | "suspended")) {
        let result = if scenario == Some("no-mail") {
            assert_staff_without_mail(&pool, (&cookie, &csrf), (owner, ticket, report, sanction))
                .await
        } else {
            assert_suspended_ticket_notifications(&pool, (&cookie, &csrf), (owner, ticket)).await
        };
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        return result;
    }
    let host = "staff.test".to_owned();
    let lookup = |key: &str| match key {
        "OTERYN_SUPPORT_TICKETS" | "OTERYN_REPORTS_ENABLED" | "OTERYN_ADMIN_PANEL" => {
            Some("true".to_owned())
        }
        "OTERYN_ADMIN_HOST" => Some(host.clone()),
        // Synthetic test keys; grant checks never decrypt the fixture secret.
        "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
        "OTERYN_NOTIFY_UNSUBSCRIBE_KEY" => Some("k".repeat(32)),
        "OTERYN_NOTIFY_UNSUBSCRIBE_URL" => Some("https://portal.test/unsubscribe".to_owned()),
        _ => None,
    };
    let app =
        configured_staff_router_from(pool.clone(), &lookup).map_err(|error| error.to_string())?;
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

async fn assert_staff_without_mail(
    pool: &PgPool,
    (cookie, csrf): (&str, &str),
    (owner, ticket, report, sanction): (Uuid, Uuid, Uuid, Uuid),
) -> TestResult {
    let http = |error: Box<dyn std::error::Error>| error.to_string();
    let app = oteryn_admin::web::configured_router(pool.clone())
        .map_err(http)?
        .merge(configured_staff_router(pool.clone()).map_err(http)?)
        .merge(configured_router(pool.clone()).map_err(http)?);
    // Opening player reports does not enable the staff notification path.
    let player_reports = configured_staff_router_from(pool.clone(), &|key| match key {
        "OTERYN_REPORTS_ENABLED" => Some("true".into()),
        _ => None,
    })
    .map_err(http)?;
    let disabled_staff = player_reports
        .oneshot(
            Request::get(format!("/admin/moderation/reports/{report}"))
                .header("host", "staff.test")
                .header("cookie", cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(disabled_staff.status(), StatusCode::NOT_FOUND);

    for enabled in ["OTERYN_SUPPORT_TICKETS", "OTERYN_REPORTS_ENABLED"] {
        let missing = configured_staff_router_from(pool.clone(), &|key| match key {
            "OTERYN_ADMIN_PANEL" => Some("true".into()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            _ if key == enabled => Some("true".into()),
            _ => None,
        });
        assert!(missing.is_err());
    }
    let host = "staff.test";
    for (path, expected) in [
        ("/admin".to_owned(), StatusCode::OK),
        (
            format!("/admin/support/tickets/{ticket}"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("/pl/admin/support/tickets/{ticket}"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("/en/admin/support/tickets/{ticket}"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("/admin/moderation/reports/{report}"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("/admin/moderation/enforcement/{sanction}"),
            StatusCode::OK,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(&path)
                    .header("host", host)
                    .header("cookie", cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), expected, "{path}");
        if path == "/admin" {
            let html = String::from_utf8(to_bytes(response.into_body(), 200000).await?.to_vec())?;
            assert!(!html.contains(r#"href="/admin/support/tickets""#));
        }
    }
    assert_eq!(
        staff_post(
            app,
            host,
            cookie,
            csrf,
            "moderation/enforcement",
            sanction,
            "lock_version=1&action=appeal&appeal_status=rejected&appeal_outcome=Reviewed"
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    let durable: (String, i64, i64) = sqlx::query_as(
        "SELECT status, (SELECT count(*) FROM notifications WHERE account_id=$2),
                        (SELECT count(*) FROM email_outbox WHERE account_id=$2)
         FROM support_appeal_workflows WHERE sanction_id=$1",
    )
    .bind(sanction)
    .bind(owner)
    .fetch_one(pool)
    .await?;
    assert_eq!(durable, ("rejected".into(), 1, 0));
    Ok(())
}

async fn assert_suspended_ticket_notifications(
    pool: &PgPool,
    (cookie, csrf): (&str, &str),
    (owner, ticket): (Uuid, Uuid),
) -> TestResult {
    use axum::extract::ConnectInfo;

    let app = configured_staff_router(pool.clone())
        .map_err(|error| error.to_string())?
        .merge(configured_router(pool.clone()).map_err(|error| error.to_string())?);
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(owner)
        .execute(pool)
        .await?;
    let host = "staff.test";
    let mut version = 1_i64;
    for lang in ["pl", "en"] {
        sqlx::query("UPDATE accounts SET locale=$2 WHERE id=$1")
            .bind(owner)
            .bind(lang)
            .execute(pool)
            .await?;
        for (action, localized, queue) in [
            (
                "reply",
                "body=Visible+reply",
                "action=reply&body=Queue+reply",
            ),
            (
                "status",
                "status=open",
                "action=ticket_status&status=waiting_staff",
            ),
        ] {
            let path = format!("/{lang}/admin/support/tickets/{ticket}/{action}");
            let request = |token: &str| {
                Request::post(&path)
                    .header("host", host)
                    .header("cookie", cookie)
                    .header("origin", "https://staff.test")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .extension(ConnectInfo(std::net::SocketAddr::from((
                        [127, 0, 0, 1],
                        3210,
                    ))))
                    .body(Body::from(format!(
                        "_csrf={token}&lock_version={version}&{localized}"
                    )))
            };
            assert_eq!(
                app.clone().oneshot(request("invalid")?).await?.status(),
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                app.clone().oneshot(request(csrf)?).await?.status(),
                StatusCode::FOUND
            );
            assert_eq!(
                app.clone().oneshot(request(csrf)?).await?.status(),
                StatusCode::CONFLICT
            );
            version += 1;
            assert_eq!(
                staff_post(
                    app.clone(),
                    host,
                    cookie,
                    csrf,
                    "support/tickets",
                    ticket,
                    &format!("lock_version={version}&{queue}")
                )
                .await?,
                StatusCode::SEE_OTHER
            );
            version += 1;
        }
        let link = format!("/{lang}/support/tickets/{ticket}");
        for (prefix, count) in [
            (text::text(lang, "notification-reply"), 2_i64),
            (text::text(lang, "notification-status"), 2_i64),
        ] {
            let pattern = format!("%{prefix} {link}%");
            let notices: (i64, i64) = sqlx::query_as(
                "SELECT (SELECT count(*) FROM notifications WHERE account_id=$1 AND body LIKE $2),
                        (SELECT count(*) FROM email_outbox WHERE account_id=$1 AND text_body LIKE $2)",
            ).bind(owner).bind(pattern).fetch_one(pool).await?;
            assert_eq!(notices, (count, count));
        }
    }
    let durable: (i64, String, i64) = sqlx::query_as(
        "SELECT lock_version,status,(SELECT count(*) FROM ticket_messages WHERE ticket_id=$1 AND NOT internal)
         FROM tickets WHERE id=$1",
    ).bind(ticket).fetch_one(pool).await?;
    assert_eq!(durable, (version, "waiting_staff".into(), 4));
    Ok(())
}
