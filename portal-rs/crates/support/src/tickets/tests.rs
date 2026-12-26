use super::*;
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
type TestResult = std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>;
struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    async fn new() -> std::result::Result<Option<Self>, Box<dyn std::error::Error + Send + Sync>> {
        Self::with_connections(8).await
    }
    async fn with_connections(
        maximum: u32,
    ) -> std::result::Result<Option<Self>, Box<dyn std::error::Error + Send + Sync>> {
        Self::open(maximum, None).await
    }
    async fn open(
        maximum: u32,
        target: Option<i64>,
    ) -> std::result::Result<Option<Self>, Box<dyn std::error::Error + Send + Sync>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("Skipping PostgreSQL support test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = oteryn_db::lazy_pool(&url)?;
        let schema = format!("support_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = format!("SET search_path TO {schema}");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(maximum)
            .after_connect(move |conn, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query(sqlx::AssertSqlSafe(path))
                        .execute(&mut *conn)
                        .await?;
                    sqlx::query("SELECT set_config('application_name', current_schema(), false)")
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        if let Some(target) = target {
            oteryn_db::MIGRATOR.run_to(target, &pool).await?;
        } else {
            oteryn_db::MIGRATOR.run(&pool).await?;
        }
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    async fn account(&self, locale: &str) -> std::result::Result<Uuid, sqlx::Error> {
        let mut conn = self.pool.acquire().await?;
        let account = oteryn_identity::accounts::Accounts::create(
            &mut conn,
            &format!("{}@example.test", Uuid::now_v7()),
            "unused-test-hash",
            locale,
        )
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
        oteryn_identity::accounts::Accounts::mark_verified(&mut conn, account.id).await?;
        Ok(account.id)
    }
    fn tickets(&self, limit: u32) -> oteryn_notify::Result<Tickets> {
        Ok(Tickets {
            pool: self.pool.clone(),
            notifications: Arc::new(Notifications {
                pool: self.pool.clone(),
                accounts: Arc::new(web::NotifyAccounts(self.pool.clone())),
                unsubscribe: oteryn_notify::Unsubscribe::new(
                    vec![7; 32],
                    "https://portal.example.test/unsubscribe".into(),
                )?,
            }),
            enabled: true,
            open_limit: limit,
        })
    }
    async fn finish(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
    async fn cookie(&self, account: Uuid) -> std::result::Result<(String, String), sqlx::Error> {
        let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        let csrf = "a".repeat(64);
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES($1,$2,$3,'test',now()+interval '1 hour',now()+interval '1 day')").bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account).bind(&csrf).execute(&self.pool).await?;
        let cookie = format!("{}={token}", oteryn_web::session::COOKIE_NAME);
        crate::test_staff::browser(&self.pool, account, &cookie).await?;
        Ok((cookie, csrf))
    }
}
async fn staff(pool: &PgPool, id: Uuid) -> Option<CheckContext> {
    Some(CheckContext {
        account: id,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: crate::test_staff::proof(pool, id).await.ok(),
    })
}

#[tokio::test]
async fn postgres_staff_metadata_migration_preserves_verified_history() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open(1, Some(20261202102500 - 1))
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let owner = db.account("en").await?;
    let assignee = db.account("en").await?;
    let ticket: Uuid = sqlx::query_scalar(
        "INSERT INTO tickets(account_id,request_key,category,subject,lock_version)
         VALUES ($1,$2,'account','Ticket with history',4) RETURNING id",
    )
    .bind(owner)
    .bind(Uuid::now_v7())
    .fetch_one(&db.pool)
    .await?;
    for (account, version) in [(owner, 2), (assignee, 4), (owner, 5)] {
        sqlx::query(
            "INSERT INTO audit_log(action,target,before,after,request_id)
             VALUES ('support.ticket_assigned',$1,'null',$2,$3)",
        )
        .bind(ticket.to_string())
        .bind(serde_json::json!({"assigned_to": account, "lock_version": version}))
        .bind(Uuid::now_v7())
        .execute(&db.pool)
        .await?;
    }
    let sanction: Uuid = sqlx::query_scalar(
        "INSERT INTO sanctions(account_id,category,status,public_reason,created_by,effective_at,expires_at)
         VALUES ($1,'warning','active','Existing sanction',$2,now(),now()+interval '1 day') RETURNING id",
    )
    .bind(owner)
    .bind(assignee)
    .fetch_one(&db.pool)
    .await?;
    let mut reports = Vec::new();
    for (reference, expected) in [
        (owner.to_string(), Some(sanction)),
        (assignee.to_string(), None),
        ("Unresolved Player".into(), None),
    ] {
        let report: Uuid = sqlx::query_scalar(
            "INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference,status,public_outcome,lock_version)
             VALUES ($1,$2,'player','conduct',$3,'actioned','Reviewed',2) RETURNING id",
        )
        .bind(assignee)
        .bind(Uuid::now_v7())
        .bind(reference)
        .fetch_one(&db.pool)
        .await?;
        sqlx::query(
            "INSERT INTO audit_log(action,target,before,after,request_id)
             VALUES ('support.report_sanction_linked',$1,'null',$2,$3)",
        )
        .bind(report.to_string())
        .bind(serde_json::json!({"sanction_id": sanction, "lock_version": 2}))
        .bind(Uuid::now_v7())
        .execute(&db.pool)
        .await?;
        reports.push((report, expected));
    }
    oteryn_db::migrate(&db.pool).await?;
    let row: (Option<Uuid>, i64) =
        sqlx::query_as("SELECT assigned_to,lock_version FROM tickets WHERE id=$1")
            .bind(ticket)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(row, (Some(assignee), 4));
    for (report, expected) in reports {
        let row: (Option<Uuid>, i64, Option<Uuid>) =
            sqlx::query_as("SELECT sanction_id,lock_version,verified_target_account_id FROM player_reports WHERE id=$1")
                .bind(report)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(row, (expected, 2, expected.map(|_| owner)));
    }
    let historical_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log
         WHERE action IN ('support.ticket_assigned','support.report_sanction_linked')",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(historical_events, 6);
    db.finish().await
}

#[tokio::test]
async fn postgres_creation_idempotency_limit_and_validation() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account("en").await?;
    let t = db.tickets(1)?;
    let key = Uuid::now_v7();
    for (category, subject, body) in [
        ("unknown", "subject", "body"),
        ("account", " ", "body"),
        ("account", "subject", ""),
    ] {
        assert!(matches!(
            t.create(account, Uuid::now_v7(), category, subject, body)
                .await,
            Err(Error::Invalid)
        ));
    }
    assert!(matches!(
        t.create(account, Uuid::nil(), "other", "subject", "body")
            .await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        t.create(account, Uuid::now_v7(), "other", &"x".repeat(161), "body")
            .await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        t.create(
            account,
            Uuid::now_v7(),
            "other",
            "subject",
            &"x".repeat(8001)
        )
        .await,
        Err(Error::Invalid)
    ));
    let ticket = t
        .create(account, key, "technical", " Subject ", " Body ")
        .await?;
    assert_eq!(ticket.subject, "Subject");
    assert_eq!(ticket.lock_version, 1);
    assert!(matches!(
        t.create(account, key, "technical", "different", "different")
            .await,
        Err(Error::RequestKeyConflict)
    ));
    assert!(matches!(
        t.create(account, Uuid::now_v7(), "other", "subject", "body")
            .await,
        Err(Error::Conflict)
    ));
    let (_, messages) = t.show(account, false, ticket.id).await?;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].body, "Body");
    let mut off = t.clone();
    off.enabled = false;
    assert!(matches!(
        off.create(account, key, "other", "subject", "body").await,
        Err(Error::Denied)
    ));
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        t.create(account, key, "other", "subject", "body").await,
        Err(Error::Denied)
    ));
    db.finish().await
}
#[tokio::test]
async fn postgres_concurrent_creation_and_reopen_share_limit() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account("en").await?;
    let t = db.tickets(1)?;
    let (a, b) = tokio::join!(
        t.create(account, Uuid::now_v7(), "other", "A", "body"),
        t.create(account, Uuid::now_v7(), "other", "B", "body")
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let ticket = a.or(b)?;
    let closed = t
        .change(account, None, ticket.id, 1, Change::Status("closed"))
        .await?;
    let (a, b) = tokio::join!(
        t.create(account, Uuid::now_v7(), "other", "C", "body"),
        t.change(
            account,
            None,
            ticket.id,
            closed.lock_version,
            Change::Status("open")
        )
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM tickets WHERE account_id=$1 AND status NOT IN ('resolved','closed')",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(count, 1);
    db.finish().await
}
#[tokio::test]
async fn postgres_replies_status_ownership_and_internal_privacy() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let owner = db.account("pl").await?;
    let actor = db.account("en").await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(actor).execute(&db.pool).await?;
    let t = db.tickets(10)?;
    let ticket = t
        .create(owner, Uuid::now_v7(), "account", "Help", "body")
        .await?;
    assert!(matches!(
        t.show(actor, false, ticket.id).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        t.change(actor, None, ticket.id, 1, Change::Status("closed"))
            .await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        t.change(owner, None, ticket.id, 1, Change::Status("unknown"))
            .await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        t.change(
            owner,
            None,
            ticket.id,
            1,
            Change::Reply {
                body: " ",
                internal: false
            }
        )
        .await,
        Err(Error::Invalid)
    ));
    let note = t
        .change(
            actor,
            staff(&db.pool, actor).await,
            ticket.id,
            1,
            Change::Reply {
                body: "private",
                internal: true,
            },
        )
        .await?;
    assert_eq!(note.status, "open");
    assert_eq!(t.show(owner, false, ticket.id).await?.1.len(), 1);
    assert_eq!(t.show(actor, true, ticket.id).await?.1.len(), 2);
    let reply = t
        .change(
            actor,
            staff(&db.pool, actor).await,
            ticket.id,
            2,
            Change::Reply {
                body: "public",
                internal: false,
            },
        )
        .await?;
    assert_eq!(reply.status, "waiting_user");
    assert!(reply.unread_reply);
    assert!(matches!(
        t.change(
            owner,
            None,
            ticket.id,
            2,
            Change::Reply {
                body: "stale",
                internal: false
            }
        )
        .await,
        Err(Error::Conflict)
    ));
    t.show(owner, false, ticket.id).await?;
    assert!(!t.list(owner, false, 0).await?[0].unread_reply);
    let reply = t
        .change(
            owner,
            None,
            ticket.id,
            3,
            Change::Reply {
                body: "answer",
                internal: false,
            },
        )
        .await?;
    assert_eq!(reply.status, "waiting_staff");
    assert!(matches!(
        t.change(
            owner,
            None,
            ticket.id,
            4,
            Change::Reply {
                body: "repeat",
                internal: false
            }
        )
        .await,
        Err(Error::Conflict)
    ));
    t.change(
        actor,
        staff(&db.pool, actor).await,
        ticket.id,
        4,
        Change::Status("resolved"),
    )
    .await?;
    assert!(matches!(
        t.change(
            actor,
            staff(&db.pool, actor).await,
            ticket.id,
            5,
            Change::Reply {
                body: "late",
                internal: false
            }
        )
        .await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        t.change(owner, None, ticket.id, 5, Change::Status("open"))
            .await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        t.change_direct(
            owner,
            None,
            (ticket.id, 4),
            Change::Reply {
                body: "composed before resolution",
                internal: false
            },
            (None, None)
        )
        .await,
        Err(Error::StateConflict)
    ));
    assert_eq!(t.show(owner, false, ticket.id).await?.1.len(), 3);
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(audits, 3);
    let notices: Vec<String> =
        sqlx::query_scalar("SELECT body FROM notifications ORDER BY created_at,id")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(notices.len(), 2);
    assert!(notices[0].contains("Pomoc odpowiedziała"));
    assert!(!notices.iter().any(|s| s.contains("private")));
    db.finish().await
}
#[tokio::test]
async fn postgres_notification_failure_rolls_back_and_preferences_apply() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let owner = db.account("en").await?;
    let actor = db.account("en").await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(actor).execute(&db.pool).await?;
    let t = db.tickets(10)?;
    let ticket = t
        .create(owner, Uuid::now_v7(), "payment", "Help", "body")
        .await?;
    sqlx::query("ALTER TABLE notifications ADD CONSTRAINT refuse_test_notification CHECK (false)")
        .execute(&db.pool)
        .await?;
    let reply = t
        .change(
            actor,
            staff(&db.pool, actor).await,
            ticket.id,
            1,
            Change::Reply {
                body: "answer",
                internal: false,
            },
        )
        .await;
    assert!(matches!(reply, Err(Error::Notification)), "{reply:?}");
    assert_eq!(t.list(owner, false, 0).await?[0].lock_version, 1);
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(audits, 0);
    sqlx::query("ALTER TABLE notifications DROP CONSTRAINT refuse_test_notification")
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled) VALUES($1,'support',true,false)").bind(owner).execute(&db.pool).await?;
    t.change(
        actor,
        staff(&db.pool, actor).await,
        ticket.id,
        1,
        Change::Status("waiting_user"),
    )
    .await?;
    let emails: i64 = sqlx::query_scalar("SELECT count(*) FROM email_outbox")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(emails, 1);
    let notices: i64 = sqlx::query_scalar("SELECT count(*) FROM notifications")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(notices, 0);
    db.finish().await
}
#[tokio::test]
async fn postgres_retention_only_removes_old_terminal_tickets() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    use oteryn_db::outbox::Cleanup;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let owner = db.account("en").await?;
    let t = db.tickets(10)?;
    let old = t
        .create(owner, Uuid::now_v7(), "other", "old", "body")
        .await?;
    let live = t
        .create(owner, Uuid::now_v7(), "other", "live", "body")
        .await?;
    t.change(owner, None, old.id, 1, Change::Status("closed"))
        .await?;
    sqlx::query("UPDATE tickets SET closed_at=now()-interval '181 days' WHERE id=$1")
        .bind(old.id)
        .execute(&db.pool)
        .await?;
    assert!(t.show(owner, false, old.id).await.is_ok());
    Retention {
        pool: db.pool.clone(),
    }
    .clean()
    .await
    .map_err(std::io::Error::other)?;
    assert!(matches!(
        t.show(owner, false, old.id).await,
        Err(Error::NotFound)
    ));
    assert!(t.show(owner, false, live.id).await.is_ok());
    let messages: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ticket_messages WHERE ticket_id=$1")
            .bind(old.id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(messages, 0);
    db.finish().await
}
#[tokio::test]
async fn postgres_bug_ticket_submission_and_replay() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("test database required")?;
    let owner = db.account("pl").await?;
    let (cookie, csrf) = db.cookie(owner).await?;
    let app = router(db.tickets(1)?, "http://localhost:3000");
    let key = Uuid::now_v7();
    let submit = |actual: &str| -> std::result::Result<_, axum::http::Error> {
        Request::post("/pl/support/tickets").header("cookie",&cookie)
        .header("origin","http://localhost:3000").header("content-type","application/x-www-form-urlencoded")
        .extension(ConnectInfo(std::net::SocketAddr::from(([127,0,0,1],3210))))
        .body(Body::from(format!("_csrf={csrf}&request_key={key}&category=technical&subject=Okno&steps=Otwieram&expected=Widok&actual={actual}")))
    };
    assert_eq!(
        app.clone().oneshot(submit("")?).await?.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    for _ in 0..2 {
        assert_eq!(
            app.clone().oneshot(submit("Pusto")?).await?.status(),
            StatusCode::FOUND
        );
    }
    let messages: Vec<String> = sqlx::query_scalar("SELECT m.body FROM tickets t JOIN ticket_messages m ON m.ticket_id=t.id WHERE t.account_id=$1 AND t.category='technical' AND t.request_key=$2")
        .bind(owner).bind(key).fetch_all(&db.pool).await?;
    assert_eq!(messages.len(), 1);
    for value in ["Otwieram", "Widok", "Pusto"] {
        assert!(messages[0].contains(value));
    }
    db.finish().await
}

