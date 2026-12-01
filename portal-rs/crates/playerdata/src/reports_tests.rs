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
        let html = render::note(
            locale,
            "token",
            &note_edits::Draft {
                body: "<script>bad</script>".into(),
                revision: String::new(),
            },
        )?;
        assert!(!html.contains("<script>"));
        assert!(html.contains("aria-describedby"));
        assert!(html.contains("width=device-width"));
        assert!(html.contains("for=\"note\""));
        if let Ok(directory) = std::env::var("PORTAL_REPORTS_RENDER_DIR") {
            std::fs::create_dir_all(&directory)?;
            std::fs::write(format!("{directory}/note-{}.html", locale.code()), &html)?;
        }
        let report = build(id(1), Week::new(START, NOW)?, snapshot(id(1)))?;
        let enabled = render::weekly(locale, &report, "token", true, false)?;
        assert!(!enabled.contains("604800"));
        assert!(enabled.contains("action=\"reports/email\""));
        assert!(enabled.contains(&render::message(locale, "optin")?));
        let subscribed = render::weekly(locale, &report, "token", false, true)?;
        assert!(subscribed.contains(&render::message(locale, "optout")?));
        assert!(!subscribed.contains(&render::message(locale, "optin")?));
        let unsubscribed = render::weekly(locale, &report, "token", false, false)?;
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
        let Some(db) = Self::unmigrated().await? else {
            return Ok(None);
        };
        oteryn_db::migrate(&db.pool).await?;
        db.provision().await?;
        Ok(Some(db))
    }

    async fn unmigrated() -> std::result::Result<Option<Self>, Box<dyn std::error::Error>> {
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
        Ok(Some(Self {
            admin,
            pool,
            schema,
        }))
    }

    async fn provision(&self) -> TestResult {
        let pool = &self.pool;
        for (account, email) in [
            (id(1), "reports-owner@example.invalid"),
            (id(2), "reports-other@example.invalid"),
        ] {
            sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'fixture','active','en',now())")
                .bind(account).bind(email).execute(pool).await?;
        }
        use sha2::{Digest, Sha256};
        for (account, token) in [(id(1), "a".repeat(64)), (id(2), "b".repeat(64))] {
            sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES($1,$2,$3,'fixture',now()+interval '1 hour',now()+interval '1 day')")
                .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account).bind("c".repeat(64)).execute(pool).await?;
        }
        Ok(())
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
    let revision = service.note(id(1), target).await?.revision;
    service
        .save_note(id(1), target, "private <text>", &revision)
        .await?;
    let revision = service.note(id(1), target).await?.revision;
    assert_eq!(service.note(id(1), target).await?.body, "private <text>");
    assert!(service.note(id(2), target).await.is_err());
    assert!(
        service
            .save_note(id(2), target, "overwrite", &revision)
            .await
            .is_err()
    );
    assert!(
        service
            .save_note(id(1), target, &"x".repeat(4001), &revision)
            .await
            .is_err()
    );
    assert!(
        service
            .save_note(id(1), target, "bad\0", &revision)
            .await
            .is_err()
    );
    assert_eq!(service.export_notes(id(1)).await?.len(), 1);
    assert!(service.export_notes(id(2)).await?.is_empty());
    source.deny.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(service.note(id(1), target).await.is_err());
    assert!(service.export_notes(id(1)).await?.is_empty());
    source
        .deny
        .store(false, std::sync::atomic::Ordering::SeqCst);
    service.save_note(id(1), target, "", &revision).await?;
    assert!(service.note(id(1), target).await?.body.is_empty());
    let character = Target {
        kind: TargetKind::Character,
        id: id(4),
    };
    let revision = service.note(id(1), character).await?.revision;
    service
        .save_note(id(1), character, "character note", &revision)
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
    let revision = editor_revision(&app, &path).await?;
    for (token, body, status) in [
        ("a", note_form(&revision, "hello"), StatusCode::NO_CONTENT),
        ("b", note_form(&revision, "stolen"), StatusCode::NOT_FOUND),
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
    service.email_preference(id(1), true).await?;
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
    service.email_preference(id(1), true).await?;
    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled) VALUES($1,'news',true,false)").bind(id(1)).execute(&pool).await?;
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
    let revision = editor_revision(&app, path).await?;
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
                    .body(Body::from(format!(
                        "_csrf={token}&body={body}&revision={revision}"
                    )))?,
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
    let revision = editor_revision(&app, path).await?;
    let full_note = note_form(&revision, &format!("x{}", "%0D%0A".repeat(3999)));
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
    let revision = editor_revision(&app, path).await?;
    let response = app
        .clone()
        .oneshot(
            request("POST", path, "a")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(note_form(&revision, "")))?,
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
    for (owner, body) in [(id(1), "First note"), (id(2), "Second note")] {
        let revision = service.weekly_note(owner, week).await?.revision;
        service
            .save_weekly_note(owner, week, body, &revision)
            .await?;
    }
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await?;

    assert!(matches!(
        service.weekly_note(id(1), week).await,
        Err(Error::Denied)
    ));
    let remaining = service.weekly_note(id(2), week).await?;
    let erased: bool =
        sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM pd_weekly_notes WHERE account_id=$1)")
            .bind(id(1))
            .fetch_one(&db.pool)
            .await?;
    assert!(erased);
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
    seed_report_session(&db, now, week).await?;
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

    let (status, foreign) =
        journal_request(&app, &format!("{report}&format=json"), "b", None).await?;
    assert_ne!(status, StatusCode::OK);
    assert!(!foreign.contains("item:ruby"));

    for note in [&session_note, &character_note] {
        let form = note_form(&editor_revision(&app, note).await?, "journal-note");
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
        let multiline = note_form(&editor_revision(&app, &session_note).await?, encoded);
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
    let form = note_form(&editor_revision(&app, &session_note).await?, "journal-note");
    assert_eq!(
        journal_request(&app, &session_note, "a", Some(&form))
            .await?
            .0,
        StatusCode::NO_CONTENT
    );

    let session_form = note_form(&editor_revision(&app, &session_note).await?, "journal-note");
    let character_form = note_form(
        &editor_revision(&app, &character_note).await?,
        "journal-note",
    );
    let refuse = || async {
        for (note, form) in [
            (&session_note, &session_form),
            (&character_note, &character_form),
        ] {
            assert_ne!(
                journal_request(&app, note, "a", Some(form)).await?.0,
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

    let overwrite = note_form(&editor_revision(&app, &session_note).await?, "late-write");
    let mut erasure = db.pool.begin().await?;
    crate::store::lock_account(&mut erasure, &id(1).to_string()).await?;
    let erasure_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *erasure)
        .await?;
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

fn hidden_field<'a>(html: &'a str, field: &str) -> Result<&'a str> {
    html.split_once(&format!("name=\"{field}\" value=\""))
        .and_then(|(_, tail)| tail.split_once('"'))
        .map(|(value, _)| value)
        .ok_or(Error::Invalid)
}

async fn editor_revision(
    app: &axum::Router,
    uri: &str,
) -> std::result::Result<String, Box<dyn std::error::Error>> {
    let (status, html) = journal_request(app, uri, "a", None).await?;
    assert_eq!(status, StatusCode::OK);
    Ok(hidden_field(&html, "revision")?.to_owned())
}

fn note_form(revision: &str, body: &str) -> String {
    format!("_csrf={}&revision={revision}&body={body}", "c".repeat(64))
}

async fn seed_report_session(db: &Database, now: i64, week: i64) -> TestResult {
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
            .bind(week + 70 + 90 * 86400).execute(&db.pool).await?;
    }

    Ok(())
}

