use super::{Database, TestResult};
use crate::{
    console::enforcement::{self, Backend, Decision, Error, Restriction, Target},
    control::controls::http,
    operations, test_staff, web,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use oteryn_identity::{mfa::Mfa, password};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tower::ServiceExt;
use uuid::Uuid;

// A step-up request must never read or mutate Game state.
#[derive(Clone, Default)]
struct GameCallRecorder(Arc<AtomicUsize>);

impl GameCallRecorder {
    fn unexpected<T>(&self) -> Result<T, Error> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(Error::Unavailable)
    }
}

impl Backend for GameCallRecorder {
    async fn candidate_account(
        &self,
        _: &mut Transaction<'_, Postgres>,
        _: Uuid,
    ) -> Result<Uuid, Error> {
        self.unexpected()
    }

    async fn lock_resources(&self, _: &mut PgConnection) -> Result<(), Error> {
        self.unexpected()
    }

    async fn target(&self, _: &mut Transaction<'_, Postgres>, _: Uuid) -> Result<Target, Error> {
        self.unexpected()
    }

    async fn prove_owner(&self, _: &mut PgConnection, _: &Target) -> Result<(), Error> {
        self.unexpected()
    }

    async fn restrictions(
        &self,
        _: &mut Transaction<'_, Postgres>,
        _: &Target,
    ) -> Result<Vec<Restriction>, Error> {
        self.unexpected()
    }

    async fn submit(
        &self,
        _: &mut Transaction<'_, Postgres>,
        _: &Target,
        _: Decision,
    ) -> Result<(), Error> {
        self.unexpected()
    }
}

const HTML: &str = "/admin/operations/rate-limits";
const CSV: &str = "/admin/operations/rate-limits.csv";
const CONTROL: &str = "/admin/control/step-up";
const ENFORCEMENT: &str = "/admin/console/enforcement/step-up";

fn get(path: &str, cookie: &str, lang: &str) -> axum::http::request::Builder {
    Request::get(path)
        .header(header::HOST, "staff.test")
        .header(header::COOKIE, cookie)
        .header(header::ACCEPT_LANGUAGE, lang)
}

async fn post(
    app: &Router,
    path: &str,
    cookie: &str,
    lang: &str,
    csrf: &str,
    code: &str,
) -> Result<Response, Box<dyn std::error::Error>> {
    Ok(app
        .clone()
        .oneshot(
            get(path, cookie, lang)
                .method("POST")
                .header(header::ORIGIN, "https://staff.test")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&code={code}")))?,
        )
        .await?)
}

async fn browser(
    pool: &PgPool,
    actor: Uuid,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let (proof, cookie) = test_staff::proof_with_cookie(pool, actor).await?;
    let csrf = sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
        .bind(proof.session_hash.as_slice())
        .fetch_one(pool)
        .await?;
    Ok((cookie, csrf))
}

async fn body(response: Response) -> Result<String, Box<dyn std::error::Error>> {
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 256 * 1024).await?.to_vec(),
    )?)
}