#[tokio::test]
async fn postgres_player_routes_session_csrf_bad_input_and_success() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let owner = db.account("en").await?;
    let t = db.tickets(1)?;
    let app = router(t.clone(), "http://localhost:3000");
    let (cookie, csrf) = db.cookie(owner).await?;
    let response = app
        .clone()
        .oneshot(Request::get("/en/support/tickets").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app
        .clone()
        .oneshot(
            Request::get("/pl/support/tickets/create")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    let bug_page = app
        .clone()
        .oneshot(
            Request::get("/pl/support/tickets/create?entry=bug")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(bug_page.status(), StatusCode::OK);
    let bug_html = String::from_utf8(to_bytes(bug_page.into_body(), 65536).await?.to_vec())?;
    assert!(bug_html.contains(r#"value="technical" selected"#));
    for name in ["steps", "expected", "actual"] {
        assert!(bug_html.contains(&format!("name=\"{name}\"")));
    }
    assert!(html.contains("Utwórz zgłoszenie"));
    assert!(html.contains("name=\"_csrf\""));
    for (body, status) in [
        ("body=x".to_owned(), StatusCode::FORBIDDEN),
        (
            format!(
                "_csrf={csrf}&request_key={}&category=unknown&subject=x&body=x",
                Uuid::now_v7()
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            format!(
                "_csrf={csrf}&request_key={}&category=other&subject=x&body=x",
                Uuid::now_v7()
            ),
            StatusCode::FOUND,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post("/en/support/tickets")
                    .header("cookie", &cookie)
                    .header("origin", "http://localhost:3000")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .extension(ConnectInfo(
                        "127.0.0.1:3210".parse::<std::net::SocketAddr>()?,
                    ))
                    .body(Body::from(body))?,
            )
            .await?;
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
    let draft_key = Uuid::now_v7();
    let long_draft = "界".repeat(6000);
    let encoded = "%E7%95%8C".repeat(6000);
    let response=app.clone().oneshot(Request::post("/en/support/tickets").header("cookie",&cookie).header("content-type","application/x-www-form-urlencoded").extension(ConnectInfo("127.0.0.1:3210".parse::<std::net::SocketAddr>()?)).body(Body::from(format!("_csrf={csrf}&request_key={draft_key}&category=account&subject=Saved+draft&body=Preserved+message+{encoded}")))?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let response = app
        .clone()
        .oneshot(
            Request::get("/en/support/tickets/create")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Saved draft"));
    assert!(html.contains("Preserved message"));
    assert!(html.contains(&long_draft));
    assert!(html.contains(&draft_key.to_string()));
    assert!(html.contains("role=\"alert\""));
    let ticket = t.list(owner, false, 0).await?.remove(0);
    let response = app
        .clone()
        .oneshot(
            Request::get(format!("/en/support/tickets/{}", ticket.id))
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let response = app
        .oneshot(
            Request::put(format!("/en/support/tickets/{}/status", ticket.id))
                .header("cookie", &cookie)
                .header("origin", "http://localhost:3000")
                .header("content-type", "application/x-www-form-urlencoded")
                .extension(ConnectInfo(
                    "127.0.0.1:3210".parse::<std::net::SocketAddr>()?,
                ))
                .body(Body::from(format!(
                    "_csrf={csrf}&lock_version=1&status=closed"
                )))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[axum::http::header::LOCATION],
        format!("/en/support/tickets/{}", ticket.id),
    );
    assert_eq!(t.list(owner, false, 0).await?[0].status, "closed");
    db.finish().await
}

#[tokio::test]
async fn postgres_player_reply_conflicts_render_localized_recovery() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let tickets = db.tickets(10)?;
    let player_origin = "http://localhost:3000";
    let staff_host = "staff.test";
    let staff_origin = "https://staff.test";
    let staff_account = db.account("en").await?;
    let assigned = sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='support'",
    )
    .bind(staff_account)
    .execute(&db.pool)
    .await?;
    assert_eq!(assigned.rows_affected(), 1);
    let (staff_cookie, staff_csrf) = db.cookie(staff_account).await?;
    let identity = oteryn_admin::web::PortalIdentity::configured_from(db.pool.clone(), &|key| {
        (key == "OTERYN_MFA_KEY").then(|| Uuid::now_v7().simple().to_string().repeat(2))
    });
    let app = router(tickets.clone(), player_origin)
        .merge(staff_router(
            tickets.clone(),
            oteryn_admin::web::PanelConfig {
                admin_panel: true,
                host: staff_host.into(),
            },
            identity.clone(),
            identity,
        ))
        .layer(axum::middleware::from_fn_with_state(
            oteryn_web::chrome::Shell {
                registry: oteryn_ui::Registry::default(),
                sessions: oteryn_web::session::SessionLayer::new(db.pool.clone()),
            },
            oteryn_web::chrome::middleware,
        ));
    let off = router(
        Tickets {
            enabled: false,
            ..tickets.clone()
        },
        player_origin,
    );
    let outsider = db.account("en").await?;
    let (outsider_cookie, outsider_csrf) = db.cookie(outsider).await?;
    let peer = ConnectInfo("127.0.0.1:3210".parse::<std::net::SocketAddr>()?);
    for (language, other, heading, stale_description, label, state_description) in [
        (
            "en",
            "pl",
            "Update conflict",
            "This form is out of date.",
            "Open the latest form",
            "This action is unavailable in the ticket’s current state.",
        ),
        (
            "pl",
            "en",
            "Konflikt zmian",
            "Ten formularz jest nieaktualny.",
            "Otwórz aktualny formularz",
            "Ta akcja jest niedostępna w bieżącym stanie zgłoszenia.",
        ),
    ] {
        let owner = db.account(language).await?;
        let (cookie, csrf) = db.cookie(owner).await?;
        let ticket = tickets
            .create(owner, Uuid::now_v7(), "other", "Help", "Original message")
            .await?;
        // Advance the version while keeping the reply action available.
        let closed = tickets
            .change(
                owner,
                None,
                ticket.id,
                ticket.lock_version,
                Change::Status("closed"),
            )
            .await?;
        let current = tickets
            .change(
                owner,
                None,
                ticket.id,
                closed.lock_version,
                Change::Status("open"),
            )
            .await?;
        let path = format!("/{language}/support/tickets/{}", ticket.id);
        let staff_path = format!("/{language}/admin/support/tickets/{}", ticket.id);
        let reply = |cookie: &str, csrf: &str, version, body| {
            Request::post(format!("{path}/reply"))
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, player_origin)
                .header(header::ACCEPT, "text/html;q=1, application/json;q=0.1")
                .header(header::ACCEPT_LANGUAGE, other)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .extension(peer)
                .body(Body::from(format!(
                    "_csrf={csrf}&lock_version={version}&body={body}"
                )))
        };
        let staff_reply = |csrf: &str, version, body| {
            Request::post(format!("{staff_path}/reply"))
                .header(header::HOST, staff_host)
                .header(header::COOKIE, &staff_cookie)
                .header(header::ORIGIN, staff_origin)
                .header(header::ACCEPT, "text/html;q=1, application/json;q=0.1")
                .header(header::ACCEPT_LANGUAGE, other)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .extension(peer)
                .body(Body::from(format!(
                    "_csrf={csrf}&lock_version={version}&body={body}&reason=Reviewed"
                )))
        };
        for request in [
            reply(&cookie, &csrf, current.lock_version, "Disabled")?,
            staff_reply(&staff_csrf, current.lock_version, "Disabled")?,
        ] {
            assert_eq!(
                off.clone().oneshot(request).await?.status(),
                StatusCode::NOT_FOUND
            );
        }
        for request in [
            reply(&cookie, "invalid", current.lock_version, "No CSRF")?,
            staff_reply("invalid", current.lock_version, "No CSRF")?,
        ] {
            assert_eq!(
                app.clone().oneshot(request).await?.status(),
                StatusCode::FORBIDDEN
            );
        }
        for request in [
            reply(&cookie, &csrf, current.lock_version, "")?,
            staff_reply(&staff_csrf, current.lock_version, "")?,
        ] {
            assert_eq!(
                app.clone().oneshot(request).await?.status(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
        let response = app
            .clone()
            .oneshot(reply(
                &outsider_cookie,
                &outsider_csrf,
                ticket.lock_version,
                "Unauthorized",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(!html.contains(&format!("href=\"{path}\"")));

        for (request, recovery, host, session) in [
            (
                reply(&cookie, &csrf, ticket.lock_version, "Stale")?,
                &path,
                "localhost:3000",
                &cookie,
            ),
            (
                staff_reply(&staff_csrf, ticket.lock_version, "Stale")?,
                &staff_path,
                staff_host,
                &staff_cookie,
            ),
        ] {
            let response = app.clone().oneshot(request).await?;
            assert_eq!(response.status(), StatusCode::CONFLICT, "{recovery}");
            assert_eq!(
                response.headers().get(header::CONTENT_LANGUAGE),
                Some(&header::HeaderValue::from_static(language)),
                "{recovery}"
            );
            assert_eq!(
                response
                    .headers()
                    .get_all(header::CONTENT_LANGUAGE)
                    .iter()
                    .count(),
                1
            );
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "text/html; charset=utf-8"
            );
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            assert!(html.contains(&format!("<html lang=\"{language}\"")));
            assert!(
                html.contains(&format!("<h1>{heading}</h1>")),
                "missing {language} ticket conflict heading at {recovery}"
            );
            assert!(
                html.contains(&format!("href=\"{recovery}\">{label}</a>")),
                "missing named {language} recovery link"
            );
            assert!(
                html.contains(&format!("<p>{stale_description}</p>")),
                "missing {language} stale-form explanation"
            );

            let response = app
                .clone()
                .oneshot(
                    Request::get(recovery)
                        .header(header::HOST, host)
                        .header(header::COOKIE, session)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            assert!(html.contains(&format!(
                "name=\"lock_version\" value=\"{}\"",
                current.lock_version
            )));
        }

        let response = app
            .clone()
            .oneshot(reply(&cookie, &csrf, current.lock_version, "Recovered")?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()["location"], path);
        let response = app
            .clone()
            .oneshot(reply(&cookie, &csrf, current.lock_version + 1, "Blocked")?)
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.headers()[header::CONTENT_LANGUAGE], language);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(&format!("<h1>{heading}</h1>")));
        assert!(
            html.contains(&format!("<p>{state_description}</p>")),
            "missing {language} ticket-state explanation"
        );
        assert!(!html.contains(stale_description));
        assert!(!html.contains(label));
        assert!(!html.contains(&format!("href=\"{path}\"")));

        let staff_retry = || staff_reply(&staff_csrf, current.lock_version + 1, "Staff reply");
        let reply_saved = app.clone().oneshot(staff_retry()?).await?;
        assert_eq!(reply_saved.status(), StatusCode::FOUND);
        assert_eq!(reply_saved.headers()[header::LOCATION], staff_path);
        let replay = app.clone().oneshot(staff_retry()?).await?;
        assert_eq!(replay.status(), StatusCode::CONFLICT);
        assert_eq!(replay.headers()[header::CONTENT_LANGUAGE], language);

        let (saved, messages) = tickets.show(owner, false, ticket.id).await?;
        assert_eq!(saved.lock_version, current.lock_version + 2);
        assert_eq!(
            messages
                .iter()
                .map(|message| message.body.as_str())
                .collect::<Vec<_>>(),
            ["Original message", "Recovered", "Staff reply"]
        );
    }
    db.finish().await
}

#[test]
fn ticket_navigation_follows_support_flag() {
    let enabled = std::env::var("OTERYN_SUPPORT_TICKETS").as_deref() == Ok("true");
    let mut registry = oteryn_ui::Registry::default();
    crate::navigation::register(&mut registry);
    for language in ["en", "pl"] {
        let account = oteryn_ui::Account::SignedIn {
            csrf: String::new(),
            passkeys_eligible: false,
        };
        let chrome = registry.chrome(language, &format!("/{language}/account"), account);
        assert_eq!(
            chrome.link("tickets").map(|link| link.url.clone()),
            enabled.then(|| format!("/{language}/support/tickets"))
        );
        assert!(chrome.link("sanctions").is_some());
    }
}

#[test]
fn all_user_text_is_localized_and_html_is_escaped() -> TestResult {
    for language in ["pl", "en"] {
        for key in CATEGORIES.iter().chain(STATUSES).copied().chain([
            "notification-reply",
            "notification-status",
            "error",
        ]) {
            assert!(!text::text(language, key).is_empty());
        }
        let html = web::test_render(language)?;
        assert!(!html.contains("<script>"));
        assert!(html.contains("width=device-width"));
        assert!(html.contains("op-input"));
    }
    Ok(())
}

#[derive(Clone)]
struct StaffAdapter {
    mfa: bool,
    state: oteryn_admin::rbac::AccountState,
}
impl oteryn_admin::web::StaffSession for StaffAdapter {
    async fn resolve(
        &self,
        session: &oteryn_web::session::BrowserSession,
    ) -> Option<oteryn_admin::web::StaffIdentity> {
        session
            .account_id()
            .await
            .map(|account| oteryn_admin::web::StaffIdentity {
                account,
                mfa_satisfied: self.mfa,
            })
    }
}
impl oteryn_admin::rbac::AccountStateReader for StaffAdapter {
    // Synthetic session authority for this fixture; production denies missing proofs.
    async fn authenticated_in(
        &self,
        connection: &mut sqlx::PgConnection,
        context: oteryn_admin::rbac::CheckContext,
    ) -> std::result::Result<bool, oteryn_admin::rbac::AccountStateUnavailable> {
        if let Some(proof) = context.session_proof {
            oteryn_admin::rbac::durable_session_in(connection, context.account, proof).await
        } else {
            Ok(!context.require_staff_mfa || context.mfa_verified)
        }
    }

    async fn state(
        &self,
        _: Uuid,
    ) -> std::result::Result<
        oteryn_admin::rbac::AccountState,
        oteryn_admin::rbac::AccountStateUnavailable,
    > {
        Ok(self.state)
    }
}
#[tokio::test]
async fn postgres_staff_routes_require_host_mfa_permission_and_csrf() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let owner = db.account("en").await?;
    let actor = db.account("en").await?;
    let t = db.tickets(10)?;
    let ticket = t
        .create(owner, Uuid::now_v7(), "other", "Help", "body")
        .await?;
    let (cookie, csrf) = db.cookie(actor).await?;
    let routes = |mfa, state| {
        let adapter = StaffAdapter { mfa, state };
        staff_router(
            t.clone(),
            oteryn_admin::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            adapter.clone(),
            adapter,
        )
    };
    let path = format!("/en/admin/support/tickets/{}", ticket.id);
    for (mfa, state, host, expected) in [
        (
            true,
            oteryn_admin::rbac::AccountState::Active,
            "wrong.test",
            StatusCode::NOT_FOUND,
        ),
        (
            false,
            oteryn_admin::rbac::AccountState::Active,
            "staff.test",
            StatusCode::FORBIDDEN,
        ),
        (
            true,
            oteryn_admin::rbac::AccountState::Unknown,
            "staff.test",
            StatusCode::FORBIDDEN,
        ),
        (
            true,
            oteryn_admin::rbac::AccountState::Active,
            "staff.test",
            StatusCode::FORBIDDEN,
        ),
    ] {
        let response = routes(mfa, state)
            .oneshot(
                Request::get(&path)
                    .header("host", host)
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), expected);
    }
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(actor).execute(&db.pool).await?;
    let app = routes(true, oteryn_admin::rbac::AccountState::Active);
    let response = app
        .clone()
        .oneshot(
            Request::get(&path)
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    for (body, expected) in [
        (
            "body=answer&lock_version=1&reason=Reviewed".into(),
            StatusCode::FORBIDDEN,
        ),
        (
            format!("_csrf={csrf}&body=answer&lock_version=0&reason=Reviewed"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            format!("_csrf={csrf}&body=answer&lock_version=1"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            format!("_csrf={csrf}&body=answer&lock_version=1&reason=Reviewed"),
            StatusCode::FOUND,
        ),
        (
            format!("_csrf={csrf}&body=private+note&internal=1&lock_version=2&reason=Reviewed"),
            StatusCode::FOUND,
        ),
        (
            format!("_csrf={csrf}&body=stale&lock_version=1&reason=Reviewed"),
            StatusCode::CONFLICT,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post(format!("{path}/reply"))
                    .header("host", "staff.test")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .extension(ConnectInfo(
                        "127.0.0.1:3210".parse::<std::net::SocketAddr>()?,
                    ))
                    .body(Body::from(body))?,
            )
            .await?;
        assert_eq!(response.status(), expected);
        let conflict = response
            .extensions()
            .get::<oteryn_web::chrome::TicketConflict>();
        if expected == StatusCode::CONFLICT {
            assert!(matches!(
                conflict,
                Some(oteryn_web::chrome::TicketConflict::StaleVersion { recovery_path })
                    if recovery_path == &path
            ));
        } else {
            assert!(conflict.is_none());
        }
    }
    assert_eq!(t.list(owner, false, 0).await?[0].status, "waiting_user");
    let row: Vec<(String, bool, String)> = sqlx::query_as(
        "SELECT a.action,m.internal,m.body FROM audit_log a JOIN ticket_messages m
           ON m.id::text=a.after->>'message_id' AND m.ticket_id::text=a.target
         WHERE a.target=$1 ORDER BY a.id",
    )
    .bind(ticket.id.to_string())
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(
        row,
        [
            ("support.ticket_replied".into(), false, "answer".into()),
            (
                "support.ticket_internal_note_added".into(),
                true,
                "private note".into()
            ),
        ]
    );
    db.finish().await
}

#[tokio::test]
async fn postgres_message_pages_and_payload_binding() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account("en").await?;
    let service = db.tickets(10)?;
    let key = Uuid::now_v7();
    let ticket = service
        .create(account, key, "technical", " Subject ", " Body ")
        .await?;
    assert_eq!(
        service
            .create(account, key, "technical", "Subject", "Body")
            .await?
            .id,
        ticket.id
    );
    sqlx::query("INSERT INTO ticket_messages(ticket_id,author_account_id,author_kind,internal,body) SELECT $1,$2,'user',false,'Message '||n FROM generate_series(1,105) n").bind(ticket.id).bind(account).execute(&db.pool).await?;
    let mut after = None;
    let mut seen = std::collections::BTreeSet::new();
    loop {
        let (_, messages) = service.show_page(account, false, ticket.id, after).await?;
        assert!(messages.len() <= 50);
        if messages.is_empty() {
            break;
        }
        for message in &messages {
            assert!(seen.insert(message.id));
        }
        after = messages.last().map(|m| m.id);
    }
    assert_eq!(seen.len(), 106);
    for (category, subject, body) in [
        ("other", "Subject", "Body"),
        ("technical", "Changed", "Body"),
        ("technical", "Subject", "Changed"),
    ] {
        assert!(matches!(
            service.create(account, key, category, subject, body).await,
            Err(Error::RequestKeyConflict)
        ));
    }

    db.finish().await
}

#[tokio::test]
async fn postgres_ticket_status_with_exhausted_pool() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account("en").await?;
    let tickets = db.tickets(4)?;
    let ticket = tickets
        .create(account, Uuid::now_v7(), "other", "subject", "body")
        .await?;
    // Leave precisely one connection for the mutation's transaction.
    let mut held = Vec::new();
    for _ in 0..7 {
        held.push(db.pool.acquire().await?);
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tickets.change(
            account,
            None,
            ticket.id,
            ticket.lock_version,
            Change::Status("closed"),
        ),
    )
    .await??;
    drop(held);
    db.finish().await?;
    eprintln!(
        "postgres_ticket_status_with_exhausted_pool duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_notification_transaction_with_exhausted_pool() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(db) = Database::with_connections(1).await? else {
        return Ok(());
    };
    let account = db.account("en").await?;
    let tickets = db.tickets(4)?;
    let mut tx = db.pool.begin().await?;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tickets
            .notifications
            .enqueue(
                &mut tx,
                account,
                &oteryn_notify::EmailTemplate::PasswordChanged,
            )
            .await?;
        tickets
            .notifications
            .preferences(&mut tx, account, oteryn_notify::Category::News, true, true)
            .await?;
        let token = tickets.notifications.unsubscribe.token(
            account,
            oteryn_notify::Category::News,
            time::OffsetDateTime::now_utc().unix_timestamp() + 60,
        )?;
        tickets.notifications.unsubscribe(&mut tx, &token).await?;
        oteryn_notify::Result::Ok(())
    })
    .await??;
    tx.commit().await?;
    db.finish().await?;
    eprintln!(
        "postgres_notification_transaction_with_exhausted_pool duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_localized_staff_reply_commits_for_suspended_owner() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let owner = db.account("pl").await?;
    let actor = db.account("en").await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='support'",
    )
    .bind(actor)
    .execute(&db.pool)
    .await?;
    let tickets = db.tickets(10)?;
    let ticket = tickets
        .create(owner, Uuid::now_v7(), "other", "Help", "body")
        .await?;
    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled) VALUES($1,'support',true,true)")
        .bind(owner)
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(owner)
        .execute(&db.pool)
        .await?;
    let (cookie, csrf) = db.cookie(actor).await?;
    let adapter = StaffAdapter {
        mfa: true,
        state: oteryn_admin::rbac::AccountState::Active,
    };
    let app = staff_router(
        tickets.clone(),
        oteryn_admin::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        adapter.clone(),
        adapter,
    );
    let response = app
        .oneshot(
            Request::post(format!("/en/admin/support/tickets/{}/reply", ticket.id))
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .extension(ConnectInfo(
                    "127.0.0.1:3210".parse::<std::net::SocketAddr>()?,
                ))
                .body(Body::from(format!(
                    "_csrf={csrf}&lock_version=1&reason=Reviewed+ticket&body=Answer&internal=false"
                )))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers()[axum::http::header::LOCATION],
        format!("/en/admin/support/tickets/{}", ticket.id)
    );
    let (updated, messages) = tickets.show(actor, true, ticket.id).await?;
    assert_eq!(updated.status, "waiting_user");
    assert_eq!(updated.lock_version, 2);
    assert!(updated.unread_reply);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].body, "Answer");
    let notice: String = sqlx::query_scalar(
        "SELECT body FROM notifications WHERE account_id=$1 AND category='support'",
    )
    .bind(owner)
    .fetch_one(&db.pool)
    .await?;
    assert!(notice.contains("Pomoc odpowiedziała"));
    let (emails, audits): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM email_outbox WHERE account_id=$1),
                (SELECT count(*) FROM audit_log WHERE action='support.ticket_replied' AND target=$2)",
    )
    .bind(owner)
    .bind(ticket.id.to_string())
    .fetch_one(&db.pool)
    .await?;
    assert_eq!((emails, audits), (1, 1));
    db.finish().await
}

async fn staff_waiting_mutation_rechecks_authority(
    name: &str,
    method: &str,
    action: &str,
    revocation_kind: &str,
) -> TestResult {
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let owner = db.account("en").await?;
    let actor = db.account("en").await?;
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES ('support_agent') RETURNING id")
            .fetch_one(&db.pool)
            .await?;
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES ($1,'admin.access'),($1,'support.tickets.manage')").bind(role).execute(&db.pool).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(actor)
        .bind(role)
        .execute(&db.pool)
        .await?;
    let tickets = db.tickets(10)?;
    let ticket = tickets
        .create(owner, Uuid::now_v7(), "other", "Help", "body")
        .await?;
    let (cookie, csrf) = db.cookie(actor).await?;
    let adapter = StaffAdapter {
        mfa: true,
        state: oteryn_admin::rbac::AccountState::Active,
    };
    let app = staff_router(
        tickets,
        oteryn_admin::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        adapter.clone(),
        adapter,
    );
    let mut owner_lock = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(owner)
        .fetch_one(&mut *owner_lock)
        .await?;
    let (surface, fields) = match action {
        "reply" => ("reply", "body=answer&internal=false"),
        "note" => ("reply", "body=private&internal=true"),
        _ => ("status", "status=closed"),
    };
    let request = Request::builder()
        .method(method)
        .uri(format!("/en/admin/support/tickets/{}/{surface}", ticket.id))
        .header("host", "staff.test")
        .header("cookie", cookie)
        .header("content-type", "application/x-www-form-urlencoded")
        .extension(ConnectInfo(
            "127.0.0.1:3210".parse::<std::net::SocketAddr>()?,
        ))
        .body(Body::from(format!(
            "_csrf={csrf}&lock_version=1&reason=Reviewed+ticket&{fields}"
        )))?;
    let pending = tokio::spawn(async move { app.oneshot(request).await });
    // Observe the request waiting at the owner's account lock, after its
    // shared guard and pre-lock actor read have completed.
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE application_name=$1 AND wait_event_type='Lock' AND query='SELECT id FROM accounts WHERE id=ANY($1) ORDER BY id FOR UPDATE')").bind(&db.schema).fetch_one(&db.pool).await?;
            if waiting { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok::<(), sqlx::Error>(())
    }).await??;
    let mut revocation = db.pool.begin().await?;
    oteryn_admin::rbac::lock_mutation(&mut revocation).await?;
    if revocation_kind == "suspend" {
        sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
            .bind(actor)
            .execute(&mut *revocation)
            .await?;
    } else if revocation_kind == "role" {
        sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
            .bind(actor)
            .execute(&mut *revocation)
            .await?;
    }
    if matches!(revocation_kind, "admin.access" | "support.tickets.manage") {
        sqlx::query("DELETE FROM role_permissions WHERE role_id=$1 AND permission=$2")
            .bind(role)
            .bind(revocation_kind)
            .execute(&mut *revocation)
            .await?;
    }
    revocation.commit().await?;
    owner_lock.commit().await?;
    let response = tokio::time::timeout(std::time::Duration::from_secs(3), pending).await??;
    let response = match response {
        Ok(response) => response,
        Err(error) => match error {},
    };
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{name}");
    let unchanged: (String, i64, bool) =
        sqlx::query_as("SELECT status,lock_version,unread_reply FROM tickets WHERE id=$1")
            .bind(ticket.id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(unchanged, ("open".into(), 1, false));
    let messages: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ticket_messages WHERE ticket_id=$1")
            .bind(ticket.id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(messages, 1);
    for table in ["audit_log", "notifications", "email_outbox", "outbox"] {
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(count, 0, "{name}: {table}");
    }
    db.finish().await?;
    eprintln!("{name} duration={:?}", started.elapsed());
    Ok(())
}
macro_rules! waiting_staff_test {
    ($name:ident, $method:literal, $action:literal, $revocation:literal) => {
        #[tokio::test]
        async fn $name() -> TestResult {
            let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
            staff_waiting_mutation_rechecks_authority(
                stringify!($name),
                $method,
                $action,
                $revocation,
            )
            .await
        }
    };
}
waiting_staff_test!(postgres_staff_reply_rechecks_role, "POST", "reply", "role");
waiting_staff_test!(postgres_staff_note_rechecks_role, "POST", "note", "role");
waiting_staff_test!(
    postgres_staff_post_status_rechecks_role,
    "POST",
    "status",
    "role"
);
waiting_staff_test!(
    postgres_staff_put_status_rechecks_role,
    "PUT",
    "status",
    "role"
);
waiting_staff_test!(
    postgres_staff_reply_rechecks_disablement,
    "POST",
    "reply",
    "suspend"
);
waiting_staff_test!(
    postgres_staff_note_rechecks_disablement,
    "POST",
    "note",
    "suspend"
);
waiting_staff_test!(
    postgres_staff_post_status_rechecks_disablement,
    "POST",
    "status",
    "suspend"
);
waiting_staff_test!(
    postgres_staff_put_status_rechecks_disablement,
    "PUT",
    "status",
    "suspend"
);

waiting_staff_test!(
    postgres_staff_reply_rechecks_admin_access,
    "POST",
    "reply",
    "admin.access"
);
waiting_staff_test!(
    postgres_staff_reply_rechecks_ticket_permission,
    "POST",
    "reply",
    "support.tickets.manage"
);

#[tokio::test]
async fn postgres_pagination_ticket_boundary() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let account = db.account("en").await?;
    sqlx::query("INSERT INTO tickets(account_id,request_key,category,subject,last_message_at) SELECT $1,uuidv7(),'technical','Boundary ticket '||n,now()-n*interval '1 second' FROM generate_series(1,200021) n").bind(account).execute(&db.pool).await?;
    let tickets = db.tickets(3)?;
    for staff in [false, true] {
        let previous = tickets.list(account, staff, 10000).await?;
        let last = tickets.list(account, staff, 10001).await?;
        assert_eq!(previous.len(), 20);
        assert_eq!(last.len(), 1);
        assert_eq!(last[0].subject, "Boundary ticket 200021");
        assert!(previous.iter().all(|row| row.id != last[0].id));
        assert!(tickets.list(account, staff, 10002).await?.is_empty());
    }
    let (cookie, _) = db.cookie(account).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(account).execute(&db.pool).await?;
    let adapter = StaffAdapter {
        mfa: true,
        state: oteryn_admin::rbac::AccountState::Active,
    };
    let staff_app = staff_router(
        tickets.clone(),
        oteryn_admin::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        adapter.clone(),
        adapter,
    );
    let app = router(tickets, "http://localhost:3000");
    for (number, has_next) in [(10000, true), (10001, false), (10002, false)] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/en/support/tickets?page={number}"))
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
        assert_eq!(html.contains(&format!("?page={}\"", number + 1)), has_next);
    }
    for (number, has_next) in [(10000, true), (10001, false)] {
        let response = staff_app
            .clone()
            .oneshot(
                Request::get(format!("/en/admin/support/tickets?page={number}"))
                    .header("host", "staff.test")
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
        assert_eq!(html.contains(&format!("?page={}\"", number + 1)), has_next);
    }
    db.finish().await?;
    eprintln!(
        "postgres_pagination_ticket_boundary duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn lk_crossed_staff_replies_finish() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let db = Database::with_connections(2)
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let a = db.account("en").await?;
    let b = db.account("en").await?;
    for actor in [a, b] {
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(actor).execute(&db.pool).await?;
    }
    let proof_a = crate::test_staff::proof(&db.pool, a).await?;
    let proof_b = crate::test_staff::proof(&db.pool, b).await?;
    let tickets = db.tickets(100)?;
    for _ in 0..16 {
        let ta = tickets
            .create(a, Uuid::now_v7(), "other", "subject", "body")
            .await?;
        let tb = tickets
            .create(b, Uuid::now_v7(), "other", "subject", "body")
            .await?;
        let barrier = tokio::sync::Barrier::new(2);
        let reply = |actor, id| {
            let barrier = &barrier;
            let tickets = &tickets;
            async move {
                barrier.wait().await;
                tickets
                    .change(
                        actor,
                        Some(CheckContext {
                            account: actor,
                            require_staff_mfa: true,
                            mfa_verified: true,
                            session_proof: Some(if actor == a { proof_a } else { proof_b }),
                        }),
                        id,
                        1,
                        Change::Reply {
                            body: "staff reply",
                            internal: false,
                        },
                    )
                    .await
            }
        };
        let (left, right) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(reply(a, tb.id), reply(b, ta.id))
        })
        .await?;
        left?;
        right?;
    }
    db.finish().await?;
    eprintln!(
        "lk_crossed_staff_replies_finish duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_read_acknowledgement_requires_displayed_reply() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let owner = db.account("en").await?;
    let staff = db.account("en").await?;
    let tickets = db.tickets(10)?;
    let id:Uuid=sqlx::query_scalar("INSERT INTO tickets(account_id,request_key,category,subject,unread_reply) VALUES($1,$2,'account','Read boundary',true) RETURNING id").bind(owner).bind(Uuid::now_v7()).fetch_one(&db.pool).await?;
    for n in 0..51 {
        sqlx::query("INSERT INTO ticket_messages(id,ticket_id,author_account_id,author_kind,body,internal) VALUES($1,$2,$3,$4,$5,false)").bind(Uuid::now_v7()).bind(id).bind(if n==50 {staff} else {owner}).bind(if n==50 {"staff"} else {"user"}).bind(format!("Message {n}")).execute(&db.pool).await?;
    }
    let (cookie, csrf) = db.cookie(owner).await?;
    let cursor: Uuid = sqlx::query_scalar(
        "SELECT id FROM ticket_messages WHERE ticket_id=$1 ORDER BY id OFFSET 49 LIMIT 1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    let response = router(tickets.clone(), "http://localhost:3000")
        .oneshot(
            Request::head(format!("/en/support/tickets/{id}?after={cursor}"))
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let response = router(tickets.clone(), "http://localhost:3000")
        .oneshot(
            Request::get(format!("/en/support/tickets/{id}?after={cursor}"))
                .header("sec-purpose", "prefetch")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    let displayed = html
        .split("name=\"reply\" value=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .ok_or("missing read form")?;
    let acknowledge = |reply: &str| {
        let app = router(tickets.clone(), "http://localhost:3000");
        let req = Request::post(format!("/en/support/tickets/{id}/read"))
            .header("cookie", &cookie)
            .header("origin", "http://localhost:3000")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&after={cursor}&reply={reply}"
            )));
        async move { Ok::<_, Box<dyn std::error::Error + Send + Sync>>(app.oneshot(req?).await?) }
    };
    let (_, first) = tickets.show(owner, false, id).await?;
    let unread = || {
        sqlx::query_scalar::<_, bool>("SELECT unread_reply FROM tickets WHERE id=$1")
            .bind(id)
            .fetch_one(&db.pool)
    };
    assert!(unread().await?);
    let invalid = acknowledge("not-a-uuid").await?;
    assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        to_bytes(invalid.into_body(), 65536).await?.as_ref(),
        b"The request could not be completed. Reload the ticket and try again.",
    );
    assert!(unread().await?);
    let unsupported = router(tickets.clone(), "http://localhost:3000")
        .oneshot(
            Request::post(format!("/en/support/tickets/{id}/read"))
                .header("cookie", &cookie)
                .header("origin", "http://localhost:3000")
                .header("x-csrf-token", &csrf)
                .header("content-type", "application/json")
                .body(Body::from("{}"))?,
        )
        .await?;
    assert_eq!(unsupported.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(unread().await?);
    // Owner mutations establish no viewing boundary.
    tickets
        .change(
            owner,
            None,
            id,
            1,
            Change::Reply {
                body: "Owner reply",
                internal: false,
            },
        )
        .await?;
    assert!(unread().await?);
    tickets
        .change(owner, None, id, 2, Change::Status("closed"))
        .await?;
    assert!(unread().await?);
    let (_, last) = tickets
        .show_page(owner, false, id, first.last().map(|m| m.id))
        .await?;
    assert_eq!(last.len(), 2);
    assert!(!unread().await?);
    // A later reply must survive an acknowledgement of the older page.
    sqlx::query("INSERT INTO ticket_messages(id,ticket_id,author_account_id,author_kind,body,internal) VALUES($1,$2,$3,'staff','New reply',false)").bind(Uuid::now_v7()).bind(id).bind(staff).execute(&db.pool).await?;
    sqlx::query("UPDATE tickets SET unread_reply=true WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    tickets.show(owner, false, id).await?;
    assert!(unread().await?);
    assert_eq!(acknowledge(displayed).await?.status(), StatusCode::FOUND);
    assert!(unread().await?);
    let latest:Uuid=sqlx::query_scalar("SELECT id FROM ticket_messages WHERE ticket_id=$1 AND author_kind='staff' ORDER BY id DESC LIMIT 1").bind(id).fetch_one(&db.pool).await?;
    assert_eq!(
        acknowledge(&latest.to_string()).await?.status(),
        StatusCode::FOUND
    );
    assert!(!unread().await?);
    db.finish().await?;
    eprintln!(
        "postgres_read_acknowledgement_requires_displayed_reply duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_a3_support_refuses_session_revoked_during_account_wait() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let actor = db.account("en").await?;
    let owner = db.account("en").await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='support'",
    )
    .bind(actor)
    .execute(&db.pool)
    .await?;
    let tickets = db.tickets(10)?;
    let ticket = tickets
        .create(
            owner,
            Uuid::now_v7(),
            "other",
            "Session check",
            "Initial message",
        )
        .await?;
    let context = staff(&db.pool, actor)
        .await
        .ok_or("missing staff context")?;
    let result = crate::test_staff::race_session_revocation(&db.pool, actor, async move {
        tickets
            .change(
                actor,
                Some(context),
                ticket.id,
                1,
                Change::Reply {
                    body: "Privileged reply",
                    internal: false,
                },
            )
            .await
    })
    .await?;
    assert!(matches!(result, Err(Error::Denied)));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM ticket_messages WHERE ticket_id=$1")
            .bind(ticket.id)
            .fetch_one(&db.pool)
            .await?,
        1
    );
    db.finish().await?;
    eprintln!(
        "postgres_a3_support_refuses_session_revoked_during_account_wait duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn audit_w3_02_changed_payload_draft_recovers_on_postgres() -> TestResult {
    let started = std::time::Instant::now();
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let owner = db.account("en").await?;
    let service = db.tickets(5)?;
    let app = router(service.clone(), "http://localhost:3000");
    let (cookie, csrf) = db.cookie(owner).await?;
    let post = |key: Uuid, subject: &str, body: &str| {
        let request = Request::post("/en/support/tickets")
            .header("cookie", &cookie)
            .header("origin", "http://localhost:3000")
            .header("content-type", "application/x-www-form-urlencoded")
            .extension(ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                3210,
            ))))
            .body(Body::from(format!(
                "_csrf={csrf}&request_key={key}&category=account&subject={subject}&body={body}"
            )));
        let app = app.clone();
        async move { Ok::<_, Box<dyn std::error::Error + Send + Sync>>(app.oneshot(request?).await?) }
    };
    let key = Uuid::now_v7();
    assert_eq!(
        post(key, "Original", "Original+message").await?.status(),
        StatusCode::FOUND
    );
    let response = post(key, "Edited", "Edited+message").await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()["location"], "/en/support/tickets/create");
    let head = app
        .clone()
        .oneshot(
            Request::head("/en/support/tickets/create")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(head.status(), StatusCode::OK);
    let response = app
        .clone()
        .oneshot(
            Request::get("/en/support/tickets/create")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let response = app
        .clone()
        .oneshot(
            Request::get("/en/support/tickets/create")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Edited"));
    assert!(html.contains("Edited message"));
    let displayed = html
        .split("name=\"request_key\" value=\"")
        .nth(1)
        .ok_or("request key field")?
        .split('"')
        .next()
        .ok_or("key value")?;
    let fresh = Uuid::parse_str(displayed)?;
    assert_ne!(fresh, key);
    let response = post(fresh, "Edited", "Edited+message").await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_ne!(response.headers()["location"], "/en/support/tickets/create");
    let tickets = service.list(owner, false, 0).await?;
    assert_eq!(tickets.len(), 2);
    assert!(tickets.iter().any(|t| t.subject == "Edited"));
    db.finish().await?;
    eprintln!(
        "audit_w3_02_changed_payload_draft_recovers_on_postgres duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_staff_reply_rolls_back_when_grant_expires_during_audit() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let owner = db.account("en").await?;
    let actor = db.account("en").await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(actor).execute(&db.pool).await?;
    let tickets = db.tickets(10)?;
    let ticket = tickets
        .create(owner, Uuid::now_v7(), "account", "Help", "body")
        .await?;
    let context = staff(&db.pool, actor).await;
    // Shorten the fixture grant only once the audit write is reached.
    sqlx::raw_sql("CREATE FUNCTION expire_during_audit() RETURNS trigger LANGUAGE plpgsql AS $$
        DECLARE deadline timestamptz := clock_timestamp() + interval '30 milliseconds';
        BEGIN
            UPDATE account_mfa_tokens SET expires_at=deadline WHERE purpose='grant';
            PERFORM pg_sleep_until(deadline);
            RETURN NEW;
        END $$;
        CREATE TRIGGER expire_grant AFTER INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION expire_during_audit()")
        .execute(&db.pool).await?;
    let result = tickets
        .change(
            actor,
            context,
            ticket.id,
            1,
            Change::Reply {
                body: "answer",
                internal: false,
            },
        )
        .await;
    assert!(
        matches!(result, Err(Error::Denied)),
        "reply result: {:?}",
        result.map(|ticket| ticket.lock_version)
    );
    let (stored, messages) = tickets.show(owner, false, ticket.id).await?;
    assert_eq!(stored.lock_version, 1);
    assert_eq!(messages.len(), 1);
    for table in ["audit_log", "notifications", "email_outbox", "outbox"] {
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(count, 0, "{table}");
    }
    db.finish().await
}

#[tokio::test]
async fn postgres_screenshot_upload_read_and_capacity() -> TestResult {
    use crate::attachments::{self, AttachmentError, MAX_PER_TICKET};
    use oteryn_content::media;

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let owner = db.account("en").await?;
    let other = db.account("pl").await?;
    let tickets = db.tickets(10)?;
    let ticket = tickets
        .create(
            owner,
            Uuid::now_v7(),
            "technical",
            "Display",
            "Screenshot attached.",
        )
        .await?;
    let (owner_cookie, csrf) = db.cookie(owner).await?;
    let (other_cookie, _) = db.cookie(other).await?;
    let app = router(tickets.clone(), "https://portal.example.test");
    let request_key = Uuid::now_v7();
    let submit = |bytes: &[u8]| -> std::result::Result<_, axum::http::Error> {
        let mut body = format!("--form\r\nContent-Disposition: form-data; name=\"_csrf\"\r\n\r\n{csrf}\r\n--form\r\nContent-Disposition: form-data; name=\"request_key\"\r\n\r\n{request_key}\r\n--form\r\nContent-Disposition: form-data; name=\"image\"; filename=\"screen.png\"\r\n\r\n").into_bytes();
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n--form--\r\n");
        Request::post(format!("/en/support/tickets/{}/attachments", ticket.id))
            .extension(ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                40000,
            ))))
            .header("cookie", &owner_cookie)
            .header("origin", "https://portal.example.test")
            .header("content-type", "multipart/form-data; boundary=form")
            .body(Body::from(body))
    };
    assert_eq!(
        app.clone().oneshot(submit(b"invalid")?).await?.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert!(
        attachments::ids(&db.pool, owner, false, ticket.id)
            .await?
            .is_empty()
    );
    let normalized = media::process("screen.png", SCREENSHOT_PNG).map_err(|e| e.to_string())?;
    assert_eq!(
        app.clone().oneshot(submit(SCREENSHOT_PNG)?).await?.status(),
        StatusCode::FOUND
    );
    let ids = attachments::ids(&db.pool, owner, false, ticket.id).await?;
    assert_eq!(ids.len(), 1);
    let path = format!("/en/support/tickets/{}/attachments/{}", ticket.id, ids[0]);
    let get = |cookie: &str| {
        Request::get(&path)
            .header("cookie", cookie)
            .body(Body::empty())
    };
    let response = app.clone().oneshot(get(&owner_cookie)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "image/png");
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(
        to_bytes(response.into_body(), 1024).await?.as_ref(),
        normalized.content
    );
    assert_eq!(
        app.clone().oneshot(get(&other_cookie)?).await?.status(),
        StatusCode::NOT_FOUND
    );
    let image = || media::process("screen.png", SCREENSHOT_PNG).map_err(|e| e.to_string());
    assert!(matches!(
        attachments::store(
            &tickets,
            (other, None),
            None,
            ticket.id,
            request_key,
            image()?
        )
        .await,
        Err(AttachmentError::Ticket(Error::NotFound))
    ));
    for _ in 1..MAX_PER_TICKET - 1 {
        attachments::store(
            &tickets,
            (owner, None),
            None,
            ticket.id,
            Uuid::now_v7(),
            image()?,
        )
        .await?;
    }
    let (first, second) = tokio::join!(
        attachments::store(
            &tickets,
            (owner, None),
            None,
            ticket.id,
            Uuid::now_v7(),
            image()?
        ),
        attachments::store(
            &tickets,
            (owner, None),
            None,
            ticket.id,
            Uuid::now_v7(),
            image()?
        ),
    );
    assert!(matches!(
        (first, second),
        (Ok(_), Err(AttachmentError::Full)) | (Err(AttachmentError::Full), Ok(_))
    ));
    assert_eq!(
        app.oneshot(submit(SCREENSHOT_PNG)?).await?.status(),
        StatusCode::FOUND
    );
    let stored = attachments::ids(&db.pool, owner, false, ticket.id).await?;
    assert_eq!(stored.len(), MAX_PER_TICKET);
    assert!(stored.contains(&ids[0]));
    let closed = tickets
        .create(
            owner,
            Uuid::now_v7(),
            "technical",
            "Closed",
            "Closing this ticket.",
        )
        .await?;
    tickets
        .change(
            owner,
            None,
            closed.id,
            closed.lock_version,
            Change::Status("closed"),
        )
        .await?;
    assert!(matches!(
        attachments::store(
            &tickets,
            (owner, None),
            None,
            closed.id,
            Uuid::now_v7(),
            image()?
        )
        .await,
        Err(AttachmentError::Ticket(Error::Conflict))
    ));
    db.finish().await
}

// A single RGB pixel in a PNG container.
const SCREENSHOT_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0,
    0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 0, 0, 3, 1,
    1, 0, 201, 254, 146, 239, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

#[tokio::test]
async fn postgres_screenshot_transaction() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let owner = db.account("en").await?;
    let actor = db.account("en").await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(actor).execute(&db.pool).await?;
    let tickets = db.tickets(10)?;
    let ticket = tickets
        .create(owner, Uuid::now_v7(), "technical", "Display", "Details")
        .await?;
    let context = staff(&db.pool, actor).await.ok_or("staff context")?;
    let auth = rbac::MutationAuthorization::new(Arc::new(Authorizer::new(
        db.pool.clone(),
        PortalIdentity::configured(db.pool.clone()),
    )));
    sqlx::raw_sql("CREATE FUNCTION screenshot_audit_fixture() RETURNS trigger LANGUAGE plpgsql AS $$
        DECLARE deadline timestamptz := clock_timestamp() + interval '30 milliseconds';
        BEGIN
            UPDATE account_mfa_tokens SET expires_at=deadline WHERE purpose='grant';
            PERFORM pg_sleep_until(deadline);
            RETURN NEW;
        END $$;
        CREATE TRIGGER screenshot_audit AFTER INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION screenshot_audit_fixture()")
        .execute(&db.pool).await?;
    let image =
        oteryn_content::media::process("screen.png", SCREENSHOT_PNG).map_err(|e| e.to_string())?;
    let result = crate::attachments::store(
        &tickets,
        (actor, None),
        Some((context, &auth)),
        ticket.id,
        Uuid::now_v7(),
        image,
    )
    .await;
    assert!(matches!(
        result,
        Err(crate::attachments::AttachmentError::Ticket(Error::Denied))
    ));
    assert!(
        crate::attachments::ids(&db.pool, owner, false, ticket.id)
            .await?
            .is_empty()
    );
    let entries: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(entries, 0);
    db.finish().await
}

#[tokio::test]
async fn postgres_localized_staff_ticket_notification_uses_locked_recipient_policy() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let actor = db.account("en").await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='support'",
    )
    .bind(actor)
    .execute(&db.pool)
    .await?;
    let (cookie, csrf) = db.cookie(actor).await?;
    let tickets = db.tickets(10)?;
    let identity = PortalIdentity::configured_from(db.pool.clone(), &|key| {
        (key == "OTERYN_MFA_KEY").then(|| "07".repeat(32))
    });
    let app = staff_router(
        tickets.clone(),
        oteryn_admin::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        identity.clone(),
        identity,
    );
    for (status, verified, expected_mail) in
        [("suspended", true, 1), ("pending_verification", false, 0)]
    {
        let owner = db.account("pl").await?;
        let ticket = tickets
            .create(owner, Uuid::now_v7(), "account", "Help", "Original message")
            .await?;
        sqlx::query("UPDATE accounts SET status=$2,email_verified_at=CASE WHEN $3 THEN email_verified_at END WHERE id=$1")
            .bind(owner).bind(status).bind(verified).execute(&db.pool).await?;
        sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled) VALUES($1,'support',true,true)")
            .bind(owner).execute(&db.pool).await?;
        let post = async |action: &str, form: &str| {
            let req = Request::post(format!("/en/admin/support/tickets/{}/{action}", ticket.id))
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .extension(ConnectInfo(std::net::SocketAddr::from((
                    [127, 0, 0, 1],
                    40000,
                ))))
                .body(Body::from(format!("_csrf={csrf}&{form}")))?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                app.clone().oneshot(req).await?.status(),
            )
        };
        assert_eq!(
            post(
                "reply",
                "lock_version=1&reason=Reviewed+ticket&body=Public+reply"
            )
            .await?,
            StatusCode::FOUND
        );
        assert_eq!(
            post("status", "lock_version=1&status=resolved").await?,
            StatusCode::CONFLICT
        );
        assert_eq!(
            post(
                "status",
                "lock_version=2&reason=Resolved+ticket&status=resolved"
            )
            .await?,
            StatusCode::FOUND
        );
        let notices: Vec<String> =
            sqlx::query_scalar("SELECT body FROM notifications WHERE account_id=$1")
                .bind(owner)
                .fetch_all(&db.pool)
                .await?;
        assert_eq!(notices.len(), 2);
        assert!(
            notices
                .iter()
                .all(|body| body.contains(&format!("/pl/support/tickets/{}", ticket.id)))
        );
        let messages: i64 =
            sqlx::query_scalar("SELECT count(*) FROM email_outbox WHERE account_id=$1")
                .bind(owner)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(messages, 2 * expected_mail);
        assert_eq!(
            tickets
                .show_page(owner, true, ticket.id, None)
                .await?
                .0
                .status,
            "resolved"
        );
    }
    db.finish().await
}

