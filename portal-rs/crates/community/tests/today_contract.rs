#![allow(clippy::unwrap_used, clippy::expect_used)]
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    response::Response,
    routing::get,
};
use oteryn_community::today::{self, Config, Error};
use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
use sqlx::PgPool;
use std::sync::Arc;
use time::OffsetDateTime;
use tower::ServiceExt;
use uuid::Uuid;
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const WORLD: &str = "01934f10-7c02-7001-805b-3b1122334401";
fn config() -> Config {
    Config {
        ingest_enabled: true,
        public_enabled: true,
        source_authority: "oteryn:game:primary".into(),
        worlds: [Uuid::parse_str(WORLD).unwrap()].into(),
    }
}
fn app(db: PgPool, c: Config) -> Router {
    today::router(
        db,
        Arc::new(
            IdentityMap::new(vec![Binding {
                identity: Identity::san("daily-test").unwrap(),
                group: "game-public".into(),
            }])
            .unwrap(),
        ),
        c,
    )
}
fn at() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}
fn snapshot(now: i64, epoch: u64, revision: u64) -> String {
    format!(
        r#"{{"contract_version":2,"operation":"PublishWorldDailyV2","source_authority":"oteryn:game:primary","world_id":"{WORLD}","projection_epoch":"{epoch}","projection_revision":"{revision}","source_observed_at":"{now}","daily":[{{"reset_epoch":"1","effective_from":"{}","effective_until":"{}","creature_key":"rat","boss_key":"boss","history_complete_from":"{}","history":[{{"reset_epoch":"0","effective_from":"{}","effective_until":"{}","creature_key":"rat","boss_key":"boss"}}],"raids":[{{"raid_key":"raid:badger","started_at":"{}","scheduled_at":"{}","state":"running"}}]}}]}}"#,
        now - 100,
        now + 100,
        now - 200,
        now - 200,
        now - 100,
        now - 10,
        now - 10
    )
}
fn watermark(now: i64, epoch: u64) -> String {
    format!(
        r#"{{"contract_version":2,"operation":"PublishPublicProjectionWatermarkV2","source_authority":"oteryn:game:primary","family":"world_daily","projection_epoch":"{epoch}","complete_through":"{now}","observed_at":"{now}"}}"#
    )
}
async fn send(app: Router, path: &str, body: String, identity: Option<&str>) -> Response {
    let mut r = Request::post(format!("/internal/v2/game-public/{path}"))
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    if let Some(identity) = identity {
        r.extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(
                Identity::san(identity).unwrap(),
            ));
    }
    app.oneshot(r).await.unwrap()
}
async fn ack(app: Router, path: &str, body: String, result: &str) {
    let r = send(app, path, body, Some("daily-test")).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(r.into_body(), 1024).await.unwrap(),
        format!(r#"{{"contract_version":2,"result":"{result}"}}"#)
    );
}
async fn empty(r: Response, status: StatusCode) {
    assert_eq!(r.status(), status);
    assert!(
        r.headers()["cache-control"]
            .to_str()
            .unwrap()
            .contains("no-store")
    );
    assert!(to_bytes(r.into_body(), 1024).await.unwrap().is_empty());
}
struct Database {
    root: PgPool,
    db: PgPool,
    schema: String,
}
impl Database {
    async fn new() -> Result<Option<Self>> {
        Self::with_schema(false).await
    }

