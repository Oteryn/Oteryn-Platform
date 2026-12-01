use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use tower::ServiceExt;
type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;
const START: i64 = 1792972800;
const NOW: i64 = START + 604800 + 60;
fn id(n: u128) -> Uuid {
    Uuid::from_u128(0x019a5000000070008000000000000000 + n)
}
fn snapshot(owner: Uuid) -> Snapshot {
    Snapshot {
        account_id: owner,
        covered_start: START,
        covered_end: START + 604800,
        complete: true,
        sessions: vec![Session {
            id: id(3),
            character_id: id(4),
            character_revision: 2,
            started_at: START + 10,
            ended_at: START + 70,
            duration_seconds: 60,
            experience_gained: "9223372036854775807".into(),
            experience_lost: "1".into(),
        }],
        drops: vec![Drop {
            event_id: id(5),
            session_id: id(3),
            occurred_at: START + 30,
            item_key: "item:ruby".into(),
            quantity: "2".into(),
        }],
    }
}
#[derive(Debug)]
struct Source {
    owner: Uuid,
    deny: std::sync::atomic::AtomicBool,
}
impl JournalSource for Source {
    fn snapshot(&self, account: Uuid, week: Week) -> SourceFuture<'_, Snapshot> {
        Box::pin(async move {
            if account != self.owner || self.deny.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::Denied);
            }
            let mut data = snapshot(account);
            let delta = week.start - START;
            data.covered_start = week.start;
            data.covered_end = week.end;
            for session in &mut data.sessions {
                session.started_at += delta;
                session.ended_at += delta;
            }
            for drop in &mut data.drops {
                drop.occurred_at += delta;
            }
            Ok(data)
        })
    }
    fn authorize<'a>(
        &'a self,
        _: &'a mut Transaction<'_, Postgres>,
        account: Uuid,
        target: Target,
    ) -> SourceFuture<'a, OffsetDateTime> {
        Box::pin(async move {
            if account == self.owner
                && ((target.kind == TargetKind::Session && target.id == id(3))
                    || (target.kind == TargetKind::Character && target.id == id(4)))
                && !self.deny.load(std::sync::atomic::Ordering::SeqCst)
            {
                Ok(OffsetDateTime::UNIX_EPOCH)
            } else {
                Err(Error::Denied)
            }
        })
    }
}
#[test]
fn weekly_success_and_invalid_evidence() -> TestResult {
    let week = Week::new(START, NOW)?;
    let report = build(id(1), week, snapshot(id(1)))?;
    assert_eq!(report.session_count, 1);
    assert_eq!(report.experience_gained, "9223372036854775807");
    assert_eq!(report.drops.len(), 1);
    assert!(serde_json::to_string(&report)?.contains("\"9223372036854775807\""));
    assert!(csv(&report, false).contains("\r\n"));
    assert!(csv(&report, true).contains("item:ruby"));
    let mut dangerous = build(id(1), week, snapshot(id(1)))?;
    dangerous.drops[0].item_key = "=SUM(1,2)\"".into();
    assert!(csv(&dangerous, true).contains("\"'=SUM(1,2)\"\"\""));
    assert!(build(id(2), week, snapshot(id(1))).is_err());
    let mut data = snapshot(id(1));
    data.complete = false;
    assert!(build(id(1), week, data).is_err());
    let mut data = snapshot(id(1));
    data.sessions[0].experience_gained = "01".into();
    assert!(build(id(1), week, data).is_err());
    let mut data = snapshot(id(1));
    data.sessions.push(data.sessions[0].clone());
    assert!(build(id(1), week, data).is_err());
    let mut data = snapshot(id(1));
    data.drops[0].session_id = id(8);
    assert!(build(id(1), week, data).is_err());
    let mut data = snapshot(id(1));
    data.drops[0].item_key = "=formula".into();
    assert!(build(id(1), week, data).is_err());
    let mut data = snapshot(id(1));
    data.sessions[0].duration_seconds = 0;
    assert_eq!(build(id(1), week, data)?.duration_seconds, "0");
    assert!(Week::new(START + 1, NOW).is_err());
    assert!(Week::new(START, START + 1).is_err());
    assert!(Week::new(START, NOW + 100 * 86400).is_err());
    Ok(())
}
#[test]
fn localized_pages_escape_notes() -> TestResult {
    for locale in [Locale::Pl, Locale::En] {
        let html = render::note(locale, "token", "<script>bad</script>")?;
        assert!(!html.contains("<script>"));
        assert!(html.contains("aria-describedby"));
        assert!(html.contains("width=device-width"));
        assert!(html.contains("for=\"note\""));
        if let Ok(directory) = std::env::var("PORTAL_REPORTS_RENDER_DIR") {
            std::fs::create_dir_all(&directory)?;
            std::fs::write(format!("{directory}/note-{}.html", locale.code()), &html)?;
        }
        let report = build(id(1), Week::new(START, NOW)?, snapshot(id(1)))?;
        assert!(!render::weekly(locale, &report, None)?.contains("604800"));
        if let Ok(directory) = std::env::var("PORTAL_REPORTS_RENDER_DIR") {
            std::fs::write(
                format!("{directory}/week-{}.html", locale.code()),
                render::weekly(locale, &report, None)?,
            )?;
        }
    }
    Ok(())
}
#[tokio::test]
async fn default_off_and_missing_source_deny() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    let service = Reports {
        pool,
        source: Arc::new(DenySource),
        flags: Flags::default(),
    };
    assert!(matches!(
        service.weekly(id(1), START, NOW).await,
        Err(Error::Disabled)
    ));
    let response = http::router(service.clone())
        .oneshot(Request::get("/en/account/journal/reports?week=1792972800").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    let service = Reports {
        flags: Flags {
            enabled: true,
            weekly_email: false,
        },
        ..service
    };
    assert!(service.weekly(id(1), START, NOW).await.is_err());
    Ok(())
}
struct Database {
    admin: PgPool,
    pool: PgPool,
    schema: String,
}
impl Database {
    async fn new() -> std::result::Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED T82 PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = oteryn_db::lazy_pool(&url)?;
        let schema = format!("reports_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .after_connect(move |conn, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        for (account, email) in [
            (id(1), "reports-owner@example.invalid"),
            (id(2), "reports-other@example.invalid"),
        ] {
            sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'fixture','active','en',now())")
                .bind(account).bind(email).execute(&pool).await?;
        }
        use sha2::{Digest, Sha256};
        for (account, token) in [(id(1), "a".repeat(64)), (id(2), "b".repeat(64))] {
            sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES($1,$2,$3,'fixture',now()+interval '1 hour',now()+interval '1 day')")
                .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account).bind("c".repeat(64)).execute(&pool).await?;
        }
        Ok(Some(Self {
            admin,
            pool,
            schema,
        }))
    }
    fn service(&self) -> (Reports, Arc<Source>) {
        let source = Arc::new(Source {
            owner: id(1),
            deny: false.into(),
        });
        (
            Reports {
                pool: self.pool.clone(),
                source: source.clone(),
                flags: Flags {
                    enabled: true,
                    weekly_email: true,
                },
            },
            source,
        )
    }
    async fn close(self) -> TestResult {
        self.pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
        Ok(())
    }
}
#[tokio::test]
async fn postgres_notes_owner_refusal_bad_input_and_erasure() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (service, source) = db.service();
    let target = Target {
        kind: TargetKind::Session,
        id: id(3),
    };
    service.save_note(id(1), target, "private <text>").await?;
    assert_eq!(
        service.note(id(1), target).await?,
        Some("private <text>".into())
    );
    assert!(service.note(id(2), target).await.is_err());
    assert!(service.save_note(id(2), target, "overwrite").await.is_err());
    assert!(
        service
            .save_note(id(1), target, &"x".repeat(4001))
            .await
            .is_err()
    );
    assert!(service.save_note(id(1), target, "bad\0").await.is_err());
    assert_eq!(service.export_notes(id(1)).await?.len(), 1);
    assert!(service.export_notes(id(2)).await?.is_empty());
    source.deny.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(service.note(id(1), target).await.is_err());
    assert!(service.export_notes(id(1)).await?.is_empty());
    source
        .deny
        .store(false, std::sync::atomic::Ordering::SeqCst);
    service.save_note(id(1), target, "").await?;
    assert!(service.note(id(1), target).await?.is_none());
    service
        .save_note(
            id(1),
            Target {
                kind: TargetKind::Character,
                id: id(4),
            },
            "character note",
        )
        .await?;
    sqlx::query("DELETE FROM accounts WHERE id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM pd_report_notes")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    db.close().await
}
#[tokio::test]
async fn postgres_http_owner_csrf_and_downloads() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (service, _) = db.service();
    let app = http::router(service);
    let path = format!(
        "/en/account/journal/reports/notes?kind=session&id={}",
        id(3)
    );
    for (token, body, status) in [
        (
            "a",
            format!("_csrf={}&body=hello", "c".repeat(64)),
            StatusCode::NO_CONTENT,
        ),
        (
            "b",
            format!("_csrf={}&body=stolen", "c".repeat(64)),
            StatusCode::NOT_FOUND,
        ),
        ("a", "_csrf=wrong&body=bad".into(), StatusCode::FORBIDDEN),
        ("a", "body=missing-token".into(), StatusCode::FORBIDDEN),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post(&path)
                    .header(
                        header::COOKIE,
                        format!("__Host-oteryn_session={}", token.repeat(64)),
                    )
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
            .await?;
        assert_eq!(response.status(), status);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
    }
    let foreign_origin = app
        .clone()
        .oneshot(
            Request::post(&path)
                .header(
                    header::COOKIE,
                    format!("__Host-oteryn_session={}", "a".repeat(64)),
                )
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::ORIGIN, "https://foreign.test")
                .body(Body::from(format!("_csrf={}&body=foreign", "c".repeat(64))))?,
        )
        .await?;
    assert_eq!(foreign_origin.status(), StatusCode::FORBIDDEN);
    let missing_preference_token = app
        .clone()
        .oneshot(
            Request::post("/en/account/journal/reports/email")
                .header(
                    header::COOKIE,
                    format!("__Host-oteryn_session={}", "a".repeat(64)),
                )
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(missing_preference_token.status(), StatusCode::FORBIDDEN);
    for (lang, message) in [
        ("en", "Check your email preference and try again."),
        (
            "pl",
            "Sprawdź ustawienie wiadomości e-mail i spróbuj ponownie.",
        ),
    ] {
        let invalid = app
            .clone()
            .oneshot(
                Request::post(format!("/{lang}/account/journal/reports/email"))
                    .header(
                        header::COOKIE,
                        format!("__Host-oteryn_session={}", "a".repeat(64)),
                    )
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={}&enabled=invalid",
                        "c".repeat(64)
                    )))?,
            )
            .await?;
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            to_bytes(invalid.into_body(), 2048).await?.as_ref(),
            message.as_bytes(),
        );
    }
    for lang in ["pl", "en"] {
        let response = app
            .clone()
            .oneshot(
                Request::get(path.replace("/en/", &format!("/{lang}/")))
                    .header(
                        header::COOKIE,
                        format!("__Host-oteryn_session={}", "a".repeat(64)),
                    )
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?
                .contains("hello")
        );
    }
    let response = app
        .clone()
        .oneshot(
            Request::get("/en/account/journal/reports/notes/export")
                .header(
                    header::COOKIE,
                    format!("__Host-oteryn_session={}", "a".repeat(64)),
                )
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key(header::CONTENT_DISPOSITION));
    let current = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs(),
    )?;
    let week = current - (current - 345600).rem_euclid(604800) - 604800;
    for format in ["html", "json", "csv"] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!(
                    "/en/account/journal/reports?week={week}&format={format}"
                ))
                .header(
                    header::COOKIE,
                    format!("__Host-oteryn_session={}", "a".repeat(64)),
                )
                .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        if format != "html" {
            assert!(response.headers().contains_key(header::CONTENT_DISPOSITION));
        }
        let body = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(body.contains("9223372036854775807"));
    }
    let response = app
        .oneshot(Request::get(&path).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    db.close().await
}
#[derive(Debug)]
struct Accounts;
impl oteryn_notify::AccountState for Accounts {
    fn active_verified(
        &self,
        _: Uuid,
    ) -> oteryn_notify::NotifyFuture<'_, Option<oteryn_notify::Account>> {
        Box::pin(async {
            Ok(Some(oteryn_notify::Account {
                email: "reports-owner@example.invalid".into(),
                locale: oteryn_notify::Locale::En,
            }))
        })
    }
}
#[tokio::test]
async fn postgres_optional_email_deduplicates_and_denies_unknown_owner() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (service, source) = db.service();
    let notify = oteryn_notify::Notifications {
        pool: db.pool.clone(),
        accounts: Arc::new(Accounts),
        unsubscribe: oteryn_notify::Unsubscribe::new(
            vec![7; 32],
            "https://portal.example.invalid/unsubscribe".into(),
        )
        .map_err(|e| e.to_string())?,
    };
    assert!(
        !service
            .email_week(id(1), START, NOW, Locale::En, &notify)
            .await?
    );
    assert!(matches!(
        service.email_preference(id(1), true).await,
        Err(Error::NewsRequired)
    ));
    sqlx::query("INSERT INTO pd_report_preferences(account_id,email_enabled) VALUES($1,true)")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    assert!(
        !service
            .email_week(id(1), START, NOW, Locale::En, &notify)
            .await?
    );
    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled) VALUES($1,'news',true,false)")
        .bind(id(1)).execute(&db.pool).await?;
    assert!(
        service
            .email_week(id(1), START, NOW, Locale::En, &notify)
            .await?
    );
    assert!(
        !service
            .email_week(id(1), START, NOW, Locale::En, &notify)
            .await?
    );
    let (count, body): (i64, String) =
        sqlx::query_as("SELECT count(*) OVER(),text_body FROM email_outbox WHERE account_id=$1")
            .bind(id(1))
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(count, 1);
    assert!(!body.contains("9223372036854775807"));
    assert!(!body.contains("item:ruby"));
    source.deny.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        service
            .email_week(id(1), START, NOW, Locale::En, &notify)
            .await
            .is_err()
    );
    db.close().await
}