#[tokio::test]
async fn postgres_owner_ticket_request_requires_live_session_after_account_lock() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let owner = db.account("en").await?;
    let tickets = db.tickets(10)?;
    let origin = "https://portal.example.test";
    let app = router(tickets, origin);
    let key = Uuid::now_v7();
    let request = |cookie: &str, csrf: &str| {
        Request::post("/en/support/tickets")
            .header("origin", origin)
            .header("cookie", cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .extension(ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                40000,
            ))))
            .body(Body::from(format!(
                "_csrf={csrf}&request_key={key}&category=other&subject=Help&body=Question"
            )))
    };
    let (cookie, csrf) = db.cookie(owner).await?;
    let (live_cookie, live_csrf) = db.cookie(owner).await?;
    let mut blocker = db.pool.begin().await?;
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(owner)
            .fetch_one(&mut *blocker)
            .await?;
    let in_flight = tokio::spawn(app.clone().oneshot(request(&cookie, &csrf)?));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                 WHERE application_name=$1 AND $2=ANY(pg_blocking_pids(pid)))",
            )
            .bind(&db.schema)
            .bind(pid)
            .fetch_one(&db.pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await??;
    let bearer = cookie
        .split_once('=')
        .ok_or("fixture cookie missing token")?
        .1;
    let expired =
        sqlx::query("UPDATE web_sessions SET idle_expires_at=clock_timestamp() WHERE id_hash=$1")
            .bind(Sha256::digest(bearer.as_bytes()).to_vec())
            .execute(&mut *blocker)
            .await?;
    assert_eq!(expired.rows_affected(), 1);
    blocker.commit().await?;
    assert_eq!(in_flight.await??.status(), StatusCode::FORBIDDEN);
    let count = async || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM tickets WHERE account_id=$1")
            .bind(owner)
            .fetch_one(&db.pool)
            .await
    };
    assert_eq!(count().await?, 0);
    assert_eq!(
        app.oneshot(request(&live_cookie, &live_csrf)?)
            .await?
            .status(),
        StatusCode::FOUND
    );
    assert_eq!(count().await?, 1);
    db.finish().await
}