async fn assert_note_replay(
    pool: &PgPool,
    app: &axum::Router,
    restarted: &axum::Router,
    english: &str,
    export: &str,
    success: StatusCode,
) -> TestResult {
    let polish = english.replacen("/en/", "/pl/", 1);
    let initial = editor_revision(app, english).await?;
    assert_eq!(initial, editor_revision(app, &polish).await?);
    let submit = |app: axum::Router, uri: String, form: String| async move {
        journal_request(&app, &uri, "a", Some(&form)).await
    };
    for (form, expected) in [
        (
            note_form("invalid", "unsafe"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            format!("_csrf={}&body=unsafe", "c".repeat(64)),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            format!("_csrf=wrong&revision={initial}&body=unsafe"),
            StatusCode::FORBIDDEN,
        ),
    ] {
        assert_eq!(submit(app.clone(), english.into(), form).await?.0, expected);
    }

    let first = note_form(&initial, "Tab+A");
    assert_eq!(
        submit(app.clone(), english.into(), first.clone()).await?.0,
        success
    );
    let a_saved = editor_revision(restarted, &polish).await?;
    let clear = note_form(&a_saved, "");
    sqlx::raw_sql(
        "CREATE FUNCTION reject_note_clear() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'test clear failure'; END; $$;
         CREATE TRIGGER reject_note_clear BEFORE INSERT ON pd_note_clear_revisions
         FOR EACH ROW EXECUTE FUNCTION reject_note_clear();",
    )
    .execute(pool)
    .await?;
    assert_eq!(
        submit(app.clone(), english.into(), clear.clone()).await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(editor_revision(restarted, &polish).await?, a_saved);
    assert!(
        journal_request(restarted, export, "a", None)
            .await?
            .1
            .contains("Tab A")
    );
    sqlx::query("DROP TRIGGER reject_note_clear ON pd_note_clear_revisions")
        .execute(pool)
        .await?;
    assert_eq!(
        submit(app.clone(), english.into(), clear.clone()).await?.0,
        success
    );
    assert_eq!(journal_request(restarted, export, "a", None).await?.1, "[]");
    let cleared = editor_revision(restarted, &polish).await?;
    assert_ne!(initial, cleared);
    assert_eq!(
        submit(restarted.clone(), english.into(), first.clone())
            .await?
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(journal_request(restarted, export, "a", None).await?.1, "[]");
    let new_edit = note_form(&cleared, "Tab+B");
    assert_eq!(
        submit(restarted.clone(), polish.clone(), new_edit).await?.0,
        success
    );
    for (path, retry) in [(english.to_owned(), first), (polish.clone(), clear)] {
        let (status, body) = submit(restarted.clone(), path.clone(), retry).await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body.contains(if path == polish {
            "Notatka zmieniła"
        } else {
            "This note changed"
        }));
    }
    let (_, export_body) = journal_request(restarted, export, "a", None).await?;
    let notes: serde_json::Value = serde_json::from_str(&export_body)?;
    assert_eq!(notes[0]["body"], "Tab B");
    assert!(notes[0].get("edit_revision").is_none());
    assert!(
        journal_request(restarted, &polish, "a", None)
            .await?
            .1
            .contains("Tab B")
    );

    // A concurrent pair of writes to the same revision commits just one body.
    let rev = editor_revision(restarted, english).await?;
    let (one, two) = tokio::join!(
        submit(
            app.clone(),
            english.into(),
            note_form(&rev, "Concurrent+one")
        ),
        submit(restarted.clone(), polish, note_form(&rev, "Concurrent+two")),
    );
    let mut statuses = [one?.0, two?.0];
    statuses.sort();
    assert_eq!(statuses, [success, StatusCode::CONFLICT]);
    let (_, export_body) = journal_request(restarted, export, "a", None).await?;
    let notes: serde_json::Value = serde_json::from_str(&export_body)?;
    assert!(matches!(
        notes[0]["body"].as_str(),
        Some("Concurrent one" | "Concurrent two")
    ));
    Ok(())
}

#[tokio::test]
async fn postgres_weekly_note_rejects_stale_save_and_clear() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let route = "/en/account/journal/reports/weekly-note";
    let editor = format!("{route}?week={START}");
    let export = format!("{route}/export");
    let app = http::configured_router_from(db.pool.clone(), |_| None);
    let restarted = http::configured_router_from(db.pool.clone(), |key| {
        (key == "OTERYN_JOURNAL_REPORTS_ENABLED").then(|| "true".into())
    });
    assert!(
        !journal_request(&app, &editor, "a", None)
            .await?
            .1
            .contains("href=\"../reports\"")
    );
    assert!(
        journal_request(&restarted, &editor, "a", None)
            .await?
            .1
            .contains("href=\"../reports\"")
    );
    assert_note_replay(
        &db.pool,
        &app,
        &restarted,
        &editor,
        &export,
        StatusCode::SEE_OTHER,
    )
    .await?;
    db.close().await
}

async fn report_note_replay(kind: &str, target: Uuid) -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    seed_report_session(&db, now, now - (now - 345600).rem_euclid(604800) - 604800).await?;
    let make_router = || {
        http::configured_router_from(db.pool.clone(), |key| match key {
            "OTERYN_JOURNAL_REPORTS_ENABLED" => Some("true".into()),
            "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY" => Some("game.test".into()),
            _ => None,
        })
    };
    let editor = format!("/en/account/journal/reports/notes?kind={kind}&id={target}");
    let export = "/en/account/journal/reports/notes/export";
    let app = make_router();
    let disabled = http::configured_router_from(db.pool.clone(), |_| None);
    for path in [&editor, export] {
        assert_eq!(
            journal_request(&disabled, path, "a", None).await?.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    let revision = editor_revision(&app, &editor).await?;
    assert_eq!(
        journal_request(&disabled, &editor, "a", Some(&note_form(&revision, "off")))
            .await?
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        journal_request(&app, &editor, "b", Some(&note_form(&revision, "foreign")))
            .await?
            .0,
        StatusCode::NOT_FOUND
    );
    assert_note_replay(
        &db.pool,
        &app,
        &make_router(),
        &editor,
        export,
        StatusCode::NO_CONTENT,
    )
    .await?;
    db.close().await
}

#[tokio::test]
async fn postgres_character_note_rejects_stale_save_and_clear() -> TestResult {
    report_note_replay("character", id(5)).await
}

#[tokio::test]
async fn postgres_session_note_rejects_stale_save_and_clear() -> TestResult {
    report_note_replay("session", id(3)).await
}

#[tokio::test]
async fn postgres_goal_create_replay_after_delete_stays_deleted() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let app = crate::progress::web::router_from(db.pool.clone(), |_| None);
    let en = "/en/account/journal";
    let pl = "/pl/account/journal";
    let (status, html) = journal_request(&app, en, "a", None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("/account/game-logins"));
    let request = hidden_field(&html, "request_id")?;
    let version = hidden_field(&html, "decision_version")?;
    let csrf = "c".repeat(64);
    let form = format!(
        "_csrf={csrf}&request_id={request}&decision_version={version}&kind=quest&title=Private+goal&remind_on="
    );
    let legacy = form.replace("&decision_version=1", "");
    for (body, expected) in [
        (form.replace(&csrf, "wrong"), StatusCode::FORBIDDEN),
        (
            form.replace("kind=quest", "kind=unknown"),
            StatusCode::BAD_REQUEST,
        ),
        (legacy.clone(), StatusCode::BAD_REQUEST),
        (form.clone(), StatusCode::SEE_OTHER),
        (legacy.clone(), StatusCode::SEE_OTHER),
    ] {
        assert_eq!(
            journal_request(&app, en, "a", Some(&body)).await?.0,
            expected
        );
    }
    let list = journal_request(&app, pl, "a", None).await?.1;
    assert_eq!(list.matches("Private goal").count(), 1);

    let mut rolled_back = db.pool.begin().await?;
    sqlx::query("DELETE FROM pd_journal_goals WHERE account_id=$1 AND id=$2")
        .bind(id(1))
        .bind(Uuid::parse_str(request)?)
        .execute(&mut *rolled_back)
        .await?;
    rolled_back.rollback().await?;
    assert!(
        journal_request(&app, pl, "a", None)
            .await?
            .1
            .contains("Private goal")
    );

    let goal_path = format!("{pl}/goals/{request}");
    let delete = format!("_csrf={csrf}&action=delete");
    assert_eq!(
        journal_request(&app, &goal_path, "b", Some(&delete))
            .await?
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        journal_request(&app, &goal_path, "a", Some(&delete))
            .await?
            .0,
        StatusCode::SEE_OTHER
    );

    let restarted = crate::progress::web::router_from(db.pool.clone(), |_| None);
    for (path, payload, expected) in [
        (pl, form.clone(), StatusCode::SEE_OTHER),
        (en, legacy, StatusCode::SEE_OTHER),
        (
            pl,
            form.replace("Private+goal", "different"),
            StatusCode::BAD_REQUEST,
        ),
        (&goal_path, delete, StatusCode::NOT_FOUND),
    ] {
        assert_eq!(
            journal_request(&restarted, path, "a", Some(&payload))
                .await?
                .0,
            expected
        );
    }
    for path in [en, pl] {
        assert!(
            !journal_request(&restarted, path, "a", None)
                .await?
                .1
                .contains("Private goal")
        );
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM pd_journal_goals")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    let decisions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pd_journal_goal_deletions WHERE account_id=$1")
            .bind(id(1))
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(decisions, 1);
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    let decisions: i64 = sqlx::query_scalar("SELECT count(*) FROM pd_journal_goal_deletions")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(decisions, 0);
    db.close().await
}

#[tokio::test]
async fn postgres_journal_opt_out_preserves_owner_authored_planner_and_weekly_notes() -> TestResult
{
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    seed_report_session(&db, now, now - (now - 345600).rem_euclid(604800) - 604800).await?;
    let privacy = axum::Router::new()
        .route(
            "/{lang}/account/privacy",
            axum::routing::get(|| async { StatusCode::NO_CONTENT })
                .post(|| async { StatusCode::NO_CONTENT }),
        )
        .route_layer(crate::store::opt_out::privacy(db.pool.clone()))
        .route_layer(axum::middleware::from_fn_with_state(
            oteryn_web::session::SessionLayer::new(db.pool.clone()),
            oteryn_web::session::middleware,
        ));
    let make_app = |flags| {
        let reports = http::configured_router_from(db.pool.clone(), |key| match key {
            "OTERYN_JOURNAL_REPORTS_ENABLED" if flags => Some("true".into()),
            "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY" => Some("game.test".into()),
            _ => None,
        });
        reports
            .merge(crate::progress::web::router_from(db.pool.clone(), |key| {
                (flags
                    && matches!(
                        key,
                        "OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED"
                            | "OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED"
                    ))
                .then(|| "true".into())
            }))
            .merge(privacy.clone())
    };
    let app = make_app(true);
    let restarted = make_app(false);
    let english = "/en/account/journal";
    let polish = "/pl/account/journal";
    let editor = format!("{english}/reports/weekly-note?week={START}");
    let export = format!("{english}/reports/weekly-note/export");
    let source_note = format!("{english}/reports/notes?kind=session&id={}", id(3));
    let (_, html) = journal_request(&app, english, "a", None).await?;
    assert!(html.contains("/en/account/game-logins"));
    assert!(
        !journal_request(&restarted, polish, "a", None)
            .await?
            .1
            .contains("/pl/account/game-logins")
    );
    let goal = hidden_field(&html, "request_id")?;
    let version = hidden_field(&html, "decision_version")?;
    let csrf = "c".repeat(64);
    let goal_form = format!(
        "_csrf={csrf}&request_id={goal}&decision_version={version}&kind=quest&title=Retained+goal&remind_on="
    );
    assert_eq!(
        journal_request(&app, english, "a", Some(&goal_form))
            .await?
            .0,
        StatusCode::SEE_OTHER
    );
    for (uri, body, expected) in [
        (editor.as_str(), "Retained+note", StatusCode::SEE_OTHER),
        (
            source_note.as_str(),
            "Game+annotation",
            StatusCode::NO_CONTENT,
        ),
    ] {
        let revision = editor_revision(&app, uri).await?;
        assert_eq!(
            journal_request(&app, uri, "a", Some(&note_form(&revision, body)))
                .await?
                .0,
            expected
        );
    }
    let open_editor = editor_revision(&app, &editor).await?;
    let opt_out = "/en/account/privacy?action=journal-opt-out";
    let opt_out_pl = "/pl/account/privacy?action=journal-opt-out";
    assert!(
        journal_request(&app, opt_out, "a", None)
            .await?
            .1
            .contains("Private weekly notes and planner goals")
    );
    let denied = app
        .clone()
        .oneshot(
            Request::post(opt_out)
                .header(
                    header::COOKIE,
                    format!("__Host-oteryn_session={}", "a".repeat(64)),
                )
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("_csrf=wrong"))?,
        )
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let form = format!("_csrf={csrf}");
    assert_eq!(
        journal_request(&app, opt_out, "a", Some(&form)).await?.0,
        StatusCode::SEE_OTHER
    );
    assert!(
        journal_request(&app, opt_out_pl, "a", None)
            .await?
            .1
            .contains("Prywatne notatki tygodniowe i cele planera")
    );
    assert_ne!(
        journal_request(&app, &source_note, "a", None).await?.0,
        StatusCode::OK
    );

    for iteration in 0..2 {
        assert!(
            journal_request(&restarted, polish, "a", None)
                .await?
                .1
                .contains("Retained goal")
        );
        assert!(
            journal_request(&restarted, &editor, "a", None)
                .await?
                .1
                .contains("Retained note")
        );
        assert!(
            journal_request(&restarted, &export, "a", None)
                .await?
                .1
                .contains("Retained note")
        );
        assert_eq!(
            journal_request(&restarted, &export, "b", None).await?.1,
            "[]"
        );
        if iteration == 0 {
            let worker = crate::retention::Retention(db.pool.clone());
            oteryn_db::outbox::Cleanup::clean(&worker).await?;
            assert_eq!(
                journal_request(&app, opt_out_pl, "a", Some(&form)).await?.0,
                StatusCode::SEE_OTHER
            );
            oteryn_db::outbox::Cleanup::clean(&worker).await?;
        }
    }
    assert_eq!(
        journal_request(
            &restarted,
            &editor,
            "a",
            Some(&note_form(&open_editor, "Updated+note"))
        )
        .await?
        .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        journal_request(
            &restarted,
            &format!("{polish}/goals/{goal}"),
            "a",
            Some(&format!("_csrf={csrf}&action=complete"))
        )
        .await?
        .0,
        StatusCode::SEE_OTHER
    );
    let purged: bool = sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM pd_report_notes)")
        .fetch_one(&db.pool)
        .await?;
    assert!(purged);
    use oteryn_identity::export::{ExportConfig, stream_download};
    let config = ExportConfig { enabled: true };
    let owner_session = "a".repeat(64);
    assert_eq!(
        stream_download(&db.pool, &config, &owner_session)
            .await
            .err(),
        Some(StatusCode::FORBIDDEN)
    );
    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '5 min' WHERE account_id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    let attachment = stream_download(&db.pool, &config, &owner_session)
        .await
        .map_err(|status| status.to_string())?;
    let data: serde_json::Value =
        serde_json::from_slice(&to_bytes(attachment, 4 * 1024 * 1024).await?)?;
    assert_eq!(data["pd_weekly_notes"][0]["body"], "Updated note");
    assert_eq!(data["pd_journal_goals"][0]["title"], "Retained goal");
    assert!(data["pd_journal_goals"][0]["completed_at"].is_string());
    db.close().await
}

