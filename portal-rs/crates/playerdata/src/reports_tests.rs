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
    unavailable: std::sync::atomic::AtomicBool,
}
impl JournalSource for Source {
    fn snapshot(&self, account: Uuid, week: Week) -> SourceFuture<'_, Snapshot> {
        Box::pin(async move {
            if account != self.owner || self.deny.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::Denied);
            }
            if self.unavailable.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::Unavailable);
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
    let mut partial = snapshot(id(1));
    partial.complete = false;
    partial.covered_end = week.start;
    assert!(!build(id(1), week, partial)?.complete);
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
        let enabled = render::weekly(
            locale,
            &report,
            render::Preferences::new(locale, "token", true, false)?,
        )?;
        assert!(!enabled.contains("604800"));
        assert!(enabled.contains("action=\"reports/email\""));
        assert!(enabled.contains(&render::message(locale, "optin")?));
        let subscribed = render::weekly(
            locale,
            &report,
            render::Preferences::new(locale, "token", false, true)?,
        )?;
        assert!(subscribed.contains(&render::message(locale, "optout")?));
        assert!(!subscribed.contains(&render::message(locale, "optin")?));
        let unsubscribed = render::weekly(
            locale,
            &report,
            render::Preferences::new(locale, "token", false, false)?,
        )?;
        assert!(!unsubscribed.contains("reports/email"));
        if let Ok(directory) = std::env::var("PORTAL_REPORTS_RENDER_DIR") {
            std::fs::write(format!("{directory}/week-{}.html", locale.code()), enabled)?;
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
        Self::migrated(None).await
    }

    async fn migrated(
        version: Option<i64>,
    ) -> std::result::Result<Option<Self>, Box<dyn std::error::Error>> {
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
        if let Some(version) = version {
            oteryn_db::MIGRATOR.run_to(version, &pool).await?;
        } else {
            oteryn_db::migrate(&pool).await?;
        }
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
            unavailable: false.into(),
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
#[tokio::test]
async fn postgres_optional_email_deduplicates_and_denies_unknown_owner() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (service, source) = db.service();
    assert!(!service.email_week(id(1), START, NOW).await?);
    service.email_preference(id(1), true).await?;
    assert!(!service.email_week(id(1), START, NOW).await?);
    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled) VALUES($1,'news',true,false)")
        .bind(id(1)).execute(&db.pool).await?;
    assert!(service.email_week(id(1), START, NOW).await?);
    assert!(!service.email_week(id(1), START, NOW).await?);
    let (count, body): (i64, String) =
        sqlx::query_as("SELECT count(*) OVER(),payload::text FROM outbox WHERE kind='journal.weekly-email.deliver' AND payload->>'account_id'=$1::uuid::text")
            .bind(id(1))
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(count, 1);
    assert!(!body.contains("9223372036854775807"));
    assert!(!body.contains("item:ruby"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body)?,
        serde_json::json!({"account_id": id(1), "week_start": START})
    );
    source.deny.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(service.email_week(id(1), START, NOW).await.is_err());
    db.close().await
}