#[tokio::test]
async fn postgres_ticket_draft_save_requires_live_session_after_write_wait() -> TestResult {
    draft_requires_live_session_after_write_wait(false).await
}

#[tokio::test]
async fn postgres_ticket_draft_clear_requires_live_session_after_write_wait() -> TestResult {
    draft_requires_live_session_after_write_wait(true).await
}

async fn draft_requires_live_session_after_write_wait(clear: bool) -> TestResult {
    use std::time::Duration;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let owner = db.account("en").await?;
    let tickets = db.tickets(1)?;
    let original = Uuid::now_v7();
    tickets
        .create(owner, original, "other", "Help", "Question")
        .await?;
    let origin = "https://portal.example.test";
    let app = router(tickets, origin);

    // Intercept the draft write after session middleware and ticket processing.
    sqlx::raw_sql(
        "CREATE FUNCTION wait_for_draft_write() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN PERFORM pg_advisory_xact_lock(1888000002); RETURN NULL; END $$;
         CREATE TRIGGER wait_for_draft_write BEFORE UPDATE OF data ON web_sessions
         FOR EACH STATEMENT EXECUTE FUNCTION wait_for_draft_write()",
    )
    .execute(&db.pool)
    .await?;

    let key = if clear { original } else { Uuid::now_v7() };
    let (cookie, csrf) = db.cookie(owner).await?;
    let bearer = cookie.split_once('=').ok_or("missing token")?.1;
    let hash = Sha256::digest(bearer.as_bytes()).to_vec();
    let request = || {
        Request::post("/en/support/tickets")
            .header("origin", origin)
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .extension(ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                40000,
            ))))
            .body(Body::from(format!(
                "_csrf={csrf}&request_key={key}&category=other&subject=Help&body=Question"
            )))
    };
    if clear {
        sqlx::query(
            "UPDATE web_sessions SET data=jsonb_build_object('support.ticket.draft',
               jsonb_build_object('request_key',$2::text)) WHERE id_hash=$1",
        )
        .bind(&hash)
        .bind(key.to_string())
        .execute(&db.pool)
        .await?;
    }

    let mut blocker = db.pool.begin().await?;
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM pg_advisory_xact_lock(1888000002)")
            .fetch_one(&mut *blocker)
            .await?;
    let pending = tokio::spawn(app.clone().oneshot(request()?));
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                 WHERE application_name=$1 AND $2=ANY(pg_blocking_pids(pid)))",
            )
            .bind(&db.schema)
            .bind(pid)
            .fetch_one(&db.pool)
            .await?;
            if waiting {
                break Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;

    sqlx::query("UPDATE web_sessions SET authorization_generation=authorization_generation+1 WHERE id_hash=$1")
        .bind(&hash)
        .execute(&mut *blocker)
        .await?;
    blocker.commit().await?;
    let response = pending.await??;
    let draft_key = || async {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT data #>> '{support.ticket.draft,request_key}' FROM web_sessions WHERE id_hash=$1",
        )
        .bind(&hash)
        .fetch_one(&db.pool)
        .await
    };
    assert_eq!(draft_key().await?, clear.then(|| key.to_string()));
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    sqlx::query("UPDATE web_sessions SET authorization_generation=authorization_generation-1 WHERE id_hash=$1")
        .bind(&hash)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        app.clone().oneshot(request()?).await?.status(),
        StatusCode::FOUND
    );
    assert_eq!(draft_key().await?, (!clear).then(|| key.to_string()));
    db.finish().await
}

