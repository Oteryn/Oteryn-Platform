use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use tower::ServiceExt;
type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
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
    experience_gained: &'static str,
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
                session.experience_gained = self.experience_gained.into();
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
    assert!(matches!(
        build(id(2), week, snapshot(id(1))),
        Err(Error::Denied)
    ));
    let mut data = snapshot(id(1));
    data.complete = false;
    assert!(matches!(build(id(1), week, data), Err(Error::Unavailable)));
    let mut data = snapshot(id(1));
    data.sessions[0].experience_gained = "01".into();
    assert!(matches!(build(id(1), week, data), Err(Error::Invalid)));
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
        let html = render::note(locale, "token", 0, "<script>bad</script>")?;
        assert!(!html.contains("<script>"));
        assert!(html.contains("aria-describedby"));
        assert!(html.contains("width=device-width"));
        assert!(html.contains("for=\"note\""));
        if let Ok(directory) = std::env::var("PORTAL_REPORTS_RENDER_DIR") {
            std::fs::create_dir_all(&directory)?;
            std::fs::write(format!("{directory}/note-{}.html", locale.code()), &html)?;
        }
        let report = build(id(1), Week::new(START, NOW)?, snapshot(id(1)))?;
        let preference = EmailPreference {
            news_enabled: true,
            ..Default::default()
        };
        let settings = render::email_settings(locale, START, "token", &preference, true, None)?;
        let enabled = render::weekly(locale, &report, &settings)?;
        assert!(!enabled.contains("604800"));
        assert!(enabled.contains("action=\"reports/email\""));
        assert!(enabled.contains(&render::message(locale, "optin")?));
        let subscribed = EmailPreference {
            enabled: true,
            ..preference
        };
        let settings = render::email_settings(locale, START, "token", &subscribed, false, None)?;
        let subscribed = render::weekly(locale, &report, &settings)?;
        assert!(subscribed.contains(&render::message(locale, "email-withdraw")?));
        assert!(!subscribed.contains(&render::message(locale, "optin")?));
        let settings = render::email_settings(
            locale,
            START,
            "token",
            &EmailPreference::default(),
            false,
            None,
        )?;
        let unsubscribed = render::weekly(locale, &report, &settings)?;
        assert!(!unsubscribed.contains("reports/email"));
        let settings = render::email_settings(
            locale,
            START,
            "token",
            &EmailPreference::default(),
            true,
            None,
        )?;
        let default_preferences = render::weekly(locale, &report, &settings)?;
        assert!(!default_preferences.contains("604800"));
        if let Ok(directory) = std::env::var("PORTAL_REPORTS_RENDER_DIR") {
            std::fs::write(
                format!("{directory}/week-{}.html", locale.code()),
                default_preferences,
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
            sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,id,$3,'fixture',now()+interval '1 hour',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$2")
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
            experience_gained: "9223372036854775807",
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
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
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
    service
        .save_note(id(1), target, 0, "private <text>")
        .await?;
    assert_eq!(
        service.note(id(1), target).await?,
        Some("private <text>".into())
    );
    assert!(service.note(id(2), target).await.is_err());
    assert!(
        service
            .save_note(id(2), target, 0, "overwrite")
            .await
            .is_err()
    );
    assert!(
        service
            .save_note(id(1), target, 1, &"x".repeat(4001))
            .await
            .is_err()
    );
    assert!(service.save_note(id(1), target, 1, "bad\0").await.is_err());
    assert_eq!(service.export_notes(id(1)).await?.len(), 1);
    assert!(service.export_notes(id(2)).await?.is_empty());
    source.deny.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(service.note(id(1), target).await.is_err());
    assert!(service.export_notes(id(1)).await?.is_empty());
    source
        .deny
        .store(false, std::sync::atomic::Ordering::SeqCst);
    service.save_note(id(1), target, 1, "").await?;
    assert!(service.note(id(1), target).await?.is_none());
    service
        .save_note(
            id(1),
            Target {
                kind: TargetKind::Character,
                id: id(4),
            },
            2,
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
    let (_, editor) = journal_request(&app, &path, "a", None).await?;
    let revision = form_revision(&editor)?;
    for (token, body, status) in [
        (
            "a",
            format!("_csrf={}&revision={revision}&body=hello", "c".repeat(64)),
            StatusCode::NO_CONTENT,
        ),
        (
            "b",
            format!("_csrf={}&revision=0&body=stolen", "c".repeat(64)),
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
                .body(Body::from(format!(
                    "_csrf={}&revision=0&body=foreign",
                    "c".repeat(64)
                )))?,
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
async fn postgres_weekly_opt_in_requires_a_present_worker() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (service, _) = db.service();
    assert!(!weekly::worker_ready(&db.pool).await?);
    assert!(matches!(
        service.email_preference(id(1), 0, true).await,
        Err(Error::Disabled)
    ));
    assert!(!service.email_enabled(id(1)).await?);

    let worker = weekly::register_worker(&db.pool).await?;
    assert!(weekly::worker_ready(&db.pool).await?);
    service.email_preference(id(1), 0, true).await?;
    assert!(service.email_enabled(id(1)).await?);

    // A stopped worker withdraws the offer; existing choices stay as stored.
    sqlx::Connection::close(worker).await?;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while weekly::worker_ready(&db.pool).await? {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok::<_, Error>(())
    })
    .await
    .map_err(|_| "worker presence outlived its connection")??;
    let revision: i64 =
        sqlx::query_scalar("SELECT pd_report_email_revision FROM accounts WHERE id=$1")
            .bind(id(1))
            .fetch_one(&db.pool)
            .await?;
    assert!(matches!(
        service.email_preference(id(1), revision, true).await,
        Err(Error::Disabled)
    ));
    assert!(service.email_enabled(id(1)).await?);
    service.email_preference(id(1), revision, false).await?;
    assert!(!service.email_enabled(id(1)).await?);
    Ok(())
}

#[tokio::test]
async fn postgres_optional_email_deduplicates_and_denies_unknown_owner() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    // Weekly opt-ins need a worker advertising delivery.
    let _worker = weekly::register_worker(&db.pool).await?;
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
    service.email_preference(id(1), 0, true).await?;
    assert!(
        !service
            .email_week(id(1), START, NOW, Locale::En, &notify)
            .await?
    );
    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled) VALUES($1,'news',true,false)")
        .bind(id(1)).execute(&db.pool).await?;
    let set_opt_out = |opted_out| {
        sqlx::query("UPDATE accounts SET journal_opted_out=$2 WHERE id=$1")
            .bind(id(1))
            .bind(opted_out)
            .execute(&db.pool)
    };
    set_opt_out(true).await?;
    assert_eq!(
        service
            .email_week(id(1), START, NOW, Locale::En, &notify)
            .await,
        Err(Error::Denied)
    );
    set_opt_out(false).await?;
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
    // Weekly opt-ins need a worker advertising delivery.
    let _worker = weekly::register_worker(&db.pool).await?;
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
    service.email_preference(id(1), 0, true).await?;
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
                    .body(Body::from(format!("_csrf={token}&revision=0&body={body}")))?,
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
    let full_note = format!(
        "_csrf={}&revision=1&body=x{}",
        "c".repeat(64),
        "%0D%0A".repeat(3999)
    );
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
                .body(Body::from(format!(
                    "_csrf={}&revision=2&body=",
                    "c".repeat(64)
                )))?,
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
    service
        .save_weekly_note(id(1), week, 0, "First note")
        .await?;
    service
        .save_weekly_note(id(2), week, 0, "Second note")
        .await?;
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    crate::retention::Retention(db.pool.clone())
        .expire_batch()
        .await?;

    assert!(service.weekly_note(id(1), week).await?.1.is_none());
    let remaining = service
        .weekly_note(id(2), week)
        .await?
        .1
        .ok_or("missing note")?;
    assert_eq!(remaining, "Second note");
    db.close().await
}

#[tokio::test]
async fn postgres_configured_reports_and_notes_follow_current_journal() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    // Weekly opt-ins need a worker advertising delivery.
    let _worker = weekly::register_worker(&db.pool).await?;
    let (week, now) = previous_closed_week();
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
    seed_report_journal(&db, now, week).await?;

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
    let smtp_app = configured(Some("smtp"));
    let smtp = &smtp_app;
    for format in ["html", "csv&dataset=drops", "json"] {
        let (status, body) =
            journal_request(&app, &format!("{report}&format={format}"), "a", None).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{format}");
        assert!(!body.contains("item:ruby"));
    }
    sqlx::query(
        "INSERT INTO account_notification_prefs(account_id,category,email_enabled)
         VALUES($1,'news',true)",
    )
    .bind(id(1))
    .execute(&db.pool)
    .await?;
    let (status, foreign) =
        journal_request(&app, &format!("{report}&format=json"), "b", None).await?;
    assert_ne!(status, StatusCode::OK);
    assert!(!foreign.contains("item:ruby"));

    let (mut qualified, _) = db.service();
    qualified.source = Arc::new(Source {
        owner: id(1),
        deny: false.into(),
        experience_gained: "100",
        unavailable: false.into(),
    });
    let qualified = http::router(qualified);
    let session_id = id(3).to_string();
    for (format, expected) in [
        ("html", None),
        ("csv", Some(session_id.as_str())),
        ("csv&dataset=drops", Some("item:ruby")),
        ("json", Some("\"experience_gained\":\"100\"")),
    ] {
        for locale in ["en", "pl"] {
            let path = format!("/{locale}/account/journal/reports?week={week}&format={format}");
            let (status, body) = journal_request(&qualified, &path, "a", None).await?;
            assert_eq!(status, StatusCode::OK, "{path}");
            if let Some(expected) = expected {
                assert!(body.contains(expected), "{path}");
            }
        }
    }
    let polish_report = report.replacen("/en/", "/pl/", 1);
    let (status, html) = journal_request(&qualified, &polish_report, "a", None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("lang=\"pl\""));

    let (status, foreign) =
        journal_request(&qualified, &format!("{report}&format=json"), "b", None).await?;
    assert_ne!(status, StatusCode::OK);
    assert!(!foreign.contains("item:ruby"));

    let csrf = format!("_csrf={}", "c".repeat(64));
    let (service, _) = db.service();
    for (lang, opt_in_label) in [
        ("en", "Email me a link to my weekly report"),
        ("pl", "Wyślij mi link do raportu tygodniowego"),
    ] {
        let page = format!("/{lang}/account/journal/reports?week={week}");
        let email = format!("/{lang}/account/journal/reports/email");
        let (_, smtp_html) = journal_request(&smtp_app, &page, "a", None).await?;
        let revision = form_revision(&smtp_html)?;
        let optin = format!("{csrf}&revision={revision}&enabled=true");
        assert_eq!(
            journal_request(&app, &email, "a", Some(&optin)).await?.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(!service.email_enabled(id(1)).await?);
        let (status, html) = journal_request(&app, &page, "a", None).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!html.contains("action=\"reports/email\""));

        let (status, html) = journal_request(&smtp_app, &page, "a", None).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(html.contains("name=\"enabled\" value=\"true\">"));
        assert!(html.contains(opt_in_label));
        for (input, expected) in [
            (
                format!("_csrf=wrong&revision={revision}&enabled=true"),
                StatusCode::FORBIDDEN,
            ),
            (
                format!("{csrf}&revision={revision}&enabled=invalid"),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                format!("{csrf}&enabled=true"),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            assert_eq!(
                journal_request(smtp, &email, "a", Some(&input)).await?.0,
                expected
            );
            assert!(!service.email_enabled(id(1)).await?);
        }
        assert_eq!(
            journal_request(smtp, &email, "a", Some(&optin)).await?.0,
            StatusCode::NO_CONTENT
        );
        assert!(service.email_enabled(id(1)).await?);

        let (status, html) = journal_request(&app, &page, "a", None).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(html.contains("action=\"reports/email\""));
        assert!(html.contains(&render::message(Locale::parse(lang)?, "email-withdraw")?));
        assert!(!html.contains("name=\"enabled\""));
        let optout = format!("{csrf}&revision={}", form_revision(&html)?);
        let invalid = format!("{optout}&enabled=false");
        for (body, status) in [
            ("_csrf=wrong", StatusCode::FORBIDDEN),
            (invalid.as_str(), StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            assert_eq!(
                journal_request(&app, &email, "a", Some(body)).await?.0,
                status
            );
            assert!(service.email_enabled(id(1)).await?);
        }
        assert_eq!(
            journal_request(&app, &email, "a", Some(&optout)).await?.0,
            StatusCode::NO_CONTENT
        );
        assert!(!service.email_enabled(id(1)).await?);
        let (status, html) = journal_request(&app, &page, "a", None).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!html.contains("action=\"reports/email\""));
    }

    let form = |revision: &str| {
        format!(
            "_csrf={}&revision={revision}&body=journal-note",
            "c".repeat(64)
        )
    };
    for note in [&session_note, &character_note] {
        let (_, editor) = journal_request(&app, note, "a", None).await?;
        let revision = form_revision(&editor)?;
        for token in ["wrong", "invalid"] {
            let invalid = format!("_csrf={token}&revision={revision}&body=refused");
            assert_eq!(
                journal_request(&app, note, "a", Some(&invalid)).await?.0,
                StatusCode::FORBIDDEN
            );
        }
        let form = form(revision);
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

    let (status, notes) = crate::authority::tests::across_restore(
        &db.pool,
        id(1),
        journal_request(&app, export, "a", None),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let notes: Vec<serde_json::Value> = serde_json::from_str(&notes)?;
    assert_eq!(notes.len(), 2);
    assert!(notes.iter().all(|note| note["body"] == "journal-note"));

    for (encoded, expected) in [
        ("first%0D%0Asecond", StatusCode::NO_CONTENT),
        ("first%0Dsecond", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let (_, editor) = journal_request(&app, &session_note, "a", None).await?;
        let revision = form_revision(&editor)?;
        let multiline = format!(
            "_csrf={}&revision={revision}&body={encoded}",
            "c".repeat(64)
        );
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
    let (_, editor) = journal_request(&app, &session_note, "a", None).await?;
    assert_eq!(
        journal_request(
            &app,
            &session_note,
            "a",
            Some(&form(form_revision(&editor)?))
        )
        .await?
        .0,
        StatusCode::NO_CONTENT
    );

    let (_, editor) = journal_request(&app, &session_note, "a", None).await?;
    let revision = form_revision(&editor)?;
    let form = form(revision);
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
    let (status, body) = journal_request(&app, &report, "a", None).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains(&format!("weekly-note?week={week}")));
    sqlx::query("DELETE FROM character_restore_notices")
        .execute(&db.pool)
        .await?;

    let mut erasure = db.pool.begin().await?;
    crate::store::lock_account(&mut erasure, &id(1).to_string()).await?;
    let erasure_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *erasure)
        .await?;
    let overwrite = format!(
        "_csrf={}&revision={revision}&body=late-write",
        "c".repeat(64)
    );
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

async fn seed_report_journal(db: &Database, now: i64, week: i64) -> TestResult {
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

fn configured_reports(db: &Database) -> Reports {
    Reports::with_session_source(
        db.pool.clone(),
        Flags {
            enabled: true,
            weekly_email: true,
        },
        |key| (key == "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY").then(|| "game.test".into()),
    )
}

fn previous_closed_week() -> (i64, i64) {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    (now - (now - 345600).rem_euclid(604800) - 604800, now)
}

#[tokio::test]
async fn postgres_weekly_reports_missing_stream_shows_localized_notes_link() -> TestResult {
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let app = http::router(configured_reports(&db));
    let (week, _) = previous_closed_week();
    for locale in ["en", "pl"] {
        let uri = format!("/{locale}/account/journal/reports?week={week}");
        let (status, body) = journal_request(&app, &uri, "a", None).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains(&format!("lang=\"{locale}\"")));
        assert!(body.contains(&format!("weekly-note?week={week}")));
    }
    let target = format!(
        "/en/account/journal/reports/notes?kind=session&id={}",
        id(3)
    );
    let form = format!("_csrf={}&revision=0&body=foreign", "c".repeat(64));
    for body in [None, Some(form.as_str())] {
        assert_eq!(
            journal_request(&app, &target, "b", body).await?.0,
            StatusCode::NOT_FOUND
        );
    }
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_reports_do_not_publish_or_schedule_a_g9_prefix() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    // Weekly opt-ins need a worker advertising delivery.
    let _worker = weekly::register_worker(&db.pool).await?;
    let (week, now) = previous_closed_week();
    seed_report_journal(&db, now, week).await?;
    let reports = configured_reports(&db);
    enable_weekly_email(&reports).await?;
    let worker = weekly_worker(
        reports.clone(),
        Arc::new(oteryn_notify::CaptureSender::default()),
    )?;
    worker.clean().await?;
    assert_eq!(oteryn_db::outbox::counts(&db.pool).await?.pending, 0);

    let app = http::router(reports);
    for format in ["html", "json", "csv", "csv&dataset=drops"] {
        let uri = format!("/en/account/journal/reports?week={week}&format={format}");
        let (status, body) = journal_request(&app, &uri, "a", None).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{format}");
        assert!(!body.contains("item:ruby"));
    }
    // The same HTTP route accepts a source that actually attests to the interval.
    let (qualified, _) = db.service();
    let app = http::router(qualified);
    for (format, expected) in [
        ("html", "weekly-note?week="),
        ("json", "\"experience_gained\":\"9223372036854775807\""),
        ("csv", "9223372036854775807"),
        ("csv&dataset=drops", "item:ruby"),
    ] {
        let uri = format!("/en/account/journal/reports?week={week}&format={format}");
        let (status, body) = journal_request(&app, &uri, "a", None).await?;
        assert_eq!(status, StatusCode::OK, "{format}");
        assert!(body.contains(expected), "{format}");
    }
    db.close().await
}

async fn enable_weekly_email(reports: &Reports) -> TestResult {
    reports.email_preference(id(1), 0, true).await?;
    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled) VALUES($1,'news',true)")
        .bind(id(1)).execute(&reports.pool).await?;
    Ok(())
}

fn weekly_worker(
    reports: Reports,
    sender: Arc<dyn oteryn_notify::EmailSender>,
) -> std::result::Result<weekly::WeeklyEmail, Error> {
    let origin = "https://portal.example.test";
    let unsubscribe =
        oteryn_notify::Unsubscribe::new(vec![42; 32], format!("{origin}/unsubscribe"))
            .map_err(|_| Error::Invalid)?;
    weekly::WeeklyEmail::new(reports, sender, unsubscribe, origin.into())
}

#[derive(Debug, Default)]
struct LostSmtpAcknowledgement(oteryn_notify::CaptureSender);

impl oteryn_notify::EmailSender for LostSmtpAcknowledgement {
    fn send<'a>(&'a self, email: &'a oteryn_notify::Email) -> oteryn_notify::NotifyFuture<'a, ()> {
        Box::pin(async move {
            self.0.send(email).await?;
            Err("SMTP accepted the message and the acknowledgement was lost".into())
        })
    }
}

#[tokio::test]
async fn postgres_weekly_email_expired_smtp_claim_is_never_sent_twice() -> TestResult {
    use oteryn_db::outbox::{self, Cleanup};

    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    // Weekly opt-ins need a worker advertising delivery.
    let _worker = weekly::register_worker(&db.pool).await?;
    let (reports, _) = db.service();
    enable_weekly_email(&reports).await?;
    let smtp = Arc::new(LostSmtpAcknowledgement::default());
    let worker = weekly_worker(reports, smtp.clone())?;
    worker.clean().await?;
    let [job] = outbox::claim(&db.pool, 1, 60)
        .await?
        .try_into()
        .map_err(|_| "expected one claimed job")?;
    assert_eq!(worker.deliver(&job).await, Err(Error::UnconfirmedHandoff));
    assert_eq!(smtp.0.emails.lock().map_err(|e| e.to_string())?.len(), 1);
    // The worker died before finishing the job. Force the lease boundary.
    sqlx::query("UPDATE outbox SET leased_until=clock_timestamp()-interval '1 second' WHERE id=$1")
        .bind(job.id)
        .execute(&db.pool)
        .await?;
    let retry = outbox::claim(&db.pool, 1, 60).await?;
    assert!(
        retry.is_empty(),
        "SMTP delivery was eligible for a second attempt"
    );
    assert_eq!(outbox::counts(&db.pool).await?.dead, 1);
    db.close().await
}

#[tokio::test]
async fn postgres_journal_opt_out_stops_queued_weekly_email() -> TestResult {
    use oteryn_db::outbox::{self, Cleanup};
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let _presence = weekly::register_worker(&db.pool).await?;
    let (reports, _) = db.service();
    enable_weekly_email(&reports).await?;
    let smtp = Arc::new(oteryn_notify::CaptureSender::default());
    let worker = weekly_worker(reports.clone(), smtp.clone())?;
    worker.clean().await?;
    let [job] = outbox::claim(&db.pool, 1, 60)
        .await?
        .try_into()
        .map_err(|_| "expected one claimed job")?;
    sqlx::query("UPDATE accounts SET journal_opted_out=true WHERE id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    assert_eq!(worker.deliver(&job).await?, weekly::Delivery::Complete);
    assert!(smtp.emails.lock().map_err(|e| e.to_string())?.is_empty());
    assert!(!reports.email_enabled(id(1)).await?);
    assert_eq!(
        reports.email_preference(id(1), 1, true).await,
        Err(Error::Denied)
    );
    reports.email_preference(id(1), 1, false).await?;
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_email_distinguishes_invalid_evidence_from_incomplete_coverage()
-> TestResult {
    use oteryn_db::outbox::{self, Cleanup};

    #[derive(Debug)]
    struct Evidence(Snapshot);
    impl JournalSource for Evidence {
        fn snapshot(&self, _: Uuid, _: Week) -> SourceFuture<'_, Snapshot> {
            Box::pin(async { Ok(self.0.clone()) })
        }

        fn authorize<'a>(
            &'a self,
            tx: &'a mut Transaction<'_, Postgres>,
            account: Uuid,
            target: Target,
        ) -> SourceFuture<'a, OffsetDateTime> {
            DenySource.authorize(tx, account, target)
        }
    }

    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let _presence = weekly::register_worker(&db.pool).await?;
    let (reports, source) = db.service();
    enable_weekly_email(&reports).await?;
    let smtp = Arc::new(oteryn_notify::CaptureSender::default());
    weekly_worker(reports.clone(), smtp.clone())?
        .clean()
        .await?;
    let [job] = outbox::claim(&db.pool, 1, 60)
        .await?
        .try_into()
        .map_err(|_| "expected one claimed job")?;
    let (start, now) = previous_closed_week();
    let week = Week::new(start, now)?;
    let valid = source.snapshot(id(1), week).await?;
    let mut too_many_sessions = valid.clone();
    too_many_sessions
        .sessions
        .resize(10001, valid.sessions[0].clone());
    let mut too_many_drops = valid.clone();
    too_many_drops.drops.resize(50001, valid.drops[0].clone());
    let mut malformed = valid.clone();
    malformed.sessions[0].experience_gained = "01".into();
    let mut incomplete = valid;
    incomplete.covered_end -= 1;

    use weekly::Delivery::{Complete, SourceUnavailable};
    let uri = format!("/en/account/journal/reports?week={start}&format=json");
    for (data, error, delivery, status) in [
        (
            too_many_sessions,
            Error::Denied,
            Complete,
            StatusCode::NOT_FOUND,
        ),
        (
            too_many_drops,
            Error::Denied,
            Complete,
            StatusCode::NOT_FOUND,
        ),
        (
            malformed,
            Error::Invalid,
            Complete,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            incomplete,
            Error::Unavailable,
            SourceUnavailable,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        let reports = Reports {
            source: Arc::new(Evidence(data)),
            ..reports.clone()
        };
        assert_eq!(reports.weekly(id(1), start, now).await.err(), Some(error));
        let app = http::router(reports.clone());
        assert_eq!(journal_request(&app, &uri, "a", None).await?.0, status);
        let worker = weekly_worker(reports, smtp.clone())?;
        assert_eq!(worker.deliver(&job).await?, delivery);
    }
    assert!(smtp.emails.lock().map_err(|e| e.to_string())?.is_empty());
    db.close().await
}

#[derive(Debug)]
struct ConsentProbe {
    pool: PgPool,
    captured: oteryn_notify::CaptureSender,
}

impl oteryn_notify::EmailSender for ConsentProbe {
    fn send<'a>(&'a self, email: &'a oteryn_notify::Email) -> oteryn_notify::NotifyFuture<'a, ()> {
        Box::pin(async move {
            for statement in [
                "SELECT id FROM accounts WHERE id=$1 FOR UPDATE NOWAIT",
                "SELECT account_id FROM pd_report_preferences WHERE account_id=$1 FOR UPDATE NOWAIT",
                "SELECT account_id FROM account_notification_prefs WHERE account_id=$1 AND category='news' FOR UPDATE NOWAIT",
            ] {
                let result = sqlx::query(statement)
                    .bind(id(1))
                    .fetch_one(&self.pool)
                    .await;
                assert_eq!(
                    result
                        .as_ref()
                        .err()
                        .and_then(sqlx::Error::as_database_error)
                        .and_then(|e| e.code())
                        .as_deref(),
                    Some("55P03"),
                    "{statement}"
                );
            }
            self.captured.send(email).await
        })
    }
}

#[tokio::test]
async fn postgres_weekly_email_handoff_checks_live_claim_and_locks_address_and_consents()
-> TestResult {
    use oteryn_db::outbox::{self, Cleanup};

    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    // Weekly opt-ins need a worker advertising delivery.
    let _worker = weekly::register_worker(&db.pool).await?;
    let (reports, _) = db.service();
    enable_weekly_email(&reports).await?;
    let smtp = Arc::new(ConsentProbe {
        pool: db.pool.clone(),
        captured: Default::default(),
    });
    let worker = weekly_worker(reports.clone(), smtp.clone())?;
    worker.clean().await?;
    let [job] = outbox::claim(&db.pool, 1, 60)
        .await?
        .try_into()
        .map_err(|_| "expected one claimed job")?;
    reports.email_preference(id(1), 1, false).await?;
    worker.deliver(&job).await?;
    reports.email_preference(id(1), 2, true).await?;
    sqlx::query("UPDATE outbox SET leased_until=clock_timestamp()-interval '1 second' WHERE id=$1")
        .bind(job.id)
        .execute(&db.pool)
        .await?;
    assert_eq!(worker.deliver(&job).await, Err(Error::Unavailable));
    assert!(!outbox::renew(&db.pool, &job, 60).await?);
    sqlx::query("UPDATE outbox SET leased_until=clock_timestamp()+interval '1 minute' WHERE id=$1")
        .bind(job.id)
        .execute(&db.pool)
        .await?;
    assert!(
        smtp.captured
            .emails
            .lock()
            .map_err(|e| e.to_string())?
            .is_empty()
    );

    let mut malformed = job.clone();
    malformed.payload = "{}".into();
    assert_eq!(worker.deliver(&malformed).await, Err(Error::Invalid));
    sqlx::query("UPDATE accounts SET email='updated@example.invalid' WHERE id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    worker.deliver(&job).await?;
    assert!(outbox::finish(&db.pool, &job, None, false).await?);
    {
        let messages = smtp.captured.emails.lock().map_err(|e| e.to_string())?;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].recipient, "updated@example.invalid");
    }
    db.close().await
}

fn form_revision(html: &str) -> Result<&str> {
    html.split_once("name=\"revision\" value=\"")
        .and_then(|(_, suffix)| suffix.split_once('"'))
        .map(|(revision, _)| revision)
        .ok_or(Error::Invalid)
}

#[tokio::test]
async fn postgres_report_note_editor_follows_target_and_restore_cut() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (week, now) = previous_closed_week();
    seed_report_journal(&db, now, week).await?;
    let app = http::router(configured_reports(&db));
    let path = "/en/account/journal/reports/notes";
    let session = format!("{path}?kind=session&id={}", id(3));
    let character = format!("{path}?kind=character&id={}", id(5));
    let (status, editor) = journal_request(&app, &session, "a", None).await?;
    assert_eq!(status, StatusCode::OK);
    let form = format!(
        "_csrf={}&revision={}&body=draft",
        "c".repeat(64),
        form_revision(&editor)?
    );
    assert_eq!(
        journal_request(&app, &character, "a", Some(&form)).await?.0,
        StatusCode::CONFLICT
    );
    sqlx::query("INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation,acknowledged_at) VALUES($1,'{}','00000000000000000001',now())")
        .bind(id(10)).execute(&db.pool).await?;
    assert_eq!(
        journal_request(&app, &session, "a", Some(&form)).await?.0,
        StatusCode::CONFLICT
    );
    let (status, editor) = journal_request(&app, &session, "a", None).await?;
    assert_eq!(status, StatusCode::OK);
    let fresh = format!(
        "_csrf={}&revision={}&body=draft",
        "c".repeat(64),
        form_revision(&editor)?
    );
    assert_eq!(
        journal_request(&app, &session, "a", Some(&fresh)).await?.0,
        StatusCode::NO_CONTENT
    );
    db.close().await
}

#[tokio::test]
async fn postgres_note_editors_refuse_stale_saves_and_clears() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (service, _) = db.service();
    let app = http::router(service);
    const NOTES: &str = "/en/account/journal/reports/notes";
    let token = "c".repeat(64);
    for (path, success) in [
        (
            "/en/account/journal/reports/weekly-note".into(),
            StatusCode::SEE_OTHER,
        ),
        (
            format!("{NOTES}?kind=session&id={}", id(3)),
            StatusCode::NO_CONTENT,
        ),
        (
            format!("{NOTES}?kind=character&id={}", id(4)),
            StatusCode::NO_CONTENT,
        ),
    ] {
        let (status, first_editor) = journal_request(&app, &path, "a", None).await?;
        assert_eq!(status, StatusCode::OK);
        let first = form_revision(&first_editor)?;
        let post = |actor, body: String| {
            let app = &app;
            let path = &path;
            async move {
                Ok::<_, Box<dyn std::error::Error>>(
                    journal_request(app, path, actor, Some(&body)).await?.0,
                )
            }
        };
        assert_eq!(
            post("a", format!("_csrf=bad&revision={first}&body=forged")).await?,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post("a", format!("_csrf={token}&revision=bad&body=forged")).await?,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let initial = format!("_csrf={token}&revision={first}&body=initial+draft");
        assert_eq!(post("a", initial.clone()).await?, success);

        let (_, page) = journal_request(&app, &path, "a", None).await?;
        let clear = format!("_csrf={token}&revision={}&body=", form_revision(&page)?);
        assert_eq!(post("a", clear.clone()).await?, success);
        let (_, empty) = journal_request(&app, &path, "a", None).await?;
        assert!(!empty.contains("initial draft"));
        assert_eq!(post("a", initial).await?, StatusCode::CONFLICT);

        let current = form_revision(&empty)?;
        let fresh = format!("_csrf={token}&revision={current}&body=newer+draft");
        let location = journal_form_redirect(&app, &path, &fresh).await?;
        assert_eq!(location.split('?').next(), path.split('?').next());
        assert_eq!(post("a", clear).await?, StatusCode::CONFLICT);
        let (_, saved) = journal_request(&app, &path, "a", None).await?;
        assert!(saved.contains("newer draft"));
    }
    db.close().await
}

#[tokio::test]
async fn postgres_report_email_refuses_stale_opt_in_after_withdrawal() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    // Weekly opt-ins need a worker advertising delivery.
    let _worker = weekly::register_worker(&db.pool).await?;
    let (service, _) = db.service();
    let app = http::router(service.clone());
    let path = "/en/account/journal/reports";
    let prefs = format!("{path}/email");
    let token = "c".repeat(64);
    let (status, page) = journal_request(&app, path, "a", None).await?;
    assert_eq!(status, StatusCode::OK);
    let first = form_revision(&page)?;
    for (form, expected) in [
        (
            format!("_csrf=bad&revision={first}&enabled=true"),
            StatusCode::FORBIDDEN,
        ),
        (
            format!("_csrf={token}&revision={first}&enabled=yes"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            journal_request(&app, &prefs, "a", Some(&form)).await?.0,
            expected
        );
    }
    let opt_in = format!("_csrf={token}&revision={first}&enabled=true");
    assert_eq!(
        journal_request(&app, &prefs, "a", Some(&opt_in)).await?.0,
        StatusCode::NO_CONTENT
    );
    assert!(service.email_enabled(id(1)).await?);
    let (_, page) = journal_request(&app, path, "a", None).await?;
    let withdraw = format!("_csrf={token}&revision={}", form_revision(&page)?);
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let older_week = now - (now - 345600).rem_euclid(604800) - 2 * 604800;
    let location =
        journal_form_redirect(&app, &format!("{prefs}?week={older_week}"), &withdraw).await?;
    assert_eq!(location, format!("{path}?week={older_week}"));
    assert_eq!(
        journal_request(&app, &prefs, "a", Some(&opt_in)).await?.0,
        StatusCode::CONFLICT
    );
    assert!(!service.email_enabled(id(1)).await?);
    db.close().await
}

#[tokio::test]
async fn postgres_journal_opt_out_preserves_owner_notes_and_goals() -> TestResult {
    use axum::{Extension, Router, middleware, routing::get};
    use oteryn_web::{
        csrf::CsrfConfig,
        session::{self, SessionLayer},
    };

    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (service, _) = db.service();
    let privacy_path = "/en/account/privacy?action=journal-opt-out";
    let journal_path = "/en/account/journal";
    let note_path = "/en/account/journal/reports/weekly-note";
    let old_note_path = format!("{note_path}?week={START}");
    let export_path = format!("{note_path}/export");
    let origin = "https://portal.example.test";
    let csrf = "c".repeat(64);
    let privacy = Router::new()
        .route(
            "/{lang}/account/privacy",
            get(|| async { StatusCode::NO_CONTENT }).post(|| async { StatusCode::NO_CONTENT }),
        )
        .route_layer(crate::store::opt_out::privacy(db.pool.clone()))
        .route_layer(middleware::from_fn_with_state(
            SessionLayer::new(db.pool.clone()),
            session::middleware,
        ));
    let app = http::router(service)
        .merge(crate::progress::web::router(db.pool.clone()))
        .merge(privacy)
        .layer(Extension(CsrfConfig {
            trusted_origins: vec![origin.into()],
            ..Default::default()
        }));
    let send = |path: &str, form: Option<String>| {
        let app = app.clone();
        let request = Request::builder().uri(path).header(
            header::COOKIE,
            format!("__Host-oteryn_session={}", "a".repeat(64)),
        );
        async move {
            let request = match form {
                Some(form) => request
                    .method("POST")
                    .header(header::ORIGIN, origin)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(form))?,
                None => request.body(Body::empty())?,
            };
            let response = app.oneshot(request).await?;
            let status = response.status();
            let body = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
            Ok::<_, Box<dyn std::error::Error>>((status, body))
        }
    };
    let note_form = |revision, body| Some(format!("_csrf={csrf}&revision={revision}&body={body}"));
    let goal_form = |title| {
        Some(format!(
            "_csrf={csrf}&request_id={}&kind=level&title={title}&remind_on=",
            Uuid::now_v7()
        ))
    };

    assert_eq!(
        send(&old_note_path, note_form(0, "before-note")).await?.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        send(journal_path, goal_form("before-goal")).await?.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        send(privacy_path, Some("_csrf=invalid".into())).await?.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(privacy_path, Some(format!("_csrf={csrf}"))).await?.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        send(note_path, note_form(1, "after-note")).await?.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        send(journal_path, goal_form("after-goal")).await?.0,
        StatusCode::SEE_OTHER
    );

    let retention = crate::retention::Retention(db.pool.clone());
    retention.expire_batch().await?;
    let (status, exported) = send(&export_path, None).await?;
    assert_eq!(status, StatusCode::OK);
    let exported: Vec<serde_json::Value> = serde_json::from_str(&exported)?;
    assert_eq!(
        exported
            .iter()
            .map(|note| note["body"].as_str())
            .collect::<Vec<_>>(),
        [Some("after-note"), Some("before-note")]
    );
    let (status, journal) = send(journal_path, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(journal.contains("before-goal"));
    assert!(journal.contains("after-goal"));

    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    retention.expire_batch().await?;
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM pd_weekly_notes),(SELECT count(*) FROM pd_journal_goals)",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(counts, (0, 0));
    db.close().await
}