#[tokio::test]
async fn pg_shared_staff_totp_step_up_in_both_inventory_routes() -> TestResult {
    std::env::var("PORTAL_TEST_DATABASE_URL")?;
    // The real router constructors read process configuration. Isolate each
    // flag setting from other tests running in the parent process.
    let case = "PORTAL_TEST_STEP_UP_INVENTORY_CASE";
    let Ok(enabled) = std::env::var(case) else {
        let test_name = concat!(
            module_path!(),
            "::pg_shared_staff_totp_step_up_in_both_inventory_routes"
        )
        .split_once("::")
        .ok_or("module path missing crate name")?
        .1;
        for setting in ["false", "true"] {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", test_name, "--nocapture"])
                .env(case, setting)
                .env("OTERYN_ADMIN_CONTROL", setting)
                .env("OTERYN_ADMIN_CONSOLE", setting)
                .env("OTERYN_ADMIN_PANEL", "true")
                .env("OTERYN_ADMIN_HOST", "staff.test")
                .env("OTERYN_MFA_KEY", "19".repeat(32))
                .status()?;
            assert!(status.success(), "step-up flags set to {setting}: {status}");
        }
        return Ok(());
    };

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let actor: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('staff@step-up.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(password::hash("test password")?)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key IN ('platform_admin','game_master_senior')",
    )
    .bind(actor)
    .execute(pool)
    .await?;

    let mfa = Mfa::configured(pool.clone())?;
    let enrollment = mfa.enroll(actor, "test password").await?.ok_or("enroll")?;
    let totp = totp_rs::TOTP::new(
        totp_rs::Algorithm::SHA1,
        6,
        1,
        30,
        totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?,
    )?;
    let now = u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp())?;
    mfa.confirm(actor, "test password", &totp.generate(now))
        .await?
        .ok_or("confirm")?;
    let fresh = totp.generate(now + 30);
    let (control_cookie, control_csrf) = browser(pool, actor).await?;
    let (cookie, csrf) = browser(pool, actor).await?;
    let game = GameCallRecorder::default();
    let app = http::configured_router(pool.clone())?
        .merge(enforcement::configured_router(pool.clone(), game.clone())?);
    let request_id = Uuid::now_v7();
    let control = format!("{CONTROL}?request_id={request_id}");
    let character = Uuid::now_v7();
    let enforcement = |lang| format!("{ENFORCEMENT}?character={character}&lang={lang}");
    let operator = operations::configured_router(pool.clone())?;
    let panel = web::configured_router(pool.clone())?;
    let home = panel
        .oneshot(get("/admin", &cookie, "en").body(Body::empty())?)
        .await?;
    assert_eq!(home.status(), StatusCode::OK);
    let home = body(home).await?;
    assert!(home.contains(&format!("href=\"{HTML}\"")));

    if enabled == "false" {
        for path in [&control, &enforcement("en")] {
            assert_eq!(
                post(&app, path, &cookie, "en", &csrf, &fresh)
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
        }
        assert!(!home.contains(CONTROL));
        assert!(!home.contains("/admin/console/enforcement"));
        for path in [HTML, CSV] {
            let response = operator
                .clone()
                .oneshot(get(path, &cookie, "en").body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!body(response).await?.contains("/admin/console/enforcement"));
        }
        let attempts: i64 =
            sqlx::query_scalar("SELECT count(*) FROM admin_control_step_up_attempts")
                .fetch_one(pool)
                .await?;
        assert_eq!(attempts, 0);
        assert_eq!(game.0.load(Ordering::Relaxed), 0);
        return db.close().await;
    }

    for path in [&control, &enforcement("en")] {
        assert_eq!(
            post(&app, path, &cookie, "en", "wrong", &fresh)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    let accepted = post(&app, &control, &control_cookie, "en", &control_csrf, &fresh).await?;
    assert_eq!(accepted.status(), StatusCode::OK);
    assert!(accepted.headers().contains_key(header::SET_COOKIE));
    let bound_request: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM web_sessions WHERE account_id=$1 AND sudo_until IS NULL
         AND data->'admin_control_request_step_up'->>'request_id'=$2)",
    )
    .bind(actor)
    .bind(request_id.to_string())
    .fetch_one(pool)
    .await?;
    assert!(bound_request);

    for (path, lang, code, status, message) in [
        (
            &enforcement("pl"),
            "pl",
            fresh.as_str(),
            StatusCode::FORBIDDEN,
            "Brak uprawnień",
        ),
        (
            &control,
            "en",
            "invalid",
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid input",
        ),
        (
            &enforcement("en"),
            "en",
            "invalid",
            StatusCode::BAD_REQUEST,
            "Invalid input",
        ),
        (
            &control,
            "pl",
            "invalid",
            StatusCode::UNPROCESSABLE_ENTITY,
            "Nieprawidłowe dane",
        ),
        (
            &enforcement("pl"),
            "pl",
            &fresh,
            StatusCode::TOO_MANY_REQUESTS,
            "Zbyt wiele prób",
        ),
        (
            &control,
            "en",
            &fresh,
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attempts",
        ),
    ] {
        let response = post(&app, path, &cookie, lang, &csrf, code).await?;
        assert_eq!(response.status(), status, "{path}");
        assert!(body(response).await?.contains(message), "{path}: {message}");
    }
    let (attempts, verified): (i32, i64) = sqlx::query_as(
        "SELECT attempts,
                (SELECT count(*) FROM audit_log WHERE actor=$1 AND action='admin.control.totp.verified')
         FROM admin_control_step_up_attempts WHERE account_id=$1",
    )
    .bind(actor)
    .fetch_one(pool)
    .await?;
    assert_eq!((attempts, verified), (7, 1));
    assert_eq!(game.0.load(Ordering::Relaxed), 0);
    drop(app);
    drop(operator);

    // Existing storage can contain retained saturated windows from earlier
    // minutes, plus stale, future and exactly-at-limit windows.
    sqlx::query(
        "INSERT INTO admin_control_step_up_attempts(account_id,window_start,attempts)
         SELECT uuidv7(), floor(extract(epoch FROM statement_timestamp()))::bigint + age, attempts
         FROM (VALUES (-120, 6), (-7200, 6), (120, 6), (-120, 5)) AS sample(age,attempts)",
    )
    .execute(pool)
    .await?;

    // Start a fresh router with independent PostgreSQL connections.
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(pool)
        .await?;
    let reader = sqlx::postgres::PgPoolOptions::new()
        .connect_with(
            pool.connect_options()
                .as_ref()
                .clone()
                .options([("search_path", schema)]),
        )
        .await?;
    let inventory = operations::configured_router(reader.clone())?;
    for (lang, title) in [("en", "Rate limits"), ("pl", "Limity żądań")] {
        let html = inventory
            .clone()
            .oneshot(get(HTML, &cookie, lang).body(Body::empty())?)
            .await?;
        let csv = inventory
            .clone()
            .oneshot(get(CSV, &cookie, lang).body(Body::empty())?)
            .await?;
        for response in [&html, &csv] {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
        let html = body(html).await?;
        assert!(html.contains(&format!("<h1>{title}</h1>")));
        assert!(html.contains(&format!("href=\"{CSV}\"")));
        assert_eq!(
            html.matches("<th scope=\"row\">staff-totp-step-up</th>")
                .count(),
            1
        );
        assert!(html.contains("staff-totp-step-up</th><td>5</td><td>60</td><td>2</td>"));
        let csv = body(csv).await?;
        let mut policy = csv
            .lines()
            .filter(|line| line.starts_with("staff-totp-step-up,"));
        assert_eq!(policy.next(), Some("staff-totp-step-up,5,60,2"));
        assert_eq!(policy.next(), None);
        assert!(!html.contains(&actor.to_string()));
        assert!(!csv.contains(&actor.to_string()));
    }
    for path in [HTML, CSV] {
        let response = inventory
            .clone()
            .oneshot(get(&format!("{path}?account={actor}"), &cookie, "en").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    sqlx::query(
        "DELETE FROM role_permissions WHERE permission='admin.rate_limits.view'
         AND role_id=(SELECT id FROM roles WHERE key='platform_admin')",
    )
    .execute(pool)
    .await?;
    for path in [HTML, CSV] {
        let response = inventory
            .clone()
            .oneshot(get(path, &cookie, "pl").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    reader.close().await;
    db.close().await
}