#[tokio::test]
async fn postgres_ticket_payment_context_is_owner_scoped() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("database required")?;
    let owner = db.account("pl").await?;
    let other = db.account("en").await?;
    let payment = Uuid::now_v7();
    let receipt = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES ($1,$2,'test','private-reference',250,'PLN','succeeded')")
        .bind(payment).bind(owner).execute(&db.pool).await?;
    sqlx::query(
        "INSERT INTO invoices(id,intent_id,account_id,amount,currency) VALUES ($1,$2,$3,250,'PLN')",
    )
    .bind(receipt)
    .bind(payment)
    .bind(owner)
    .execute(&db.pool)
    .await?;
    for (user, enabled, reference, status) in [
        (owner, true, payment.to_string(), StatusCode::OK),
        (other, true, payment.to_string(), StatusCode::NOT_FOUND),
        (owner, false, payment.to_string(), StatusCode::NOT_FOUND),
        (owner, true, "bad".to_owned(), StatusCode::BAD_REQUEST),
    ] {
        let app = web::player_routes(db.tickets(2)?, "http://localhost:3000", enabled);
        let (cookie, _) = db.cookie(user).await?;
        let response = app
            .oneshot(
                Request::get(format!("/pl/support/tickets/create?payment={reference}"))
                    .header("cookie", cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), status);
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert_eq!(
            html.contains(&receipt.to_string()),
            status == StatusCode::OK
        );
        assert_eq!(
            html.contains(r#"value="payment" selected"#),
            status == StatusCode::OK
        );
        assert!(!html.contains("private-reference"));
    }
    db.finish().await
}