#[tokio::test]
async fn postgres_email_week_real_account_adapter_one_connection() -> TestResult {
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let path = db.schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(2))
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
    let (mut service, _) = db.service();
    service.pool = pool.clone();

    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled) VALUES($1,'news',true,false)").bind(id(1)).execute(&pool).await?;
    service.email_preference(id(1), true).await?;
    let notify = oteryn_notify::Notifications {
        pool: pool.clone(),
        accounts: Arc::new(oteryn_identity::sessions::NotificationAccounts(
            pool.clone(),
        )),
        unsubscribe: oteryn_notify::Unsubscribe::new(
            vec![7; 32],
            "https://portal.example.invalid/unsubscribe".into(),
        )
        .map_err(|e| e.to_string())?,
    };
    assert!(
        service
            .email_week(id(1), START, NOW, Locale::En, &notify)
            .await?
    );
    assert!(
        !service
            .email_week(id(1), START, NOW, Locale::En, &notify)
            .await?
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM email_outbox WHERE account_id=$1")
        .bind(id(1))
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);
    pool.close().await;
    db.close().await?;
    eprintln!(
        "PG postgres_email_week_real_account_adapter_one_connection {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_weekly_note_browser_round_trip() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (mut service, _) = db.service();
    service.flags = Flags::default();
    service.source = Arc::new(DenySource);
    let app = http::router(service);
    let path = "/en/account/journal/reports/weekly-note";
    let request = |method, uri: &str, actor: &str| {
        Request::builder().method(method).uri(uri).header(
            header::COOKIE,
            format!("__Host-oteryn_session={}", actor.repeat(64)),
        )
    };
    let page = app
        .clone()
        .oneshot(request("GET", path, "a").body(Body::empty())?)
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = to_bytes(page.into_body(), 65536).await?;
    assert!(!std::str::from_utf8(&html)?.contains(r#"href="../reports"#));
    for (token, body, expected) in [
        ("wrong".to_owned(), "test".to_owned(), StatusCode::FORBIDDEN),
        (
            "c".repeat(64),
            "x".repeat(4001),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "c".repeat(64),
            "private+%3Cnote%3E".to_owned(),
            StatusCode::SEE_OTHER,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                request("POST", path, "a")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={token}&body={body}")))?,
            )
            .await?;
        assert_eq!(response.status(), expected);
        if expected == StatusCode::UNPROCESSABLE_ENTITY {
            let html = to_bytes(response.into_body(), 65536).await?;
            assert!(!std::str::from_utf8(&html)?.contains(r#"href="../reports"#));
        }
    }
    let saved = app
        .clone()
        .oneshot(request("GET", path, "a").body(Body::empty())?)
        .await?;
    let saved = to_bytes(saved.into_body(), 65536).await?;
    let saved = std::str::from_utf8(&saved)?;
    assert!(saved.contains("private &lt;note&gt;") || saved.contains("private &#60;note&#62;"));
    assert!(!saved.contains("private <note>"));
    let invalid_week = app
        .clone()
        .oneshot(request("GET", &format!("{path}?week=1"), "a").body(Body::empty())?)
        .await?;
    assert_eq!(invalid_week.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let export = format!("{path}/export");
    let response = app
        .clone()
        .oneshot(request("GET", &export, "a").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    let notes: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
    assert_eq!(notes[0]["body"], "private <note>");
    let note = notes[0]["id"].as_str().ok_or("missing note ID")?;
    for (actor, query, expected) in [
        ("a", format!("?id={note}&format=json"), StatusCode::OK),
        ("b", format!("?id={note}"), StatusCode::NOT_FOUND),
        ("a", "?format=csv".into(), StatusCode::UNPROCESSABLE_ENTITY),
        ("a", "?id=invalid".into(), StatusCode::BAD_REQUEST),
    ] {
        let response = app
            .clone()
            .oneshot(request("GET", &format!("{export}{query}"), actor).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), expected);
    }
    let full_note = format!("_csrf={}&body=x{}", "c".repeat(64), "%0D%0A".repeat(3999));
    let response = app
        .clone()
        .oneshot(
            request("POST", path, "a")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(full_note))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let stored: String = sqlx::query_scalar("SELECT body FROM pd_weekly_notes WHERE account_id=$1")
        .bind(id(1))
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(stored, format!("x{}", "\n".repeat(3999)));
    let response = app
        .clone()
        .oneshot(
            request("POST", path, "a")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={}&body=", "c".repeat(64))))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let response = app
        .clone()
        .oneshot(request("GET", &format!("{export}?id={note}"), "a").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let mut statuses = Vec::new();
    for _ in 0..21 {
        let response = app
            .clone()
            .oneshot(request("GET", &export, "a").body(Body::empty())?)
            .await?;
        statuses.push(response.status());
    }
    assert!(statuses.contains(&StatusCode::TOO_MANY_REQUESTS));
    let other = app
        .oneshot(request("GET", &export, "b").body(Body::empty())?)
        .await?;
    assert_eq!(other.status(), StatusCode::OK);
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_notes_follow_account_lifecycle() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (service, _) = db.service();
    let week = Week::closed(START, NOW)?;
    service.save_weekly_note(id(1), week, "First note").await?;
    service.save_weekly_note(id(2), week, "Second note").await?;
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await?;

    assert!(service.weekly_note(id(1), week).await?.is_none());
    let remaining = service
        .weekly_note(id(2), week)
        .await?
        .ok_or("missing note")?;
    assert_eq!(remaining.body, "Second note");
    db.close().await
}

#[tokio::test]
async fn postgres_configured_reports_and_notes_follow_current_journal() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let week = now - (now - 345600).rem_euclid(604800) - 604800;
    let report = format!("/en/account/journal/reports?week={week}");
    let session_note = format!(
        "/en/account/journal/reports/notes?kind=session&id={}",
        id(3)
    );
    let character_note = format!(
        "/en/account/journal/reports/notes?kind=character&id={}",
        id(5)
    );
    let export = "/en/account/journal/reports/notes/export";
    seed_report_journal(&db.pool, week, now).await?;

    let disabled = http::configured_router_from(db.pool.clone(), |_| None);
    assert_eq!(
        journal_request(&disabled, &report, "a", None).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let configured = |delivery: Option<&str>| {
        http::configured_router_from(db.pool.clone(), |key| match key {
            "OTERYN_JOURNAL_REPORTS_ENABLED" => Some("true".into()),
            "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY" => Some("game.test".into()),
            weekly::DELIVERY_MODE_ENV => delivery.map(str::to_owned),
            _ => None,
        })
    };
    let app = configured(None);
    let smtp = configured(Some("smtp"));
    for (format, expected) in [
        ("html", None),
        ("csv&dataset=drops", Some("item:ruby")),
        ("json", Some("\"experience_gained\":\"100\"")),
    ] {
        let (status, body) =
            journal_request(&app, &format!("{report}&format={format}"), "a", None).await?;
        assert_eq!(status, StatusCode::OK, "qualified owner: {format}");
        if let Some(expected) = expected {
            assert!(body.contains(expected));
        }
    }
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(id(2)).execute(&db.pool).await?;
    let (status, foreign) =
        journal_request(&app, &format!("{report}&format=json"), "b", None).await?;
    assert_ne!(status, StatusCode::OK);
    assert!(!foreign.contains("item:ruby"));

    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled) VALUES($1,'news',true)")
        .bind(id(1)).execute(&db.pool).await?;
    let (service, _) = db.service();
    let csrf = format!("_csrf={}", "c".repeat(64));
    let opt_in = format!("{csrf}&enabled=true");
    let malformed = format!("{opt_in}&enabled=true");
    for (lang, opt_in_label, opt_out_label) in [
        (
            "en",
            "Email me a link to my weekly report",
            "Stop weekly report emails",
        ),
        (
            "pl",
            "Wyślij mi link do raportu tygodniowego",
            "Zrezygnuj z e-maili z raportem tygodniowym",
        ),
    ] {
        let page = format!("/{lang}/account/journal/reports?week={week}");
        let email = format!("/{lang}/account/journal/reports/email");

        assert_eq!(
            journal_request(&app, &email, "a", Some(&opt_in)).await?.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(!service.email_enabled(id(1)).await?);
        let (status, html) = journal_request(&app, &page, "a", None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains(r#"action="reports/email""#), "{lang}");

        let (status, html) = journal_request(&smtp, &page, "a", None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(opt_in_label));
        for (body, status) in [
            ("_csrf=wrong&enabled=true", StatusCode::FORBIDDEN),
            (malformed.as_str(), StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            assert_eq!(
                journal_request(&smtp, &email, "a", Some(body)).await?.0,
                status
            );
        }
        assert!(!service.email_enabled(id(1)).await?);
        assert_eq!(
            journal_request(&smtp, &email, "a", Some(&opt_in)).await?.0,
            StatusCode::NO_CONTENT
        );
        assert!(service.email_enabled(id(1)).await?);

        let (status, html) = journal_request(&app, &page, "a", None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(r#"action="reports/email""#));
        assert!(html.contains(opt_out_label));
        assert!(!html.contains(r#"name="enabled""#));
        assert_eq!(
            journal_request(&app, &email, "a", Some("_csrf=wrong"))
                .await?
                .0,
            StatusCode::FORBIDDEN
        );
        assert!(service.email_enabled(id(1)).await?);
        assert_eq!(
            journal_request(&app, &email, "a", Some(&csrf)).await?.0,
            StatusCode::NO_CONTENT
        );
        assert!(!service.email_enabled(id(1)).await?);
    }

    let form = format!("_csrf={}&body=journal-note", "c".repeat(64));
    for note in [&session_note, &character_note] {
        assert_eq!(
            journal_request(&app, note, "a", Some(&form)).await?.0,
            StatusCode::NO_CONTENT
        );
        assert!(
            journal_request(&app, note, "a", None)
                .await?
                .1
                .contains("journal-note")
        );
        for body in [None, Some(form.as_str())] {
            assert_eq!(
                journal_request(&app, note, "b", body).await?.0,
                StatusCode::NOT_FOUND
            );
        }
    }

    let (status, notes) = journal_request(&app, export, "a", None).await?;
    assert_eq!(status, StatusCode::OK);
    let notes: Vec<serde_json::Value> = serde_json::from_str(&notes)?;
    assert_eq!(notes.len(), 2);
    assert!(notes.iter().all(|note| note["body"] == "journal-note"));

    for (encoded, expected) in [
        ("first%0D%0Asecond", StatusCode::NO_CONTENT),
        ("first%0Dsecond", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let multiline = format!("_csrf={}&body={encoded}", "c".repeat(64));
        assert_eq!(
            journal_request(&app, &session_note, "a", Some(&multiline))
                .await?
                .0,
            expected
        );
    }
    let (_, notes) = journal_request(&app, export, "a", None).await?;
    let notes: Vec<serde_json::Value> = serde_json::from_str(&notes)?;
    assert!(notes.iter().any(|note| note["body"] == "first\nsecond"));
    assert_eq!(
        journal_request(&app, &session_note, "a", Some(&form))
            .await?
            .0,
        StatusCode::NO_CONTENT
    );

    let refuse = || async {
        for note in [&session_note, &character_note] {
            assert_ne!(
                journal_request(&app, note, "a", Some(&form)).await?.0,
                StatusCode::NO_CONTENT
            );
            assert!(
                !journal_request(&app, note, "a", None)
                    .await?
                    .1
                    .contains("journal-note")
            );
        }
        assert!(
            !journal_request(&app, export, "a", None)
                .await?
                .1
                .contains("journal-note")
        );
        let (status, body) =
            journal_request(&app, &format!("{report}&format=json"), "a", None).await?;
        assert_ne!(status, StatusCode::OK);
        assert!(!body.contains("item:ruby"));
        Ok::<_, Box<dyn std::error::Error>>(())
    };

    sqlx::query("UPDATE pd_g9_records SET expires_at=$1")
        .bind(now)
        .execute(&db.pool)
        .await?;
    refuse().await?;
    sqlx::query("UPDATE pd_g9_records SET expires_at=$1")
        .bind(week + 70 + 90 * 86400)
        .execute(&db.pool)
        .await?;

    sqlx::query("UPDATE pd_g9_streams SET applied_through=1")
        .execute(&db.pool)
        .await?;
    refuse().await?;
    sqlx::query("UPDATE pd_g9_streams SET applied_through=2")
        .execute(&db.pool)
        .await?;

    sqlx::query("INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation,acknowledged_at) VALUES($1,'{}','00000000000000000002',now())")
        .bind(id(10)).execute(&db.pool).await?;
    refuse().await?;
    sqlx::query("DELETE FROM character_restore_notices")
        .execute(&db.pool)
        .await?;

    let mut erasure = db.pool.begin().await?;
    crate::store::lock_account(&mut erasure, &id(1).to_string()).await?;
    let erasure_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *erasure)
        .await?;
    let overwrite = format!("_csrf={}&body=late-write", "c".repeat(64));
    let (save, erased) = tokio::join!(
        journal_request(&app, &session_note, "a", Some(&overwrite)),
        async {
            // Advance erasure once the POST is waiting on the same account fence.
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                    )
                    .bind(erasure_pid).fetch_one(&db.pool).await?;
                    if waiting {
                        break Ok::<_, sqlx::Error>(());
                    }
                    tokio::task::yield_now().await;
                }
            }).await??;
            sqlx::query("INSERT INTO pd_erasure_jobs(account_id) VALUES($1::uuid::text)")
                .bind(id(1))
                .execute(&mut *erasure)
                .await?;
            erasure.commit().await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        }
    );
    erased?;
    assert_eq!(save?.0, StatusCode::NOT_FOUND);
    let body: String = sqlx::query_scalar("SELECT body FROM pd_report_notes WHERE target_id=$1")
        .bind(id(3))
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(body, "journal-note");
    refuse().await?;
    sqlx::query("DELETE FROM pd_erasure_jobs")
        .execute(&db.pool)
        .await?;

    let receipt = serde_json::json!({
        "outcome":"COMMITTED","result_code":"CHAR_CMD_OK","from_account_id":id(1),"to_account_id":id(2),"character_id":id(5),
        "character_revision":"2","from_projection_revision":"1","to_projection_revision":"1",
        "projection_epoch":"1","recovery_generation":"1","decided_at":now.to_string()
    }).to_string();
    sqlx::query("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json,receipt_json,state) VALUES($1,$1,$1::uuid::text,'TransferCharacterOwnership',$2,$3,json_build_object('character_id',$4::uuid)::text,'',$5,'TERMINAL')")
        .bind(id(11)).bind(id(1)).bind(id(2)).bind(id(5)).bind(receipt).execute(&db.pool).await?;
    sqlx::query("UPDATE account_characters SET account_id=$1 WHERE character_id=$2")
        .bind(id(2))
        .bind(id(5))
        .execute(&db.pool)
        .await?;
    sqlx::query("DELETE FROM pd_erasure_jobs")
        .execute(&db.pool)
        .await?;
    refuse().await?;
    db.close().await
}

async fn seed_report_journal(pool: &PgPool, week: i64, now: i64) -> TestResult {
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='fixture',complete_through=$1,observed_at=$1 WHERE id=1")
        .bind(now).execute(pool).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'fixture','1','1',$3,decode(repeat('00',32),'hex')),($2,'fixture','1','1',$3,decode(repeat('00',32),'hex'))")
        .bind(id(1)).bind(id(2)).bind(now).execute(pool).await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Report Fixture','AVAILABLE')")
        .bind(id(1)).bind(id(5)).bind(id(6)).execute(pool).await?;
    sqlx::query("INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at) VALUES($1,$2,$3,1,1,1,1,1,to_timestamp($4))")
        .bind(id(5)).bind(id(1)).bind(id(6)).bind(week).execute(pool).await?;
    sqlx::query("INSERT INTO pd_g9_streams(source_authority,account_id,stream_generation,admitted,highest_seen,stored_through,applied_through) VALUES('game.test',$1,$2,true,2,2,2)")
        .bind(id(1)).bind(id(9)).execute(pool).await?;
    let contract = include_str!(
        "../../../../docs/contracts/OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md"
    );
    use sha2::{Digest, Sha256};
    for (idx, kind) in ["HUNT_SEGMENT", "RARE_DROP"].into_iter().enumerate() {
        let bytes = contract
            .lines()
            .find(|line| {
                line.starts_with('{') && line.contains(&format!("\"record_kind\":\"{kind}\""))
            })
            .ok_or("missing G-9 golden record")?
            .replace(&id(2).to_string(), &id(1).to_string())
            .replacen(&id(1).to_string(), &id(9).to_string(), 1)
            .replace("1793836800", &(week + 10).to_string())
            .replace("1793836830", &(week + 40).to_string())
            .replace("1793836860", &(week + 70).to_string())
            .into_bytes();
        let envelope: serde_json::Value = serde_json::from_slice(&bytes)?;
        let business_id = if idx == 0 { id(4) } else { id(8) };
        sqlx::query("INSERT INTO pd_g9_records(source_authority,account_id,stream_generation,source_revision,record_kind,session_id,segment_id,business_id,segment_index,character_id,digest,canonical_bytes,record,resolved,expires_at) VALUES('game.test',$1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,true,$13)")
            .bind(id(1)).bind(id(9)).bind(idx as i64 + 1).bind(kind).bind(id(3)).bind(id(4))
            .bind(business_id).bind((idx == 0).then_some(0_i32)).bind(id(5))
            .bind(Sha256::digest(&bytes).to_vec()).bind(bytes).bind(&envelope["record"])
            .bind(week + 70 + 90 * 86400).execute(pool).await?;
    }
    Ok(())
}

fn recent_week() -> i64 {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    now - (now - 345600).rem_euclid(604800) - 604800
}

fn configured_reports(pool: &PgPool, delivery: bool) -> axum::Router {
    http::configured_router_from(pool.clone(), |key| match key {
        "OTERYN_JOURNAL_REPORTS_ENABLED" => Some("true".into()),
        "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY" => Some("game.test".into()),
        weekly::DELIVERY_MODE_ENV if delivery => Some("smtp".into()),
        _ => None,
    })
}

#[tokio::test]
async fn postgres_report_interval_keeps_unrelated_pending_and_party_sessions_out() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let week = recent_week();
    let end = week + 604800;
    seed_report_journal(
        &db.pool,
        week,
        time::OffsetDateTime::now_utc().unix_timestamp(),
    )
    .await?;
    let app = configured_reports(&db.pool, false);
    let party: serde_json::Value = serde_json::from_str(
        r#"{"party_id":"019a5000-0000-7000-8000-000000000010","members":[{"member_slot":0,"is_subject":true,"active_seconds":"60"},{"member_slot":1,"is_subject":false,"active_seconds":"60"}],"loot":[{"member_slot":0,"item_key":"item:ruby","quantity":"1"}]}"#,
    )?;
    // Retained, complete party session plus a newer, unresolved session.
    for (revision, session, segment, start, party, resolved) in [
        (3_i64, id(11), id(12), week + 10, party, true),
        (4, id(13), id(14), end, serde_json::Value::Null, false),
    ] {
        sqlx::query(
            "INSERT INTO pd_g9_records(source_authority,account_id,stream_generation,source_revision,record_kind,session_id,segment_id,business_id,segment_index,character_id,digest,canonical_bytes,record,resolved,expires_at)
             SELECT source_authority,account_id,stream_generation,$1,record_kind,$2,$3,$3,segment_index,character_id,digest,canonical_bytes,
                    record || jsonb_build_object('session_id',$2::uuid,'segment_id',$3::uuid,'started_at',$4::bigint::text,'ended_at',($4::bigint+60)::text,'rare_drop_count',0,'party',$5::jsonb),$6,expires_at
             FROM pd_g9_records WHERE source_revision=1",
        )
        .bind(revision).bind(session).bind(segment).bind(start).bind(party).bind(resolved)
        .execute(&db.pool).await?;
    }
    sqlx::query("UPDATE pd_g9_streams SET highest_seen=4,stored_through=4,applied_through=3")
        .execute(&db.pool)
        .await?;
    for lang in ["pl", "en"] {
        for format in ["html", "json", "csv&dataset=sessions", "csv&dataset=drops"] {
            let path = format!("/{lang}/account/journal/reports?week={week}&format={format}");
            let (status, body) = journal_request(&app, &path, "a", None).await?;
            assert_eq!(status, StatusCode::OK, "{lang} {format}");
            assert!(!body.contains(&id(11).to_string()));
            assert!(!body.contains(&id(13).to_string()));
            assert!(body.contains(&id(3).to_string()));
        }
        let path = format!(
            "/{lang}/account/journal/reports/notes?kind=session&id={}",
            id(11)
        );
        for form in [None, Some(format!("_csrf={}&body=party", "c".repeat(64)))] {
            assert_eq!(
                journal_request(&app, &path, "a", form.as_deref()).await?.0,
                StatusCode::NOT_FOUND
            );
        }
    }
    let path = format!("/en/account/journal/reports?week={week}&format=json");
    // The newer unresolved session may have been stored before this week's
    // sealed drop. A fully stored prefix still proves the selected session.
    sqlx::query("UPDATE pd_g9_records SET source_revision=5 WHERE source_revision=2")
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE pd_g9_streams SET highest_seen=5,stored_through=5")
        .execute(&db.pool)
        .await?;
    // Fill revision 2 with a second, resolved segment of the out-of-scope party
    // session. Make it solo to prove that a mixed session is omitted as a whole.
    sqlx::query(
        "INSERT INTO pd_g9_records(source_authority,account_id,stream_generation,source_revision,record_kind,session_id,segment_id,business_id,segment_index,character_id,digest,canonical_bytes,record,resolved,expires_at)
         SELECT source_authority,account_id,stream_generation,2,record_kind,session_id,$1,$1,1,character_id,digest,canonical_bytes,
                record || jsonb_build_object('segment_id',$1::uuid,'segment_index',1,'started_at',($2::bigint+70)::text,'ended_at',($2::bigint+130)::text,'party',NULL),true,expires_at
         FROM pd_g9_records WHERE source_revision=3",
    )
    .bind(id(15)).bind(week).execute(&db.pool).await?;
    sqlx::query("UPDATE pd_g9_records SET record=record || jsonb_build_object('final_segment',false) WHERE source_revision=3")
        .execute(&db.pool).await?;
    let (status, json) = journal_request(&app, &path, "a", None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&json)?["session_count"],
        1
    );
    let note = format!(
        "/en/account/journal/reports/notes?kind=session&id={}",
        id(3)
    );
    assert_eq!(
        journal_request(&app, &note, "a", None).await?.0,
        StatusCode::OK
    );
    assert_eq!(
        journal_request(&app, &note, "b", None).await?.0,
        StatusCode::NOT_FOUND
    );
    sqlx::query("UPDATE pd_g9_streams SET highest_seen=6")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        journal_request(&app, &path, "a", None).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    sqlx::query("UPDATE pd_g9_streams SET highest_seen=5")
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE pd_g9_records SET record=record || jsonb_build_object('started_at',$1::bigint::text,'ended_at',($1::bigint+60)::text,'final_segment',false) WHERE source_revision=4")
        .bind(week+100).execute(&db.pool).await?;
    assert_eq!(
        journal_request(&app, &path, "a", None).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    sqlx::query("DELETE FROM pd_g9_records WHERE source_revision=4")
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE pd_g9_records SET source_revision=4 WHERE source_revision=5")
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE pd_g9_streams SET highest_seen=4,stored_through=4,applied_through=4")
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE pd_g9_records SET record=record || jsonb_build_object('experience_gained','01') WHERE source_revision=1")
        .execute(&db.pool).await?;
    assert_eq!(
        journal_request(&app, &path, "a", None).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        journal_request(&app, "/en/account/journal/reports?week=1", "a", None)
            .await?
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    db.close().await
}

#[tokio::test]
async fn postgres_missing_admission_renders_localized_weekly_notes_link() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let app = configured_reports(&db.pool, false);
    let week = recent_week();
    for (lang, unavailable, notes) in [
        (
            "en",
            "Weekly gameplay data is unavailable.",
            "Private weekly notes",
        ),
        (
            "pl",
            "Tygodniowe dane z gry są niedostępne.",
            "Prywatne notatki tygodniowe",
        ),
    ] {
        let path = format!("/{lang}/account/journal/reports");
        let (status, body) =
            journal_request(&app, &format!("{path}?week={week}"), "a", None).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains(unavailable));
        assert!(body.contains(notes));
        assert!(body.contains(&format!("reports/weekly-note?week={week}")));
        for format in ["json", "csv", "csv&dataset=drops"] {
            let (status, body) = journal_request(
                &app,
                &format!("{path}?week={week}&format={format}"),
                "a",
                None,
            )
            .await?;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(body.is_empty());
        }
        let note = format!("{path}/weekly-note?week={week}");
        let (status, body) = journal_request(&app, &note, "a", None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(r#"href="../reports""#));
        assert_eq!(
            journal_request(&app, &format!("{path}?week={week}"), "f", None)
                .await?
                .0,
            StatusCode::FORBIDDEN
        );
    }
    db.close().await
}

#[tokio::test]
async fn postgres_report_consent_without_coverage_requires_news_and_can_be_revoked() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let app = configured_reports(&db.pool, true);
    let off = configured_reports(&db.pool, false);
    let week = recent_week();
    let csrf = format!("_csrf={}&week={week}", "c".repeat(64));
    let enable = format!("{csrf}&enabled=true");
    let pool = &db.pool;
    let enabled = |account| async move {
        sqlx::query_scalar::<_, Option<bool>>(
            "SELECT (SELECT email_enabled FROM pd_report_preferences WHERE account_id=$1)",
        )
        .bind(account)
        .fetch_one(pool)
        .await
    };
    for (lang, hint, active, stop) in [
        (
            "en",
            "Turn on News emails",
            "Weekly report emails are enabled.",
            "Stop weekly report emails",
        ),
        (
            "pl",
            "Włącz e-maile z aktualnościami",
            "E-maile z raportem tygodniowym są włączone.",
            "Zrezygnuj z e-maili z raportem tygodniowym",
        ),
    ] {
        sqlx::query("DELETE FROM account_notification_prefs")
            .execute(&db.pool)
            .await?;
        let path = format!("/{lang}/account/journal/reports");
        let page = format!("{path}?week={week}");
        let email = format!("{path}/email");
        let (status, html) = journal_request(&app, &page, "a", None).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(html.contains(hint));
        assert!(html.contains(r#"href="../notifications""#));
        assert!(!html.contains(r#"name="enabled""#));
        let (status, body) = journal_request(&app, &email, "a", Some(&enable)).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body.contains(hint));
        assert!(!enabled(id(1)).await?.unwrap_or(false));

        sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled) VALUES($1,'news',true)")
            .bind(id(1)).execute(&db.pool).await?;
        assert_eq!(
            journal_request(&app, &email, "a", Some(&enable)).await?.0,
            StatusCode::SEE_OTHER
        );
        assert_eq!(enabled(id(1)).await?, Some(true));
        assert!(
            journal_request(&app, &page, "a", None)
                .await?
                .1
                .contains(active)
        );
        for body in [
            format!("_csrf=wrong&week={week}"),
            format!("{csrf}&enabled=invalid"),
        ] {
            let status = journal_request(&app, &email, "a", Some(&body)).await?.0;
            assert!(matches!(
                status,
                StatusCode::FORBIDDEN | StatusCode::UNPROCESSABLE_ENTITY
            ));
        }
        assert_eq!(enabled(id(1)).await?, Some(true));
        assert_ne!(enabled(id(2)).await?, Some(true));

        sqlx::query("UPDATE account_notification_prefs SET email_enabled=false")
            .execute(&db.pool)
            .await?;
        assert!(
            journal_request(&app, &page, "a", None)
                .await?
                .1
                .contains(stop)
        );
        assert!(
            journal_request(&off, &page, "a", None)
                .await?
                .1
                .contains(stop)
        );
        assert_eq!(
            journal_request(&off, &email, "a", Some(&csrf)).await?.0,
            StatusCode::SEE_OTHER
        );
        assert_eq!(enabled(id(1)).await?, Some(false));
        assert!(
            !journal_request(&off, &page, "a", None)
                .await?
                .1
                .contains("reports/email")
        );
    }
    let mut tx = db.pool.begin().await?;
    sqlx::query("INSERT INTO pd_report_deliveries(account_id,week_start) VALUES($1,$2)")
        .bind(id(1))
        .bind(week)
        .execute(&mut *tx)
        .await?;
    oteryn_db::outbox::enqueue(
        &mut tx,
        weekly::DELIVERY_JOB,
        "{}",
        &format!("{}:{week}", id(1)),
        time::OffsetDateTime::now_utc(),
        5,
    )
    .await?;
    tx.commit().await?;
    for (state, en, pl) in [
        (
            None,
            "This week’s email is queued.",
            "E-mail za ten tydzień oczekuje na wysłanie.",
        ),
        (
            Some("uncertain"),
            "Delivery of this week’s email could not be confirmed.",
            "Nie udało się potwierdzić dostarczenia e-maila za ten tydzień.",
        ),
        (
            Some("sent"),
            "The mail server accepted this week’s email.",
            "Serwer pocztowy przyjął e-mail za ten tydzień.",
        ),
    ] {
        sqlx::query("UPDATE pd_report_deliveries SET smtp_state=$1 WHERE account_id=$2")
            .bind(state)
            .bind(id(1))
            .execute(&db.pool)
            .await?;
        for (lang, text) in [("en", en), ("pl", pl)] {
            let uri = format!("/{lang}/account/journal/reports?week={week}");
            assert!(
                journal_request(&app, &uri, "a", None)
                    .await?
                    .1
                    .contains(text)
            );
            assert!(
                !journal_request(&app, &uri, "b", None)
                    .await?
                    .1
                    .contains(text)
            );
        }
    }
    db.close().await
}

async fn journal_request(
    app: &axum::Router,
    uri: &str,
    token: &str,
    form: Option<&str>,
) -> std::result::Result<(StatusCode, String), Box<dyn std::error::Error>> {
    let mut request = Request::builder().uri(uri).header(
        header::COOKIE,
        format!("__Host-oteryn_session={}", token.repeat(64)),
    );
    let body = if let Some(form) = form {
        request = request
            .method("POST")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        Body::from(form.to_owned())
    } else {
        Body::empty()
    };
    let response = app.clone().oneshot(request.body(body)?).await?;
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    Ok((
        response.status(),
        String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?,
    ))
}