    async fn with_schema(full: bool) -> Result<Option<Self>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("Skipping Today PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let root = PgPool::connect(&url).await?;
        // Identifier contains only a fixed prefix and generated hexadecimal digits.
        let schema = format!("today_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await?;
        let db = PgPool::connect_with(
            root.connect_options()
                .as_ref()
                .clone()
                .options([("search_path", schema.as_str())]),
        )
        .await?;
        let migrations = [
            include_str!("../../../migrations/20261105151225_t14_world_store.sql"),
            concat!(
                include_str!("../../../migrations/20261105180000_t24_public_snapshots.sql"),
                include_str!(
                    "../../../migrations/20261115120019_fix_a2-l8_projection_conflicts.sql"
                )
            ),
            include_str!("../../../migrations/20261105190000_t25_world_registry.sql"),
            include_str!("../../../migrations/20261105220207_t14c_world_names.sql"),
            include_str!("../../../migrations/20261105231303_t88_world_daily.sql"),
            include_str!("../../../migrations/20261115110016_fix_w2a_ingest_budget.sql"),
        ];
        if full {
            oteryn_db::migrate(&db).await?;
        } else {
            for migration in migrations {
                sqlx::raw_sql(migration).execute(&db).await?;
            }
        }
        sqlx::query("INSERT INTO world_status(id,name) VALUES ($1,'Test World')")
            .bind(Uuid::parse_str(WORLD)?)
            .execute(&db)
            .await?;
        let version = Uuid::now_v7();
        sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES ($1,$2,'ready')")
            .bind(version)
            .bind("a".repeat(40))
            .execute(&db)
            .await?;
        sqlx::query("UPDATE world_active_version SET version_id=$1")
            .bind(version)
            .execute(&db)
            .await?;
        for (kind, key, en, pl) in [
            ("Creature", "rat", "Rat", "Szczur"),
            ("Creature", "boss", "Boss", "Boss PL"),
            ("Raid", "raid:badger", "Badger raid", "Rajd borsuków"),
        ] {
            sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES ($1,$2,$3,'{}',true)").bind(version).bind(kind).bind(key).execute(&db).await?;
            sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES ($1,$2,true)")
                .bind(kind)
                .bind(key)
                .execute(&db)
                .await?;
            sqlx::query("INSERT INTO world_admin_names(kind,key,en,pl) VALUES ($1,$2,$3,$4)")
                .bind(kind)
                .bind(key)
                .bind(en)
                .bind(pl)
                .execute(&db)
                .await?;
        }
        eprintln!("Today PostgreSQL test started");
        Ok(Some(Self { root, db, schema }))
    }
    async fn close(self) -> Result {
        self.db.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema).await?;
        self.root.close().await;
        Ok(())
    }
    async fn publish(&self, now: i64) {
        let a = app(self.db.clone(), config());
        ack(a.clone(), "world-daily", snapshot(now, 2, 17), "accepted").await;
        ack(a, "watermark", watermark(now, 2), "accepted").await;
    }
    async fn view(&self, now: i64) -> std::result::Result<today::DailyView, Error> {
        today::read(
            &self.db,
            &config(),
            Uuid::parse_str(WORLD).unwrap(),
            "en",
            now,
        )
        .await
    }
}
#[tokio::test]
async fn today_transport_refusals_and_bad_input() -> Result {
    let db = PgPool::connect_lazy("postgres://portal@127.0.0.1:1/unreachable")?;
    let a = app(db.clone(), config());
    empty(
        send(a.clone(), "world-daily", snapshot(at(), 2, 17), None).await,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    empty(
        send(
            a.clone(),
            "world-daily",
            snapshot(at(), 2, 17),
            Some("other"),
        )
        .await,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    for (path, body) in [
        ("world-daily", "x".repeat(131073)),
        ("watermark", "x".repeat(513)),
        ("world-daily", "{}".into()),
        (
            "watermark",
            watermark(at(), 2).replace("world_daily", "unknown"),
        ),
        (
            "world-daily",
            snapshot(at(), 2, 17).replace("\"contract_version\":2", "\"contract_version\":1"),
        ),
    ] {
        empty(
            send(a.clone(), path, body, Some("daily-test")).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    for (name, value) in [
        ("content-length", "131073"),
        ("content-length", "01"),
        ("content-length", "1"),
        ("content-encoding", "gzip"),
        ("transfer-encoding", "chunked"),
    ] {
        let request = Request::post("/internal/v2/game-public/world-daily")
            .header("content-type", "application/json")
            .header(name, value)
            .extension(VerifiedClient::from_verified_tls13_http11(Identity::san(
                "daily-test",
            )?))
            .body(Body::from(snapshot(at(), 2, 17)))?;
        empty(a.clone().oneshot(request).await?, StatusCode::BAD_REQUEST).await;
    }
    let mut disabled = config();
    disabled.ingest_enabled = false;
    empty(
        send(
            app(db, disabled),
            "world-daily",
            snapshot(at(), 2, 17),
            Some("daily-test"),
        )
        .await,
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    Ok(())
}
#[tokio::test]
async fn today_disabled_keeps_editorial_and_daily_status_without_database() -> Result {
    let db = PgPool::connect_lazy("postgres://portal@127.0.0.1:1/unreachable")?;
    let a = today::mount(
        Router::new().route(
            "/pl/today",
            get(|| async { axum::response::Html("<body><main>Editorial</main></body>") }),
        ),
        db,
        Config::default(),
    );
    let r = a
        .oneshot(Request::get("/pl/today").body(Body::empty())?)
        .await?;
    assert_eq!(r.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(r.into_body(), 8192).await?.to_vec())?;
    assert!(html.contains("<main>Editorial"));
    assert!(html.contains("Dzienne dane świata są teraz niedostępne."));
    assert!(html.contains("name=\"date\""));
    assert!(!html.contains("<header>"));
    Ok(())
}
#[tokio::test]
async fn today_postgres_success_replay_history_and_public_render() -> Result {
    let Some(d) = Database::new().await? else {
        return Ok(());
    };
    let now = at();
    d.publish(now).await;
    let a = app(d.db.clone(), config());
    ack(a.clone(), "world-daily", snapshot(now, 2, 17), "accepted").await;
    ack(
        a.clone(),
        "world-daily",
        snapshot(now, 2, 17).replace(
            &format!("\"source_observed_at\":\"{now}\""),
            &format!("\"source_observed_at\":\"{}\"", now + 1),
        ),
        "accepted",
    )
    .await;
    let v = d.view(now).await.unwrap();
    assert_eq!(v.current.creature, "Rat");
    assert_eq!(v.history.len(), 1);
    assert_eq!(v.raids[0].name, "Badger raid");
    let page = oteryn_content::today::router(d.db.clone());
    let r = today::mount(page, d.db.clone(), config())
        .oneshot(Request::get("/pl/today").body(Body::empty())?)
        .await?;
    let html = String::from_utf8(to_bytes(r.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Ogłoszenia"));
    assert!(html.contains("Aktualności"));
    assert!(html.contains("Szczur"));
    assert!(html.contains("Historia wzmocnień"));
    assert!(html.contains("Nadchodzące rajdy"));
    assert!(html.contains("Rozpoczęcie (UTC)"));
    assert!(html.contains("name=\"world\""));
    assert!(html.contains("Część źródeł jest niedostępna."));
    assert!(!html.contains("Wszystkie źródła są teraz niedostępne."));
    assert!(!html.contains("<header>"));
    let widget = html
        .find("<aside class=\"op-theme op-card op-stack\" aria-label=")
        .ok_or("missing daily widget")?;
    let main = html.find("<main").ok_or("missing main landmark")?;
    assert!(widget < main);
    assert!(!html.contains("reset_epoch"));
    let page = today::mount(
        oteryn_content::today::router(d.db.clone()),
        d.db.clone(),
        config(),
    );
    for (path, locale, widget) in [
        ("/today", "en", "Today in the world"),
        ("/today?lang=pl", "pl", "Dziś na świecie"),
    ] {
        let localized = page
            .clone()
            .oneshot(
                Request::get(path)
                    .header("accept-language", "en")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(localized.status(), StatusCode::OK);
        assert_eq!(localized.headers()["content-language"], locale);
        let localized = String::from_utf8(to_bytes(localized.into_body(), 65536).await?.to_vec())?;
        assert!(localized.contains(&format!("<html lang=\"{locale}\"")));
        assert!(localized.contains(&format!("aria-label=\"{widget}\"")));
    }
    if let Ok(path) = std::env::var("PORTAL_TODAY_RENDER_PATH") {
        std::fs::write(path, &html)?;
    }
    ack(a, "world-daily", snapshot(now, 2, 16), "superseded").await;
    d.close().await
}
#[tokio::test]
async fn today_postgres_conflict_quarantines_after_commit_and_retry() -> Result {
    let Some(d) = Database::new().await? else {
        return Ok(());
    };
    let now = at();
    d.publish(now).await;
    let a = app(d.db.clone(), config());
    empty(
        send(
            a.clone(),
            "world-daily",
            snapshot(now, 2, 17).replace("\"creature_key\":\"rat\"", "\"creature_key\":\"boss\""),
            Some("daily-test"),
        )
        .await,
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(d.view(now).await.unwrap_err(), Error::Unavailable);
    ack(a.clone(), "world-daily", snapshot(now, 2, 17), "accepted").await;
    ack(a, "world-daily", snapshot(now, 2, 18), "accepted").await;
    assert_eq!(d.view(now).await.unwrap_err(), Error::Unavailable);
    d.close().await
}
async fn operator_session(db: &PgPool, role: &str) -> Result<(Uuid, String, String)> {
    let account = Uuid::now_v7();
    let session = Uuid::now_v7().simple().to_string().repeat(2);
    let grant = Uuid::now_v7().simple().to_string().repeat(2);
    let csrf = Uuid::now_v7().simple().to_string().repeat(2);
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
                 VALUES ($1,$2,'fixture','active',now(),'en')",
    )
    .bind(account)
    .bind(format!("{account}@example.test"))
    .execute(db)
    .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
    )
    .bind(account)
    .bind(role)
    .execute(db)
    .await?;
    sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES ($1,'x',true)")
        .bind(account)
        .execute(db)
        .await?;
    sqlx::query("INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
                 SELECT sha256(convert_to($2,'UTF8')),$1,generation,sha256('fixture'::bytea),'grant',now()+interval '10 minutes'
                 FROM account_mfa_totp WHERE account_id=$1")
        .bind(account).bind(&grant).execute(db).await?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,data,csrf_token,authorization_generation)
                 SELECT sha256(convert_to($2,'UTF8')),$1,now()+interval '10 minutes',now()+interval '10 minutes',
                        'test',jsonb_build_object('mfa_grant',$3::text),$4,native_security_generation FROM accounts WHERE id=$1")
        .bind(account).bind(&session).bind(grant).bind(&csrf).execute(db).await?;
    let cookie = format!("{}={session}", oteryn_web::session::COOKIE_NAME);
    Ok((account, cookie, csrf))
}

async fn reconcile_request(
    app: &Router,
    body: &serde_json::Value,
    cookie: &str,
    csrf: &str,
) -> Result<StatusCode> {
    Ok(app
        .clone()
        .oneshot(
            Request::post("/admin/today/reconcile")
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", cookie)
                .header("x-csrf-token", csrf)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))?,
        )
        .await?
        .status())
}

#[tokio::test]
async fn today_postgres_owner_reconciles_only_qualified_resync() -> Result {
    const OTHER: &str = "01934f10-7c02-7001-805b-3b1122334402";
    // The configured entry point reads process settings. Isolate them from parallel tests.
    if std::env::var_os("TODAY_RECONCILIATION_TEST_CHILD").is_none() {
        for enabled in ["true", "false"] {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "today_postgres_owner_reconciles_only_qualified_resync",
                    "--nocapture",
                ])
                .env("TODAY_RECONCILIATION_TEST_CHILD", "1")
                .env("OTERYN_ADMIN_PANEL", "true")
                .env("OTERYN_ADMIN_HOST", "staff.test")
                .env("OTERYN_MFA_KEY", "19".repeat(32))
                .env("APP_ENV", "testing")
                .env("OTERYN_ENV", "testing")
                .env("PORTAL_PUBLIC_PROJECTIONS_ENABLED", "true")
                .env("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY", "oteryn:game:primary")
                .env("PORTAL_WORLD_DAILY_INGEST_ENABLED", enabled)
                .env("PORTAL_WORLD_DAILY_PUBLIC_ENABLED", "true")
                .env("PORTAL_WORLD_DAILY_WORLDS", format!("{WORLD},{OTHER}"))
                .status()?;
            assert!(status.success());
        }
        return Ok(());
    }
    if !Config::configured().ingest_enabled {
        let db = PgPool::connect_lazy("postgres://portal@127.0.0.1:1/unreachable")?;
        let staff = today::configured_mount(Router::new(), db)?;
        assert_eq!(
            reconcile_request(&staff, &serde_json::json!({}), "", "").await?,
            StatusCode::NOT_FOUND
        );
        return Ok(());
    }
    let Some(d) = Database::with_schema(true).await? else {
        return Ok(());
    };
    let now = at();
    let c = Config::configured();
    sqlx::query("INSERT INTO world_status(id,name) VALUES ($1,'Second World')")
        .bind(Uuid::parse_str(OTHER)?)
        .execute(&d.db)
        .await?;
    let a = app(d.db.clone(), c.clone());
    let read = || today::read(&d.db, &c, Uuid::parse_str(WORLD).unwrap(), "en", now);
    let staff = today::configured_mount(Router::new(), d.db.clone())?;
    let (actor, owner_cookie, owner_csrf) = operator_session(&d.db, "platform_admin").await?;
    let (_, staff_cookie, staff_csrf) = operator_session(&d.db, "security_admin").await?;

    ack(
        a.clone(),
        "world-daily",
        snapshot(now - 2, 2, 17),
        "accepted",
    )
    .await;
    empty(
        send(
            a.clone(),
            "world-daily",
            snapshot(now - 2, 2, 17).replace("running", "done"),
            Some("daily-test"),
        )
        .await,
        StatusCode::CONFLICT,
    )
    .await;
    ack(
        a.clone(),
        "world-daily",
        snapshot(now - 2, 2, 18),
        "accepted",
    )
    .await;
    ack(a.clone(), "world-daily", snapshot(now, 3, 1), "accepted").await;
    assert_eq!(read().await.unwrap_err(), Error::Unavailable);
    let fingerprint: String =
        sqlx::query_scalar("SELECT encode(fingerprint,'hex') FROM today_snapshots")
            .fetch_one(&d.db)
            .await?;
    let mut proof = serde_json::json!({
        "source_authority": "oteryn:game:primary",
        "world_id": WORLD,
        "projection_epoch": "3",
        "projection_revision": "1",
        "fingerprint": fingerprint,
        "resync_started_at": (now - 1).to_string(),
        "complete_through": now.to_string()
    });

    assert_eq!(
        reconcile_request(&staff, &proof, &staff_cookie, &staff_csrf).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        reconcile_request(&staff, &proof, &owner_cookie, "").await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        reconcile_request(&staff, &proof, &owner_cookie, &owner_csrf).await?,
        StatusCode::CONFLICT,
        "a snapshot without a covering watermark cannot reconcile"
    );
    ack(a.clone(), "watermark", watermark(now, 3), "accepted").await;
    assert_eq!(
        reconcile_request(&staff, &proof, &owner_cookie, &owner_csrf).await?,
        StatusCode::CONFLICT,
        "the family watermark must cover a complete configured World baseline"
    );
    ack(
        a.clone(),
        "world-daily",
        snapshot(now, 3, 1).replace(WORLD, OTHER),
        "accepted",
    )
    .await;
    for (field, value) in [
        ("world_id", Uuid::now_v7().to_string()),
        ("source_authority", "oteryn:game:other".into()),
        ("projection_epoch", "2".into()),
        ("projection_revision", "2".into()),
        ("fingerprint", "00".repeat(32)),
        ("resync_started_at", (now + 1).to_string()),
        ("complete_through", (now - 60).to_string()),
    ] {
        let mut wrong = proof.clone();
        wrong[field] = value.into();
        assert_eq!(
            reconcile_request(&staff, &wrong, &owner_cookie, &owner_csrf).await?,
            StatusCode::CONFLICT,
            "{field}"
        );
        assert_eq!(read().await.unwrap_err(), Error::Unavailable);
    }

    // A contradiction at the candidate pair invalidates even its exact digest.
    empty(
        send(
            a.clone(),
            "world-daily",
            snapshot(now, 3, 1).replace("running", "done"),
            Some("daily-test"),
        )
        .await,
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(
        reconcile_request(&staff, &proof, &owner_cookie, &owner_csrf).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(read().await.unwrap_err(), Error::Unavailable);
    ack(a.clone(), "world-daily", snapshot(now, 3, 2), "accepted").await;
    proof["projection_revision"] = "2".into();
    assert_eq!(read().await.unwrap_err(), Error::Unavailable);

    sqlx::query("ALTER TABLE audit_log ADD CONSTRAINT reject_today_reconciliation CHECK (action <> 'today.quarantine.reconciled')")
        .execute(&d.db).await?;
    assert_eq!(
        reconcile_request(&staff, &proof, &owner_cookie, &owner_csrf).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(read().await.unwrap_err(), Error::Unavailable);
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT reject_today_reconciliation")
        .execute(&d.db)
        .await?;
    let (first, second) = tokio::join!(
        reconcile_request(&staff, &proof, &owner_cookie, &owner_csrf),
        reconcile_request(&staff, &proof, &owner_cookie, &owner_csrf),
    );
    let statuses = [first?, second?];
    assert!(statuses.contains(&StatusCode::NO_CONTENT));
    assert!(statuses.contains(&StatusCode::CONFLICT));
    assert_eq!(read().await.unwrap().current.creature, "Rat");
    ack(
        a.clone(),
        "world-daily",
        snapshot(now - 2, 2, 18),
        "superseded",
    )
    .await;
    ack(a, "world-daily", snapshot(now, 3, 2), "accepted").await;
    assert_eq!(
        reconcile_request(&staff, &proof, &owner_cookie, &owner_csrf).await?,
        StatusCode::CONFLICT
    );
    let (audited_actor, target, before, cut): (Uuid, String, serde_json::Value, serde_json::Value) = sqlx::query_as(
        "SELECT actor,target,before,after FROM audit_log WHERE action='today.quarantine.reconciled'",
    )
    .fetch_one(&d.db)
    .await?;
    assert_eq!(audited_actor, actor);
    assert_eq!(target, format!("today:oteryn:game:primary/{WORLD}"));
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='today.quarantine.reconciled'",
    )
    .fetch_one(&d.db)
    .await?;
    assert_eq!(audits, 1);
    assert_eq!(before["conflicted"], true);
    assert_eq!(before["projection_epoch"], "3");
    assert_eq!(before["projection_revision"], "1");
    assert_eq!(cut["conflicted"], false);
    assert_eq!(cut["projection_epoch"], proof["projection_epoch"]);
    assert_eq!(cut["projection_revision"], proof["projection_revision"]);
    assert_eq!(cut["fingerprint"], proof["fingerprint"]);
    assert_eq!(cut["complete_through"], proof["complete_through"]);
    d.close().await
}

#[tokio::test]
async fn today_postgres_freshness_interval_and_privacy_fences() -> Result {
    let Some(d) = Database::new().await? else {
        return Ok(());
    };
    let now = at();
    d.publish(now).await;
    assert!(d.view(now + 29).await.is_ok());
    assert_eq!(d.view(now + 30).await.unwrap_err(), Error::Unavailable);
    assert_eq!(d.view(now - 2).await.unwrap_err(), Error::Unavailable);
    let edge = snapshot(now, 2, 18)
        .replace(
            &format!("\"effective_from\":\"{}\"", now - 100),
            &format!("\"effective_from\":\"{now}\""),
        )
        .replace(
            &format!("\"effective_until\":\"{}\"", now + 100),
            &format!("\"effective_until\":\"{}\"", now + 3),
        )
        .replace(
            &format!("\"scheduled_at\":\"{}\"", now - 10),
            &format!("\"scheduled_at\":\"{now}\""),
        );
    let edge = edge.replace(
        &format!("\"started_at\":\"{}\"", now - 10),
        &format!("\"started_at\":\"{now}\""),
    );
    ack(app(d.db.clone(), config()), "world-daily", edge, "accepted").await;
    assert_eq!(d.view(now).await.unwrap_err(), Error::Unavailable);
    assert!(d.view(now + 1).await.is_ok());
    assert_eq!(d.view(now + 2).await.unwrap_err(), Error::Unavailable);
    ack(
        app(d.db.clone(), config()),
        "world-daily",
        snapshot(now, 2, 19),
        "accepted",
    )
    .await;

    sqlx::query("UPDATE world_visibility SET allowed=false WHERE key='boss'")
        .execute(&d.db)
        .await?;
    assert_eq!(d.view(now).await.unwrap_err(), Error::Unavailable);
    sqlx::query("UPDATE world_visibility SET allowed=true")
        .execute(&d.db)
        .await?;
    sqlx::query("DELETE FROM world_admin_names WHERE key='rat'")
        .execute(&d.db)
        .await?;
    assert_eq!(d.view(now).await.unwrap_err(), Error::Unavailable);
    d.close().await
}
#[tokio::test]
async fn today_postgres_epoch_raise_and_baseline_withdrawal() -> Result {
    let Some(d) = Database::new().await? else {
        return Ok(());
    };
    let now = at();
    d.publish(now).await;
    let a = app(d.db.clone(), config());
    ack(a.clone(), "watermark", watermark(now, 3), "accepted").await;
    assert_eq!(d.view(now).await.unwrap_err(), Error::Unavailable);
    ack(a.clone(), "world-daily", snapshot(now, 2, 99), "superseded").await;
    ack(a.clone(), "world-daily", snapshot(now, 3, 1), "accepted").await;
    assert!(d.view(now).await.is_ok());
    let raw = snapshot(now, 3, 2);
    let withdrawal = format!("{}\"daily\":[]}}", raw.split("\"daily\":").next().unwrap());
    ack(a, "world-daily", withdrawal, "accepted").await;
    assert_eq!(d.view(now).await.unwrap_err(), Error::Unavailable);
    d.close().await
}
#[tokio::test]
async fn today_postgres_bad_schema_scope_and_unknown_content() -> Result {
    let Some(d) = Database::new().await? else {
        return Ok(());
    };
    let now = at();
    let a = app(d.db.clone(), config());
    let raw = snapshot(now, 2, 17);
    for body in [
        format!("{raw}\n"),
        raw.replace("\"reset_epoch\":\"1\"", "\"reset_epoch\":\"01\""),
        raw.replace("running", "scheduled"),
        raw.replace(
            &format!("\"scheduled_at\":\"{}\"", now - 10),
            &format!("\"scheduled_at\":\"{}\"", now + 1),
        ),
        raw.replace("\"daily\":[", "\"extra\":0,\"daily\":["),
        raw.replace(
            "\"contract_version\":2",
            "\"contract_version\":2,\"contract_version\":2",
        ),
    ] {
        empty(
            send(a.clone(), "world-daily", body, Some("daily-test")).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    empty(
        send(
            a.clone(),
            "world-daily",
            raw.replace(WORLD, "01934f10-7c02-7001-805b-3b1122334402"),
            Some("daily-test"),
        )
        .await,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    ack(
        a.clone(),
        "world-daily",
        raw.replace("\"boss_key\":\"boss\"", "\"boss_key\":\"unknown\""),
        "accepted",
    )
    .await;
    ack(a, "watermark", watermark(now, 2), "accepted").await;
    assert_eq!(d.view(now).await.unwrap_err(), Error::Unavailable);
    d.close().await
}
#[tokio::test]
async fn today_postgres_data_unavailable_and_bad_query() -> Result {
    let Some(d) = Database::new().await? else {
        return Ok(());
    };
    let now = at();
    d.publish(now).await;
    let a = today::mount(Router::new(), d.db.clone(), config());
    for (path, status) in [
        ("/en/today/data", StatusCode::OK),
        ("/en/today/data?world=bad", StatusCode::BAD_REQUEST),
        ("/en/today/data?score=1", StatusCode::BAD_REQUEST),
        ("/en/today/widget", StatusCode::OK),
    ] {
        let r = a
            .clone()
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_eq!(r.status(), status);
        assert!(r.headers()["cache-control"].to_str()?.contains("no-store"));
    }
    let date = OffsetDateTime::from_unix_timestamp(now)?.date();
    let path = format!("/en/today/data?world={WORLD}&date={date}");
    let dated = a
        .clone()
        .oneshot(Request::get(path.as_str()).body(Body::empty())?)
        .await?;
    assert_eq!(dated.status(), StatusCode::OK);
    let data: serde_json::Value =
        serde_json::from_slice(&to_bytes(dated.into_body(), 8192).await?)?;
    assert_eq!(data["selected_date"], date.to_string());
    assert_eq!(data["current"]["creature"], "Rat");
    assert_eq!(data["upcoming_raids"], "unavailable");
    sqlx::query("UPDATE today_watermarks SET complete_through=complete_through-31")
        .execute(&d.db)
        .await?;
    let r = a
        .clone()
        .oneshot(Request::get(path.as_str()).body(Body::empty())?)
        .await?;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = String::from_utf8(to_bytes(r.into_body(), 1024).await?.to_vec())?;
    assert!(!body.contains("Rat"));
    let r = a
        .oneshot(Request::get("/today/widget?lang=en").body(Body::empty())?)
        .await?;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = String::from_utf8(to_bytes(r.into_body(), 4096).await?.to_vec())?;
    assert!(body.contains("World daily data is currently unavailable."));
    assert!(!body.contains("Dzienne dane"));
    d.close().await
}
#[tokio::test]
async fn today_postgres_retention_keeps_fences_and_global_epoch() -> Result {
    use oteryn_db::outbox::Cleanup;
    let Some(d) = Database::new().await? else {
        return Ok(());
    };
    let now = at();
    d.publish(now).await;
    sqlx::query("UPDATE today_snapshots SET received_at=now()-interval '31 days'")
        .execute(&d.db)
        .await?;
    today::Retention(d.db.clone())
        .clean()
        .await
        .map_err(std::io::Error::other)?;
    let content: Option<String> = sqlx::query_scalar("SELECT content FROM today_snapshots")
        .fetch_one(&d.db)
        .await?;
    assert!(content.is_none());
    ack(
        app(d.db.clone(), config()),
        "world-daily",
        snapshot(now, 2, 16),
        "superseded",
    )
    .await;
    sqlx::query("UPDATE public_projection_state SET highest_epoch=4")
        .execute(&d.db)
        .await?;
    ack(
        app(d.db.clone(), config()),
        "watermark",
        watermark(now, 3),
        "superseded",
    )
    .await;
    assert_eq!(d.view(now).await.unwrap_err(), Error::Unavailable);
    d.close().await
}

#[tokio::test]
async fn today_postgres_complete_world_baseline_and_concurrent_conflict() -> Result {
    let Some(d) = Database::new().await? else {
        return Ok(());
    };
    let now = at();
    d.publish(now).await;
    let other = Uuid::now_v7();
    sqlx::query("INSERT INTO world_status(id,name) VALUES ($1,'Second World')")
        .bind(other)
        .execute(&d.db)
        .await?;
    let mut c = config();
    c.worlds.insert(other);
    assert_eq!(
        today::read(&d.db, &c, Uuid::parse_str(WORLD)?, "en", now)
            .await
            .unwrap_err(),
        Error::Unavailable
    );
    let a = app(d.db.clone(), c.clone());
    ack(
        a.clone(),
        "world-daily",
        snapshot(now, 2, 17).replace(WORLD, &other.to_string()),
        "accepted",
    )
    .await;
    assert!(
        today::read(&d.db, &c, Uuid::parse_str(WORLD)?, "en", now)
            .await
            .is_ok()
    );
    // A lost acknowledgement is recovered using exactly the same publication identity.
    drop(
        send(
            a.clone(),
            "world-daily",
            snapshot(now, 2, 18),
            Some("daily-test"),
        )
        .await,
    );
    ack(a.clone(), "world-daily", snapshot(now, 2, 18), "accepted").await;
    let first = send(
        a.clone(),
        "world-daily",
        snapshot(now, 2, 19),
        Some("daily-test"),
    );
    let second = send(
        a,
        "world-daily",
        snapshot(now, 2, 19).replace("running", "done"),
        Some("daily-test"),
    );
    let (first, second) = tokio::join!(first, second);
    let statuses = [first.status(), second.status()];
    assert!(statuses.contains(&StatusCode::OK));
    assert!(statuses.contains(&StatusCode::CONFLICT));
    assert_eq!(d.view(now).await.unwrap_err(), Error::Unavailable);
    d.close().await
}

#[tokio::test]
async fn audit06_raid_contract_golden_dispatch_and_unknown_slot() -> Result {
    let d = Database::new().await?.ok_or("PostgreSQL required")?;
    let contract = include_str!(
        "../../../../docs/contracts/OTERYN_V2_WORLD_DAILY_FAMILY_CONTRACT_PROPOSAL.md"
    );
    let golden = contract
        .lines()
        .find(|line| {
            line.starts_with("{\"contract_version\":2,\"operation\":\"PublishWorldDailyV2\"")
        })
        .ok_or("golden missing")?;
    ack(
        app(d.db.clone(), config()),
        "world-daily",
        golden.into(),
        "accepted",
    )
    .await;
    let now = at();
    let raw = snapshot(now, 2, 18).replace(
        &format!("\"scheduled_at\":\"{}\"", now - 10),
        "\"scheduled_at\":\"unavailable\"",
    );
    ack(
        app(d.db.clone(), config()),
        "world-daily",
        raw.clone(),
        "accepted",
    )
    .await;
    ack(
        app(d.db.clone(), config()),
        "watermark",
        watermark(now, 2),
        "accepted",
    )
    .await;
    assert_eq!(
        d.view(now).await.map_err(|_| "view unavailable")?.raids[0].scheduled_at,
        None
    );
    let data = today::mount(Router::new(), d.db.clone(), config())
        .oneshot(Request::get("/en/today/data").body(Body::empty())?)
        .await?;
    assert_eq!(data.status(), StatusCode::OK);
    let data: serde_json::Value =
        serde_json::from_slice(&to_bytes(data.into_body(), 100000).await?)?;
    assert_eq!(data["raids"][0]["scheduled_at"], "unavailable");
    let mounted = today::mount(
        Router::new().route(
            "/en/today",
            get(|| async { axum::response::Html("<html><main></main></html>") }),
        ),
        d.db.clone(),
        config(),
    );
    let response = mounted
        .oneshot(Request::get("/en/today").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?
            .contains("Unknown time")
    );
    let missing = raw.replace(&format!("\"started_at\":\"{}\",", now - 10), "");
    empty(
        send(
            app(d.db.clone(), config()),
            "world-daily",
            missing,
            Some("daily-test"),
        )
        .await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    d.close().await
}

#[tokio::test]
async fn audit06_retained_fingerprint_accepts_purged_replay() -> Result {
    use oteryn_db::outbox::Cleanup;
    let d = Database::new().await?.ok_or("PostgreSQL required")?;
    let now = at();
    let a = app(d.db.clone(), config());
    let raw = snapshot(now, 2, 17);
    ack(a.clone(), "world-daily", raw.clone(), "accepted").await;
    sqlx::query("UPDATE today_snapshots SET received_at=now()-interval '31 days'")
        .execute(&d.db)
        .await?;
    let before: (i64, Vec<u8>, time::OffsetDateTime) =
        sqlx::query_as("SELECT observed,fingerprint,received_at FROM today_snapshots")
            .fetch_one(&d.db)
            .await?;
    today::Retention(d.db.clone())
        .clean()
        .await
        .map_err(|_| "retention failed")?;
    ack(a.clone(), "world-daily", raw, "accepted").await;
    let after: (i64, Vec<u8>, time::OffsetDateTime, bool, bool) = sqlx::query_as(
        "SELECT observed,fingerprint,received_at,content IS NULL,conflicted FROM today_snapshots",
    )
    .fetch_one(&d.db)
    .await?;
    assert_eq!((after.0, after.1, after.2), before);
    assert!(after.3);
    assert!(!after.4);
    ack(a.clone(), "world-daily", snapshot(now, 2, 18), "accepted").await;
    ack(a, "watermark", watermark(now, 2), "accepted").await;
    assert!(d.view(now).await.is_ok());
    d.close().await
}

#[tokio::test]
async fn audit06_wait_past_interval_refuses_boost_data() -> Result {
    let d = Database::new().await?.ok_or("PostgreSQL required")?;
    // Start on a fresh second so the setup below has two whole seconds of validity:
    // reads at `now` and `now + 1` are inside the interval, a read at `now + 2` is not.
    let previous = at();
    while at() == previous {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let now = at();
    let raw = snapshot(now, 2, 17).replace(
        &format!("\"effective_until\":\"{}\"", now + 100),
        &format!("\"effective_until\":\"{}\"", now + 3),
    );
    ack(app(d.db.clone(), config()), "world-daily", raw, "accepted").await;
    ack(
        app(d.db.clone(), config()),
        "watermark",
        watermark(now, 2),
        "accepted",
    )
    .await;
    let mut lock = d.db.begin().await?;
    sqlx::query("LOCK TABLE world_admin_names IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await
        .unwrap();
    let mounted = today::mount(Router::new(), d.db.clone(), config());
    let read = tokio::spawn(async move {
        mounted
            .oneshot(Request::get("/en/today/data").body(Body::empty()).unwrap())
            .await
            .unwrap()
    });
    // Confirm the real catalogue lookup is blocked, rather than delaying before dispatch.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND wait_event_type='Lock' AND query LIKE 'SELECT e.kind,e.key,%')").bind(blocker_pid).fetch_one(&d.root).await?;
        if waiting {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "catalogue lookup did not block"
        );
        tokio::task::yield_now().await;
    }
    while at() < now + 2 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    lock.commit().await?;
    let response = read.await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = String::from_utf8(to_bytes(response.into_body(), 10000).await?.to_vec())?;
    assert!(!body.contains("creature"));
    d.close().await
}

#[tokio::test]
async fn audit_w2_c02_today_catalogue_wait_revalidates_invalidations() -> Result {
    let started = std::time::Instant::now();
    for invalidation in [
        "UPDATE public_projection_state SET highest_epoch=3 WHERE id=1",
        "UPDATE today_snapshots SET content=NULL",
        "UPDATE today_snapshots SET conflicted=true",
        "UPDATE world_visibility SET allowed=false",
        "UPDATE world_entities SET publishable=false",
        "UPDATE world_admin_names SET en='Changed'",
    ] {
        let d = Database::new().await?.ok_or("PostgreSQL required")?;
        d.publish(at()).await;
        let mut lock = d.db.begin().await?;
        sqlx::query("LOCK TABLE world_admin_names IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *lock)
            .await?;
        let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *lock)
            .await
            .unwrap();
        let mounted = today::mount(Router::new(), d.db.clone(), config());
        let read = tokio::spawn(async move {
            mounted
                .oneshot(Request::get("/en/today/data").body(Body::empty()).unwrap())
                .await
                .unwrap()
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND wait_event_type='Lock' AND query LIKE 'SELECT e.kind,e.key,%')").bind(blocker_pid).fetch_one(&d.root).await?;
            if waiting {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            tokio::task::yield_now().await;
        }
        sqlx::query(sqlx::AssertSqlSafe(invalidation))
            .execute(&mut *lock)
            .await?;
        lock.commit().await?;
        let response = read.await?;
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{invalidation}"
        );
        d.close().await?;
    }
    eprintln!(
        "audit_w2_c02_today_catalogue_wait_revalidates_invalidations {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn configured_parent_off_refuses_fresh_retained_daily_data() -> Result {
    let started = std::time::Instant::now();
    let d = Database::new().await?.expect("real PostgreSQL is required");
    let now = at();
    d.publish(now).await;
    assert!(d.view(now).await.is_ok());
    let c = Config::from_lookup(|key| {
        Some(
            match key {
                "APP_ENV" | "OTERYN_ENV" => "testing",
                "PORTAL_PUBLIC_PROJECTIONS_ENABLED" => "false",
                "PORTAL_WORLD_DAILY_PUBLIC_ENABLED" | "PORTAL_WORLD_DAILY_INGEST_ENABLED" => "true",
                "PORTAL_PUBLIC_PROJECTIONS_AUTHORITY" => "oteryn:game:primary",
                "PORTAL_WORLD_DAILY_WORLDS" => WORLD,
                _ => return None,
            }
            .to_owned(),
        )
    });
    assert!(matches!(
        today::read(&d.db, &c, Uuid::parse_str(WORLD)?, "en", now).await,
        Err(Error::Unavailable)
    ));
    let site = today::mount(Router::new(), d.db.clone(), c);
    for path in ["/en/today", "/en/today/data", "/en/today/widget"] {
        let r = site
            .clone()
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_ne!(r.status(), StatusCode::OK);
    }
    d.close().await?;
    eprintln!(
        "PG configured_parent_off_refuses_fresh_retained_daily_data {:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn ci03_explicit_clock_boundary_is_independent_of_database_waits() -> Result {
    let started = std::time::Instant::now();
    let d = Database::new().await?.ok_or("PostgreSQL required")?;
    let now = at();
    d.publish(now).await;
    let mut blocker = d.db.begin().await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    sqlx::query("LOCK TABLE world_admin_names IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await?;
    let db = d.db.clone();
    let pending = tokio::spawn(async move {
        today::read(
            &db,
            &config(),
            Uuid::parse_str(WORLD).unwrap(),
            "en",
            now + 29,
        )
        .await
    });
    loop {
        let blocked: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
        )
        .bind(pid)
        .fetch_one(&d.root)
        .await?;
        if blocked {
            break;
        }
        tokio::task::yield_now().await;
    }
    let second = at();
    while at() == second {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    blocker.commit().await?;
    assert!(pending.await?.is_ok());
    d.close().await?;
    eprintln!(
        "ci03_explicit_clock_boundary_is_independent_of_database_waits {:?}",
        started.elapsed()
    );
    Ok(())
}