#[tokio::test]
async fn postgres_email_week_one_connection() -> TestResult {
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
    service.email_preference(id(1), true).await?;
    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled) VALUES($1,'news',true,false)").bind(id(1)).execute(&pool).await?;
    assert!(service.email_week(id(1), START, NOW).await?);
    assert!(!service.email_week(id(1), START, NOW).await?);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM outbox WHERE kind='journal.weekly-email.deliver' AND payload->>'account_id'=$1::uuid::text")
        .bind(id(1))
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);
    pool.close().await;
    db.close().await?;
    eprintln!(
        "PG postgres_email_week_one_connection {:?}",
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
    }
    let saved = app
        .clone()
        .oneshot(request("GET", path, "a").body(Body::empty())?)
        .await?;
    let saved = to_bytes(saved.into_body(), 65536).await?;
    let saved = std::str::from_utf8(&saved)?;
    assert!(!saved.contains("href=\"../reports"));
    assert!(saved.contains("private &lt;note&gt;") || saved.contains("private &#60;note&#62;"));
    assert!(!saved.contains("private <note>"));
    let older = format!("?week={START}");
    let english = format!("{path}{older}");
    let polish = format!("/pl/account/journal/reports/weekly-note{older}");
    let with_chrome = app.clone().layer(axum::middleware::from_fn_with_state(
        oteryn_web::chrome::Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: oteryn_web::session::SessionLayer::new(db.pool.clone()),
        },
        oteryn_web::chrome::middleware,
    ));
    for (from, to, other) in [(&english, &polish, "pl"), (&polish, &english, "en")] {
        let response = with_chrome
            .clone()
            .oneshot(request("GET", from, "a").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 100_000).await?;
        let html = std::str::from_utf8(&body)?;
        assert!(html.contains(&format!(r#"href="{to}" lang="{other}" hreflang="{other}""#)));
        assert!(html.contains(&format!(r#"action="{older}""#)));
    }
    let anonymous = app
        .clone()
        .oneshot(Request::get(&english).body(Body::empty())?)
        .await?;
    assert_eq!(anonymous.status(), StatusCode::FORBIDDEN);
    assert!(
        anonymous
            .extensions()
            .get::<oteryn_web::chrome::AlternateUrl>()
            .is_none()
    );
    let invalid_week = app
        .clone()
        .oneshot(request("GET", &format!("{path}?week=1"), "a").body(Body::empty())?)
        .await?;
    assert_eq!(invalid_week.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        invalid_week
            .extensions()
            .get::<oteryn_web::chrome::AlternateUrl>()
            .is_none()
    );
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
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='fixture',complete_through=$1,observed_at=$1 WHERE id=1")
        .bind(now).execute(&db.pool).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'fixture','1','1',$3,decode(repeat('00',32),'hex')),($2,'fixture','1','1',$3,decode(repeat('00',32),'hex'))")
        .bind(id(1)).bind(id(2)).bind(now).execute(&db.pool).await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Report Fixture','AVAILABLE')")
        .bind(id(1)).bind(id(5)).bind(id(6)).execute(&db.pool).await?;
    sqlx::query("INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at) VALUES($1,$2,$3,1,1,1,1,1,to_timestamp($4))")
        .bind(id(5)).bind(id(1)).bind(id(6)).bind(week).execute(&db.pool).await?;
    sqlx::query("INSERT INTO pd_g9_streams(source_authority,account_id,stream_generation,admitted,highest_seen,stored_through,applied_through) VALUES('game.test',$1,$2,true,2,2,2)")
        .bind(id(1)).bind(id(9)).execute(&db.pool).await?;
    let sunday = week + 6 * 86400;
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
            .replace("1793836800", &(sunday + 10).to_string())
            .replace("1793836830", &(sunday + 40).to_string())
            .replace("1793836860", &(sunday + 70).to_string())
            .into_bytes();
        let envelope: serde_json::Value = serde_json::from_slice(&bytes)?;
        let business_id = if idx == 0 { id(4) } else { id(8) };
        sqlx::query("INSERT INTO pd_g9_records(source_authority,account_id,stream_generation,source_revision,record_kind,session_id,segment_id,business_id,segment_index,character_id,digest,canonical_bytes,record,resolved,expires_at) VALUES('game.test',$1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,true,$13)")
            .bind(id(1)).bind(id(9)).bind(idx as i64 + 1).bind(kind).bind(id(3)).bind(id(4))
            .bind(business_id).bind((idx == 0).then_some(0_i32)).bind(id(5))
            .bind(Sha256::digest(&bytes).to_vec()).bind(bytes).bind(&envelope["record"])
            .bind(sunday + 70 + 90 * 86400).execute(&db.pool).await?;
    }

    let disabled = http::configured_router_from(db.pool.clone(), |_| None);
    assert_eq!(
        journal_request(&disabled, &report, "a", None).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let configured = |delivery_mode: Option<&str>| {
        http::configured_router_from(db.pool.clone(), |key| match key {
            "OTERYN_JOURNAL_REPORTS_ENABLED" => Some("true".into()),
            "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY" => Some("game.test".into()),
            weekly::DELIVERY_MODE_ENV => delivery_mode.map(str::to_owned),
            _ => None,
        })
    };
    let app = configured(None);
    let smtp = configured(Some("smtp"));
    let preference = "/en/account/journal/reports/email";
    let csrf = format!("_csrf={}", "c".repeat(64));
    let opt_in = format!("{csrf}&enabled=true");
    for unavailable in [&app, &configured(Some("true"))] {
        assert_eq!(
            journal_request(unavailable, preference, "a", Some(&opt_in))
                .await?
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        for lang in ["en", "pl"] {
            let path = report.replace("/en/", &format!("/{lang}/"));
            let (status, body) = journal_request(unavailable, &path, "a", None).await?;
            assert_eq!(status, StatusCode::OK);
            assert!(!body.contains("action=\"reports/email\""));
        }
    }
    for (body, expected) in [
        ("enabled=true", StatusCode::FORBIDDEN),
        (
            &format!("{csrf}&enabled=no"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            journal_request(&smtp, preference, "a", Some(body)).await?.0,
            expected
        );
    }
    let (service, _) = db.service();
    assert!(!service.email_enabled(id(1)).await?);
    assert_eq!(
        journal_request(&smtp, preference, "a", Some(&opt_in))
            .await?
            .0,
        StatusCode::NO_CONTENT
    );
    assert!(service.email_enabled(id(1)).await?);
    for lang in ["en", "pl"] {
        let path = report.replace("/en/", &format!("/{lang}/"));
        let (status, body) = journal_request(&smtp, &path, "a", None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("action=\"reports/email\""));
        assert!(body.contains("name=\"enabled\" value=\"true\" checked"));
    }
    assert_eq!(
        journal_request(&app, preference, "a", Some(&csrf)).await?.0,
        StatusCode::NO_CONTENT
    );
    assert!(!service.email_enabled(id(1)).await?);

    for (format, expected) in [
        ("html", "Partial report"),
        ("csv&dataset=sessions", "\"partial_prefix\""),
        ("csv&dataset=drops", "\"partial_prefix\""),
        ("json", "\"complete\":false"),
    ] {
        let (status, body) =
            journal_request(&app, &format!("{report}&format={format}"), "a", None).await?;
        assert_eq!(status, StatusCode::OK, "qualified owner: {format}");
        assert!(body.contains(expected));
        if format == "csv&dataset=drops" {
            assert!(body.contains("item:ruby"));
        }
        if format == "json" {
            assert!(body.contains("\"experience_gained\":\"100\""));
        }
    }
    assert!(
        journal_request(&app, &report.replace("/en/", "/pl/"), "a", None)
            .await?
            .1
            .contains("Raport częściowy")
    );
    sqlx::query(
        "INSERT INTO account_notification_prefs(account_id,category,email_enabled)
         VALUES($1,'news',true)",
    )
    .bind(id(1))
    .execute(&db.pool)
    .await?;
    let email_app = http::configured_router_from(db.pool.clone(), |key| match key {
        "OTERYN_JOURNAL_REPORTS_ENABLED" => Some("true".into()),
        "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY" => Some("game.test".into()),
        weekly::DELIVERY_MODE_ENV => Some("smtp".into()),
        _ => None,
    });
    let (preferences, _) = db.service();
    let csrf = format!("_csrf={}", "c".repeat(64));
    let opt_in = format!("{csrf}&enabled=true");
    for lang in ["pl", "en"] {
        let page = report.replacen("/en/", &format!("/{lang}/"), 1);
        let path = format!("/{lang}/account/journal/reports/email");
        let (status, body) = journal_request(&app, &page, "a", None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("reports/email"));
        assert_eq!(
            journal_request(&app, &path, "a", Some(&opt_in)).await?.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(!preferences.email_enabled(id(1)).await?);

        let (status, body) = journal_request(&email_app, &page, "a", None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("name=\"enabled\""));
        for (input, expected) in [
            ("_csrf=wrong&enabled=true", StatusCode::FORBIDDEN),
            (
                &format!("{csrf}&enabled=invalid"),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (opt_in.as_str(), StatusCode::NO_CONTENT),
        ] {
            assert_eq!(
                journal_request(&email_app, &path, "a", Some(input))
                    .await?
                    .0,
                expected
            );
            assert_eq!(
                preferences.email_enabled(id(1)).await?,
                expected == StatusCode::NO_CONTENT
            );
        }

        let (status, body) = journal_request(&app, &page, "a", None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("reports/email"));
        assert!(!body.contains("name=\"enabled\""));
        assert!(preferences.email_enabled(id(1)).await?);
        assert_eq!(
            journal_request(&app, &path, "a", Some(&csrf)).await?.0,
            StatusCode::NO_CONTENT
        );
        assert!(!preferences.email_enabled(id(1)).await?);
    }

    let reports = Reports::with_session_source(
        db.pool.clone(),
        Flags {
            enabled: true,
            weekly_email: true,
        },
        |key| (key == "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY").then(|| "game.test".into()),
    );
    reports.email_preference(id(1), true).await?;
    assert_eq!(
        reports.email_week(id(1), week, now).await,
        Err(Error::Unavailable)
    );
    let worker = weekly::WeeklyEmail::new(
        reports,
        Arc::new(oteryn_notify::CaptureSender::default()),
        oteryn_notify::Unsubscribe::new(
            vec![7; 32],
            "https://portal.example.invalid/unsubscribe".into(),
        )
        .map_err(|error| error.to_string())?,
        "https://portal.example.invalid".into(),
    )?;
    oteryn_db::outbox::Cleanup::clean(&worker).await?;
    let deliveries: i64 = sqlx::query_scalar("SELECT count(*) FROM pd_report_deliveries")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(deliveries, 0);

    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
        SELECT $1,id FROM roles WHERE key='platform_admin'",
    )
    .bind(id(2))
    .execute(&db.pool)
    .await?;
    let (status, foreign) =
        journal_request(&app, &format!("{report}&format=json"), "b", None).await?;
    assert_ne!(status, StatusCode::OK);
    assert!(!foreign.contains("item:ruby"));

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

#[tokio::test]
async fn weekly_email_retries_unavailable_source_and_checks_consent_and_mail_locale() -> TestResult
{
    use oteryn_db::outbox::{self, Cleanup};
    use oteryn_notify::{Email, EmailSender, NotifyFuture, Unsubscribe};
    use std::sync::{Mutex, atomic::Ordering};

    #[derive(Debug, Default)]
    struct Sender(Mutex<Vec<(Uuid, String)>>);
    impl EmailSender for Sender {
        fn send<'a>(&'a self, email: &'a Email) -> NotifyFuture<'a, ()> {
            Box::pin(async move {
                self.0
                    .lock()
                    .map_err(|_| "mail capture unavailable")?
                    .push((email.id, email.text.clone()));
                Ok(())
            })
        }
    }

    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let (service, source) = db.service();
    service.email_preference(id(1), true).await?;
    sqlx::query(
        "INSERT INTO account_notification_prefs(account_id,category,email_enabled)
                 VALUES($1,'news',true)",
    )
    .bind(id(1))
    .execute(&db.pool)
    .await?;
    sqlx::query("UPDATE accounts SET mail_locale='pl' WHERE id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    let sender = Arc::new(Sender::default());
    let worker = weekly::WeeklyEmail::new(
        service,
        sender.clone(),
        Unsubscribe::new(
            vec![7; 32],
            "https://portal.example.invalid/unsubscribe".into(),
        )
        .map_err(|e| e.to_string())?,
        "https://portal.example.invalid".into(),
    )?;
    worker.clean().await?;
    let (job_id, max_attempts): (Uuid, i32) =
        sqlx::query_as("SELECT id,max_attempts FROM outbox WHERE kind=$1")
            .bind(weekly::DELIVERY_JOB)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(max_attempts, 5);

    let jobs = outbox::claim(&db.pool, 1, 60).await?;
    let [job] = jobs.as_slice() else {
        return Err("expected one weekly email claim".into());
    };
    assert_eq!(job.id, job_id);
    assert_eq!(job.attempts, 1);
    source.unavailable.store(true, Ordering::SeqCst);
    // The worker test covers acknowledging and reclaiming deferred deliveries.
    for _ in 0..max_attempts {
        assert_eq!(
            worker.deliver(job).await,
            Ok(weekly::Delivery::SourceUnavailable)
        );
    }
    source.unavailable.store(false, Ordering::SeqCst);
    worker.clean().await?;
    assert!(outbox::claim(&db.pool, 2, 60).await?.is_empty());
    source.deny.store(true, Ordering::SeqCst);
    assert_eq!(worker.deliver(job).await?, weekly::Delivery::Complete);
    source.deny.store(false, Ordering::SeqCst);
    sqlx::query("UPDATE account_notification_prefs SET email_enabled=false WHERE account_id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    assert_eq!(worker.deliver(job).await?, weekly::Delivery::Complete);
    assert!(
        sender
            .0
            .lock()
            .map_err(|_| "mail capture unavailable")?
            .is_empty()
    );

    sqlx::query("UPDATE account_notification_prefs SET email_enabled=true WHERE account_id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    assert_eq!(worker.deliver(job).await?, weekly::Delivery::Complete);
    assert!(outbox::finish(&db.pool, job, None, false).await?);
    let emails = sender
        .0
        .lock()
        .map_err(|_| "mail capture unavailable")?
        .clone();
    assert_eq!(emails.len(), 1);
    assert_eq!(emails[0].0, job_id);
    assert!(emails[0].1.contains("/pl/account/journal/reports"));
    let mut job = job.clone();
    job.payload = "{}".into();
    assert_eq!(worker.deliver(&job).await, Err(Error::Invalid));

    // An older delivery already outside its recovery window exhausts normally.
    let mut payload: serde_json::Value =
        sqlx::query_scalar("SELECT payload FROM outbox WHERE id=$1")
            .bind(job_id)
            .fetch_one(&db.pool)
            .await?;
    let earlier_week = payload["week_start"].as_i64().ok_or("missing week")? - 604800;
    payload["week_start"] = earlier_week.into();
    sqlx::query(
        "INSERT INTO pd_report_deliveries (account_id,week_start,created_at)
         VALUES ($1,$2,now()-interval '2 days')",
    )
    .bind(id(1))
    .bind(earlier_week)
    .execute(&db.pool)
    .await?;
    let aged_job: Uuid = sqlx::query_scalar(
        "INSERT INTO outbox (kind,payload,idempotency_key,created_at,attempts,max_attempts)
         VALUES ($1,$2,$3,now()-interval '2 days',4,5) RETURNING id",
    )
    .bind(weekly::DELIVERY_JOB)
    .bind(payload)
    .bind(format!("{}:{earlier_week}", id(1)))
    .fetch_one(&db.pool)
    .await?;
    source.unavailable.store(true, Ordering::SeqCst);
    let jobs = outbox::claim(&db.pool, 1, 60).await?;
    let [job] = jobs.as_slice() else {
        return Err("expected the aged weekly email job".into());
    };
    assert_eq!(job.id, aged_job);
    assert_eq!(worker.deliver(job).await, Err(Error::Unavailable));
    let retry_error = Error::Unavailable.to_string();
    assert!(outbox::finish(&db.pool, job, Some(&retry_error), false).await?);
    let state: String = sqlx::query_scalar("SELECT state FROM outbox WHERE id=$1")
        .bind(aged_job)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(state, "dead");
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_email_consent_survives_missing_source_and_delivery_shutdown() -> TestResult
{
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let configured = |delivery| {
        http::configured_router_from(db.pool.clone(), |key| match key {
            "OTERYN_JOURNAL_REPORTS_ENABLED" => Some("true".into()),
            "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY" => Some("game.test".into()),
            weekly::DELIVERY_MODE_ENV if delivery => Some("smtp".into()),
            _ => None,
        })
    };
    let on = configured(true);
    let off = configured(false);
    let csrf = format!("_csrf={}", "c".repeat(64));
    let opt_in = format!("{csrf}&enabled=true");
    let (preferences, _) = db.service();
    for lang in ["en", "pl"] {
        let page = format!("/{lang}/account/journal/reports");
        let post = format!("{page}/email");
        let (code, body) = journal_request(&on, &page, "a", None).await?;
        assert_eq!(
            code,
            if lang == "en" {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            }
        );
        assert!(body.contains(&render::message(Locale::parse(lang)?, "optin")?));
        for (actor, form, expected) in [
            ("d", opt_in.as_str(), StatusCode::FORBIDDEN),
            ("a", "_csrf=wrong&enabled=true", StatusCode::FORBIDDEN),
            ("a", opt_in.as_str(), StatusCode::NO_CONTENT),
        ] {
            assert_eq!(
                journal_request(&on, &post, actor, Some(form)).await?.0,
                expected
            );
            assert_eq!(
                preferences.email_enabled(id(1)).await?,
                expected == StatusCode::NO_CONTENT
            );
        }
        let (_, withdrawal) = journal_request(&off, &page, "a", None).await?;
        assert!(withdrawal.contains(&render::message(Locale::parse(lang)?, "optout")?));
        assert!(!withdrawal.contains("name=\"enabled\""));
        assert_eq!(
            journal_request(&off, &post, "a", Some(&opt_in)).await?.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(preferences.email_enabled(id(1)).await?);
        for _ in 0..2 {
            assert_eq!(
                journal_request(&off, &post, "a", Some(&csrf)).await?.0,
                StatusCode::NO_CONTENT
            );
        }
        assert!(!preferences.email_enabled(id(1)).await?);
        assert!(!preferences.email_enabled(id(2)).await?);
        assert!(
            !journal_request(&off, &page, "a", None)
                .await?
                .1
                .contains("reports/email")
        );

        // The next read has a valid stream but no retained sessions.
        if lang == "en" {
            sqlx::query(
                "INSERT INTO pd_g9_streams(source_authority,account_id,stream_generation,admitted)
                         VALUES('game.test',$1,$2,true)",
            )
            .bind(id(1))
            .bind(id(9))
            .execute(&db.pool)
            .await?;
        }
    }
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_smtp_handoff_survives_lost_ack_and_stale_lease() -> TestResult {
    use oteryn_db::outbox;
    use oteryn_notify::{CaptureSender, Unsubscribe};

    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let (reports, _) = db.service();
    reports.email_preference(id(1), true).await?;
    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled) VALUES($1,'news',true)")
        .bind(id(1)).execute(&db.pool).await?;
    let sender = Arc::new(CaptureSender::default());
    let worker = || {
        weekly::WeeklyEmail::new(
            reports.clone(),
            sender.clone(),
            Unsubscribe::new(
                vec![7; 32],
                "https://portal.example.invalid/unsubscribe".into(),
            )
            .map_err(|_| Error::Invalid)?,
            "https://portal.example.invalid".into(),
        )
    };
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let week = now - (now - 345600).rem_euclid(604800) - 604800;
    assert!(reports.email_week(id(1), week, now).await?);
    let expire = "UPDATE outbox SET leased_until=now()-interval '1 second' WHERE id=$1";
    let [stale] = outbox::claim(&db.pool, 1, 60)
        .await?
        .try_into()
        .map_err(|_| "one claim required")?;
    sqlx::query(expire).bind(stale.id).execute(&db.pool).await?;
    let [job] = outbox::claim(&db.pool, 1, 60)
        .await?
        .try_into()
        .map_err(|_| "one reclaim required")?;
    assert_eq!(worker()?.deliver(&stale).await?, weekly::Delivery::Complete);
    let reserved: bool =
        sqlx::query_scalar("SELECT send_started_at IS NOT NULL FROM pd_report_deliveries")
            .fetch_one(&db.pool)
            .await?;
    assert!(!reserved);
    let first = worker()?;
    // Even another invocation under the same lease cannot claim the SMTP call.
    let (a, b) = tokio::join!(first.deliver(&job), first.deliver(&job));
    assert_eq!(a?, weekly::Delivery::Complete);
    assert_eq!(b?, weekly::Delivery::Complete);
    assert_eq!(sender.emails.lock().map_err(|e| e.to_string())?.len(), 1);
    drop(first);

    // The SMTP call returned, but the worker died before acknowledging the job.
    sqlx::query(expire).bind(job.id).execute(&db.pool).await?;
    assert!(outbox::claim(&db.pool, 1, 60).await?.is_empty());
    assert!(!outbox::finish(&db.pool, &job, None, false).await?);
    assert_eq!(outbox::counts(&db.pool).await?.dead, 1);
    assert!(
        reports
            .email_week(id(1), week, now)
            .await
            .is_ok_and(|new| !new)
    );
    assert_eq!(worker()?.deliver(&job).await?, weekly::Delivery::Complete);
    assert_eq!(sender.emails.lock().map_err(|e| e.to_string())?.len(), 1);
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_smtp_migration_preserves_pristine_jobs_and_suppresses_legacy_replay()
-> TestResult {
    use oteryn_db::outbox;
    use oteryn_notify::{CaptureSender, Unsubscribe};

    let db = Database::migrated(Some(20261206103040))
        .await?
        .ok_or("PostgreSQL is required")?;
    let (reports, _) = db.service();
    reports.email_preference(id(1), true).await?;
    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled) VALUES($1,'news',true)")
        .bind(id(1)).execute(&db.pool).await?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let week = now - (now - 345600).rem_euclid(604800) - 604800;
    let mut ids = Vec::new();
    for (offset, state, attempts, untouched) in [
        (2, "running", 1, false),
        (1, "pending", 0, false),
        (0, "pending", 0, true),
    ] {
        let week = week - offset * 604800;
        sqlx::query("INSERT INTO pd_report_deliveries(account_id,week_start) VALUES($1,$2)")
            .bind(id(1))
            .bind(week)
            .execute(&db.pool)
            .await?;
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO outbox(kind,payload,idempotency_key,state,attempts,updated_at,leased_until)
             VALUES($1,$2,$3,$4,$5,
                    CASE WHEN $6 THEN now() ELSE now()-interval '1 minute' END,
                    CASE WHEN $4='running' THEN now()-interval '1 second' END) RETURNING id")
            .bind(weekly::DELIVERY_JOB)
            .bind(serde_json::json!({"account_id": id(1), "week_start": week}))
            .bind(format!("{}:{week}", id(1)))
            .bind(state).bind(attempts).bind(untouched)
            .fetch_one(&db.pool).await?;
        ids.push(id);
    }
    oteryn_db::migrate(&db.pool).await?;
    let recorded: Vec<bool> = sqlx::query_scalar(
        "SELECT send_started_at IS NOT NULL FROM pd_report_deliveries ORDER BY week_start",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(recorded, [true, true, false]);
    let sender = Arc::new(CaptureSender::default());
    let worker = weekly::WeeklyEmail::new(
        reports,
        sender.clone(),
        Unsubscribe::new(
            vec![7; 32],
            "https://portal.example.invalid/unsubscribe".into(),
        )
        .map_err(|error| error.to_string())?,
        "https://portal.example.invalid".into(),
    )?;
    let mut jobs = outbox::claim(&db.pool, 3, 60).await?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].id, ids[2]);
    for job in jobs.drain(..) {
        assert_eq!(worker.deliver(&job).await?, weekly::Delivery::Complete);
        assert!(outbox::finish(&db.pool, &job, None, false).await?);
    }
    let counts = outbox::counts(&db.pool).await?;
    assert_eq!(counts.done, 1);
    assert_eq!(counts.dead, 2);
    let sent: Vec<Uuid> = sender
        .emails
        .lock()
        .map_err(|e| e.to_string())?
        .iter()
        .map(|email| email.id)
        .collect();
    assert_eq!(sent, [ids[2]]);
    db.close().await
}