#[tokio::test]
async fn postgres_ordinary_expiry_removes_session_note_and_keeps_character_note() -> TestResult {
    use crate::authority::tests::across_restore;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let week = now - (now - 345600).rem_euclid(604800) - 604800;
    seed_report_journal(&db, now, week).await?;
    let app = http::configured_router_from(db.pool.clone(), |key| match key {
        "OTERYN_JOURNAL_REPORTS_ENABLED" => Some("true".into()),
        "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY" => Some("game.test".into()),
        _ => None,
    });
    let session_note = format!(
        "/en/account/journal/reports/notes?kind=session&id={}",
        id(3)
    );
    let character_note = format!(
        "/en/account/journal/reports/notes?kind=character&id={}",
        id(5)
    );
    assert_eq!(
        journal_request(&app, &session_note, "b", None).await?.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        journal_request(
            &app,
            "/en/account/journal/reports/notes?kind=session&id=invalid",
            "a",
            None
        )
        .await?
        .0,
        StatusCode::BAD_REQUEST
    );
    for (path, body) in [(&session_note, "session"), (&character_note, "character")] {
        let (status, page) =
            across_restore(&db.pool, id(1), journal_request(&app, path, "a", None)).await?;
        assert_eq!(status, StatusCode::OK);
        let form = format!(
            "_csrf={}&revision={}&body={body}",
            "c".repeat(64),
            form_revision(&page)?
        );
        assert_eq!(
            across_restore(
                &db.pool,
                id(1),
                journal_request(&app, path, "a", Some(&form))
            )
            .await?
            .0,
            StatusCode::NO_CONTENT
        );
    }
    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '5 min' WHERE account_id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    let download = || async {
        use oteryn_identity::export::{ExportConfig, stream_download};
        let body = stream_download(&db.pool, &ExportConfig { enabled: true }, &"a".repeat(64))
            .await
            .map_err(|status| status.to_string())?;
        let data: serde_json::Value =
            serde_json::from_slice(&to_bytes(body, 4 * 1024 * 1024).await?)?;
        Ok::<_, Box<dyn std::error::Error>>(data)
    };
    assert_eq!(
        download().await?["pd_report_notes"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    let retention = crate::retention::Retention(db.pool.clone());
    retention.expire_batch().await?;
    assert!(
        journal_request(&app, &session_note, "a", None)
            .await?
            .1
            .contains("session</textarea>")
    );
    sqlx::query("UPDATE pd_g9_records SET expires_at=$1 WHERE record_kind='HUNT_SEGMENT'")
        .bind(now)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        journal_request(&app, &session_note, "a", None).await?.0,
        StatusCode::NOT_FOUND
    );
    let exported = download().await?;
    let notes = exported["pd_report_notes"]
        .as_array()
        .ok_or("missing notes")?;
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["body"], "character");

    sqlx::query("UPDATE accounts SET journal_opted_out=true WHERE id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    assert_eq!(
        download().await?["pd_report_notes"],
        exported["pd_report_notes"]
    );
    retention.expire_batch().await?;
    let notes: Vec<String> = sqlx::query_scalar("SELECT body FROM pd_report_notes ORDER BY body")
        .fetch_all(&db.pool)
        .await?;
    assert_eq!(notes, ["character"]);
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_note_navigation_keeps_week_and_honors_reports_flag() -> TestResult {
    use oteryn_ui::{Group, Registry};
    use oteryn_web::{chrome, session::SessionLayer};

    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let week = now - (now - 345600).rem_euclid(604800) - 3 * 604800;
    let week_text = week.to_string();
    let encoded = format!("%{:02X}{}", week_text.as_bytes()[0], &week_text[1..]);
    let uri = format!("/en/account/journal/reports/weekly-note?week={encoded}");
    for enabled in [false, true] {
        let (mut service, _) = db.service();
        service.flags.enabled = enabled;
        let mut registry = Registry::default();
        registry.account = true;
        registry.section(
            enabled,
            "reports",
            "shell-reports",
            "account/journal/reports",
            Group::Account,
            false,
        );
        registry.section(
            true,
            "weekly-notes",
            "shell-weekly-notes",
            "account/journal/reports/weekly-note",
            Group::Account,
            false,
        );
        let app = http::router(service).layer(axum::middleware::from_fn_with_state(
            chrome::Shell {
                registry,
                sessions: SessionLayer::new(db.pool.clone()),
            },
            chrome::middleware,
        ));
        let response = app
            .oneshot(
                Request::get(&uri)
                    .header(header::ACCEPT, "text/html")
                    .header(
                        header::COOKIE,
                        format!("__Host-oteryn_session={}", "a".repeat(64)),
                    )
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains(&format!(
            "href=\"/pl/account/journal/reports/weekly-note?week={week}\" lang=\"pl\""
        )));
        assert_eq!(
            html.contains(&format!("href=\"../reports?week={week}\"")),
            enabled
        );
        assert_eq!(
            html.contains(&format!("href=\"/en/account/journal/reports?week={week}\"")),
            enabled
        );
        assert!(!html.contains("href=\"../reports\""));
    }
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_note_outside_report_retention_keeps_note_and_hides_reports() -> TestResult
{
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let (service, _) = db.service();
    let mut registry = oteryn_ui::Registry::default();
    registry.account = true;
    registry.section(
        true,
        "reports",
        "shell-reports",
        "account/journal/reports",
        oteryn_ui::Group::Account,
        false,
    );
    let app = http::router(service).layer(axum::middleware::from_fn_with_state(
        oteryn_web::chrome::Shell {
            registry,
            sessions: oteryn_web::session::SessionLayer::new(db.pool.clone()),
        },
        oteryn_web::chrome::middleware,
    ));
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let week = now - (now - 345600).rem_euclid(604800) - 16 * 604800;
    let path = format!("/en/account/journal/reports/weekly-note?week={week}");
    let form = format!("_csrf={}&revision=0&body=Retained+note", "c".repeat(64));
    assert_eq!(
        journal_request(&app, &path, "a", Some(&form)).await?.0,
        StatusCode::SEE_OTHER
    );
    let (status, html) = journal_request(&app, &path, "a", None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("href=\"../reports?week="));
    assert!(!html.contains("href=\"/en/account/journal/reports?week="));
    let alternate = format!("/pl/account/journal/reports/weekly-note?week={week}");
    assert!(html.contains(&format!("href=\"{alternate}\" lang=\"pl\"")));
    let (status, switched) = journal_request(&app, &alternate, "a", None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(switched.contains("Retained note"));
    let (status, exported) = journal_request(
        &app,
        "/pl/account/journal/reports/weekly-note/export?format=json",
        "a",
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let exported: serde_json::Value = serde_json::from_str(&exported)?;
    assert_eq!(exported[0]["body"], "Retained note");
    assert_eq!(exported[0]["week_start"], week);
    db.close().await
}

async fn journal_form_redirect(
    app: &axum::Router,
    path: &str,
    form: &str,
) -> std::result::Result<String, Box<dyn std::error::Error>> {
    let response = app
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::ACCEPT, "text/html")
                .header(
                    header::COOKIE,
                    format!("__Host-oteryn_session={}", "a".repeat(64)),
                )
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form.to_owned()))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    Ok(response.headers()[header::LOCATION].to_str()?.to_owned())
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
    struct Sender(Mutex<Vec<(Uuid, String, Option<String>)>>);
    impl EmailSender for Sender {
        fn send<'a>(&'a self, email: &'a Email) -> NotifyFuture<'a, ()> {
            Box::pin(async move {
                self.0
                    .lock()
                    .map_err(|_| "mail capture unavailable")?
                    .push((email.id, email.text.clone(), email.unsubscribe.clone()));
                Ok(())
            })
        }
    }

    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    // Weekly opt-ins need a worker advertising delivery.
    let _worker = weekly::register_worker(&db.pool).await?;
    let (service, source) = db.service();
    let revision = sqlx::query_scalar("SELECT pd_report_email_revision FROM accounts WHERE id=$1")
        .bind(id(1))
        .fetch_one(&db.pool)
        .await?;
    service.email_preference(id(1), revision, true).await?;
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
    // Unsubscribe bases outside the localized routes cannot be used for weekly mail.
    for base in [
        "https://portal.example.invalid/other",
        "https://user@portal.example.invalid/unsubscribe",
    ] {
        let unsubscribe = Unsubscribe::new(vec![7; 32], base.into()).map_err(|e| e.to_string())?;
        assert!(matches!(
            weekly::WeeklyEmail::new(
                service.clone(),
                sender.clone(),
                unsubscribe,
                "https://portal.example.invalid".into(),
            ),
            Err(Error::Invalid)
        ));
    }
    let mut disabled = service.clone();
    disabled.flags.weekly_email = false;
    let disabled = weekly_worker(disabled, sender.clone())?;
    disabled.clean().await?;
    assert!(outbox::claim(&db.pool, 1, 60).await?.is_empty());

    weekly_worker(service.clone(), sender.clone())?
        .clean()
        .await?;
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
    sqlx::query("UPDATE outbox SET leased_until=clock_timestamp()-interval '1 second' WHERE id=$1")
        .bind(job_id)
        .execute(&db.pool)
        .await?;
    let restarted = PgPool::connect_with(
        db.pool
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", &db.schema)]),
    )
    .await?;
    let jobs = outbox::claim(&restarted, 1, 60).await?;
    let [job] = jobs.as_slice() else {
        return Err("expected one reclaimed weekly email".into());
    };
    assert_eq!((job.id, job.attempts), (job_id, 2));
    assert_eq!(disabled.deliver(job).await?, weekly::Delivery::Complete);
    assert!(
        sender
            .0
            .lock()
            .map_err(|_| "mail capture unavailable")?
            .is_empty()
    );

    let worker = weekly_worker(
        Reports {
            pool: restarted.clone(),
            ..service.clone()
        },
        sender.clone(),
    )?;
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
    let mut disabled = service.clone();
    disabled.flags.weekly_email = false;
    assert_eq!(
        weekly_worker(disabled, sender.clone())?
            .deliver(job)
            .await?,
        weekly::Delivery::Complete
    );
    assert!(
        sender
            .0
            .lock()
            .map_err(|_| "mail capture unavailable")?
            .is_empty()
    );

    sqlx::query("UPDATE outbox SET leased_until=clock_timestamp()-interval '1 second' WHERE id=$1")
        .bind(job.id)
        .execute(&db.pool)
        .await?;
    assert!(!outbox::finish(&db.pool, job, None, false).await?);
    let reclaimed = outbox::claim(&db.pool, 1, 60).await?;
    let [retry] = reclaimed.as_slice() else {
        return Err("expected the expired weekly email claim to be reclaimed".into());
    };
    assert_eq!(retry.id, job.id);
    assert_eq!(retry.attempts, job.attempts + 1);
    drop(worker);
    let worker = weekly_worker(service, sender.clone())?;
    let job = retry;
    assert_eq!(worker.deliver(job).await?, weekly::Delivery::Complete);
    assert!(outbox::finish(&db.pool, job, None, false).await?);
    assert!(outbox::claim(&db.pool, 1, 60).await?.is_empty());
    let emails = sender
        .0
        .lock()
        .map_err(|_| "mail capture unavailable")?
        .clone();
    assert_eq!(emails.len(), 1);
    assert_eq!(emails[0].0, job_id);
    let delivery: serde_json::Value = serde_json::from_str(&job.payload)?;
    let week = delivery["week_start"].as_i64().ok_or("missing week")?;
    assert!(
        emails[0]
            .1
            .contains(&format!("/pl/account/journal/reports?week={week}"))
    );
    let unsubscribe = emails[0].2.as_deref().ok_or("missing unsubscribe link")?;
    assert!(
        unsubscribe.starts_with("https://portal.example.test/pl/unsubscribe?token="),
        "{unsubscribe}"
    );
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
    restarted.close().await;
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_email_shows_selected_delivery_status_to_owner() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let (mut service, _) = db.service();
    service.source = Arc::new(DenySource);
    let app = http::router(service);
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let week = now - (now - 345600).rem_euclid(604800) - 604800;
    sqlx::query("INSERT INTO pd_report_deliveries (account_id,week_start) VALUES ($1,$2)")
        .bind(id(1))
        .bind(week)
        .execute(&db.pool)
        .await?;
    let job: Uuid = sqlx::query_scalar(
        "INSERT INTO outbox (kind,payload,idempotency_key) VALUES ($1,$2,$3) RETURNING id",
    )
    .bind(weekly::DELIVERY_JOB)
    .bind(serde_json::json!({"account_id": id(1), "week_start": week}))
    .bind(format!("{}:{week}", id(1)))
    .fetch_one(&db.pool)
    .await?;
    let key = "email-delivery-queued";
    let uri =
        |locale: Locale, week| format!("/{}/account/journal/reports?week={week}", locale.code());
    let path = uri(Locale::En, week);
    let (status, html) = journal_request(&app, &path, "a", None).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(html.contains("This week’s email is queued."));
    for (account, week) in [("b", week), ("a", week - 604800)] {
        let (_, html) = journal_request(&app, &uri(Locale::En, week), account, None).await?;
        assert!(!html.contains(&render::message(Locale::En, key)?));
    }
    sqlx::query("UPDATE outbox SET state='done' WHERE id=$1")
        .bind(job)
        .execute(&db.pool)
        .await?;
    let (_, html) = journal_request(&app, &path, "a", None).await?;
    assert!(html.contains(&render::message(Locale::En, "email-delivery-skipped")?));
    for (confirmed, key) in [
        (false, "email-delivery-unconfirmed"),
        (true, "email-delivery-sent"),
    ] {
        sqlx::query(
            "UPDATE pd_report_deliveries SET handoff_started_at=now(),
                 handoff_confirmed_at=CASE WHEN $2 THEN now() END WHERE account_id=$1",
        )
        .bind(id(1))
        .bind(confirmed)
        .execute(&db.pool)
        .await?;
        for locale in [Locale::En, Locale::Pl] {
            let (_, html) = journal_request(&app, &uri(locale, week), "a", None).await?;
            assert!(html.contains(&render::message(locale, key)?));
        }
    }
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_email_consent_without_a_readable_report() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    // Weekly opt-ins need a worker advertising delivery.
    let _worker = weekly::register_worker(&db.pool).await?;
    let (mut service, _) = db.service();
    service.source = Arc::new(DenySource);
    let app = http::router(service.clone());
    let path = "/en/account/journal/reports";
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let week = now - (now - 345600).rem_euclid(604800) - 604800;
    let selected = format!("{path}?week={week}");
    let cookie = format!("__Host-oteryn_session={}", "a".repeat(64));
    let report = async |app: &axum::Router| -> TestResult<String> {
        let response = app
            .clone()
            .oneshot(
                Request::get(&selected)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        Ok(String::from_utf8(
            to_bytes(response.into_body(), 32768).await?.to_vec(),
        )?)
    };
    let post = async |app: &axum::Router, form: String| -> TestResult<StatusCode> {
        Ok(app
            .clone()
            .oneshot(
                Request::post(format!("{path}/email"))
                    .header(header::COOKIE, &cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(form))?,
            )
            .await?
            .status())
    };
    let csrf = "c".repeat(64);
    let first = report(&app).await?;
    assert!(first.contains("name=\"enabled\""));
    assert!(first.contains("Turn on News emails"));
    assert!(first.contains("name=\"revision\" value=\"0\""));
    let subscribe = format!("_csrf={csrf}&enabled=true&revision=0&week={week}");
    assert_eq!(
        post(&app, "enabled=true&revision=0".into()).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&app, format!("_csrf={csrf}&enabled=bad&revision=0")).await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let response = app
        .clone()
        .oneshot(
            Request::post(format!("{path}/email"))
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(subscribe.clone()))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], selected);
    assert!(service.email_state(id(1)).await?.enabled);

    let mut no_delivery = service.clone();
    no_delivery.flags.weekly_email = false;
    let no_delivery = http::router(no_delivery);
    let settings = report(&no_delivery).await?;
    assert!(settings.contains("Weekly email delivery is unavailable."));
    assert!(settings.contains("Withdraw weekly email consent"));
    assert!(!settings.contains("name=\"enabled\""));

    let mut no_reports = service.clone();
    no_reports.flags.enabled = false;
    let no_reports = http::router(no_reports);
    assert!(
        report(&no_reports)
            .await?
            .contains("Withdraw weekly email consent")
    );
    assert_eq!(
        post(&no_reports, format!("_csrf={csrf}&revision=1")).await?,
        StatusCode::NO_CONTENT
    );
    assert_eq!(post(&app, subscribe).await?, StatusCode::CONFLICT);
    assert_eq!(
        post(
            &no_delivery,
            format!("_csrf={csrf}&enabled=true&revision=2")
        )
        .await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let state = service.email_state(id(1)).await?;
    assert!(!state.enabled);
    assert_eq!(state.revision, 2);
    db.close().await
}

#[tokio::test]
async fn postgres_weekly_note_quota_rolls_back_if_session_expires_during_write() -> TestResult {
    use sha2::{Digest, Sha256};
    use std::time::Duration;

    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let (service, _) = db.service();
    let app = http::router(service);
    let path = "/en/account/journal/reports/weekly-note";
    let form = format!("_csrf={}&revision=0&body=Private+note", "c".repeat(64));
    sqlx::raw_sql(
        "CREATE FUNCTION wait_for_note_quota() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN PERFORM pg_advisory_xact_lock(1888000001); RETURN NULL; END $$;
         CREATE TRIGGER wait_for_note_quota BEFORE INSERT ON web_rate_limits
         FOR EACH STATEMENT EXECUTE FUNCTION wait_for_note_quota()",
    )
    .execute(&db.pool)
    .await?;
    let mut blocker = db.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(1888000001)")
        .execute(&mut *blocker)
        .await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    let hash = Sha256::digest("a".repeat(64).as_bytes()).to_vec();
    let (response, release) = tokio::join!(journal_request(&app, path, "a", Some(&form)), async {
        tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                    )
                    .bind(pid)
                    .fetch_one(&db.pool)
                    .await?;
                    if waiting {
                        break Ok::<_, sqlx::Error>(());
                    }
                    tokio::task::yield_now().await;
                }
            }).await??;
        sqlx::query("UPDATE web_sessions SET idle_expires_at=clock_timestamp() WHERE id_hash=$1")
            .bind(&hash)
            .execute(&mut *blocker)
            .await?;
        blocker.commit().await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    });
    release?;
    let written = || async {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT count(*) FROM web_rate_limits WHERE limiter_name='journal-weekly-note-save'),
                    (SELECT count(*) FROM pd_weekly_notes)",
        )
        .fetch_one(&db.pool)
        .await
    };
    assert_eq!(written().await?, (0, 0));
    assert_eq!(response?.0, StatusCode::FORBIDDEN);

    sqlx::query("UPDATE web_sessions SET idle_expires_at=clock_timestamp()+interval '1 hour' WHERE id_hash=$1")
        .bind(hash)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        journal_request(&app, path, "a", Some(&form)).await?.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(written().await?, (1, 1));
    db.close().await
}

#[tokio::test]
async fn postgres_language_switch_keeps_note_target() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (service, _) = db.service();
    let app = http::router(service).layer(axum::middleware::from_fn_with_state(
        oteryn_web::chrome::Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: oteryn_web::session::SessionLayer::new(db.pool.clone()),
        },
        oteryn_web::chrome::middleware,
    ));
    let query = format!("kind=session&id={}", id(3));
    for (lang, other) in [("en", "pl"), ("pl", "en")] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/account/journal/reports/notes?{query}"))
                    .header(header::ACCEPT, "text/html")
                    .header(
                        header::COOKIE,
                        format!("__Host-oteryn_session={}", "a".repeat(64)),
                    )
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        let link = format!("/{other}/account/journal/reports/notes?{query}");
        assert!(
            html.contains(&format!(
                "href=\"{}\" lang=\"{other}\"",
                link.replace('&', "&#38;")
            )),
            "{html}"
        );
    }
    db.close().await
}