#[tokio::test]
async fn postgres_owner_edit_migration_preserves_legacy_rows() -> TestResult {
    let Some(db) = Database::unmigrated().await? else {
        return Ok(());
    };
    let all = &oteryn_db::MIGRATOR.migrations;
    let base = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Owned(
            all.iter()
                .filter(|m| m.version != 20261215000740)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    base.run(&db.pool).await?;
    db.provision().await?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    seed_report_session(&db, now, now - (now - 345600).rem_euclid(604800) - 604800).await?;
    sqlx::query(
        "INSERT INTO pd_weekly_notes(id,account_id,week_start,body) VALUES($1,$2,$3,'Old week')",
    )
    .bind(id(21))
    .bind(id(1))
    .bind(START)
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO pd_report_notes(account_id,target_kind,target_id,body)
                 VALUES($1,'session',$2,'Old session'),($1,'character',$3,'Old character')",
    )
    .bind(id(1))
    .bind(id(3))
    .bind(id(5))
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO pd_journal_goals(id,account_id,kind,title)
                 VALUES($1,$2,'quest','Old goal')",
    )
    .bind(id(22))
    .bind(id(1))
    .execute(&db.pool)
    .await?;
    oteryn_db::migrate(&db.pool).await?;

    let reports = http::configured_router_from(db.pool.clone(), |key| match key {
        "OTERYN_JOURNAL_REPORTS_ENABLED" => Some("true".into()),
        "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY" => Some("game.test".into()),
        _ => None,
    });
    for (path, original, expected) in [
        (
            format!("/en/account/journal/reports/weekly-note?week={START}"),
            "Old week",
            StatusCode::SEE_OTHER,
        ),
        (
            format!(
                "/pl/account/journal/reports/notes?kind=session&id={}",
                id(3)
            ),
            "Old session",
            StatusCode::NO_CONTENT,
        ),
        (
            format!(
                "/en/account/journal/reports/notes?kind=character&id={}",
                id(5)
            ),
            "Old character",
            StatusCode::NO_CONTENT,
        ),
    ] {
        let (_, html) = journal_request(&reports, &path, "a", None).await?;
        assert!(html.contains(original));
        let form = note_form(hidden_field(&html, "revision")?, "Updated");
        assert_eq!(
            journal_request(&reports, &path, "a", Some(&form)).await?.0,
            expected
        );
        assert_eq!(
            journal_request(&reports, &path, "a", Some(&form)).await?.0,
            StatusCode::CONFLICT
        );
    }
    let goal = id(22);
    let csrf = "c".repeat(64);
    let planner = crate::progress::web::router_from(db.pool.clone(), |_| None);
    let path = "/en/account/journal";
    let form = format!("_csrf={csrf}&request_id={goal}&kind=quest&title=Old+goal&remind_on=");
    assert_eq!(
        journal_request(&planner, path, "a", Some(&form)).await?.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        journal_request(
            &planner,
            &format!("{path}/goals/{goal}"),
            "a",
            Some(&format!("_csrf={csrf}&action=delete"))
        )
        .await?
        .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        journal_request(&planner, path, "a", Some(&form)).await?.0,
        StatusCode::SEE_OTHER
    );
    assert!(
        !journal_request(&planner, path, "a", None)
            .await?
            .1
            .contains("Old goal")
    );
    db.close().await
}
