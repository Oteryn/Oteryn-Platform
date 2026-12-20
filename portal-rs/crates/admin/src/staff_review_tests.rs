use super::*;
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::Request,
};
use oteryn_web::{ratelimit::RateLimiter, session::COOKIE_NAME};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use std::net::SocketAddr;
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const STAFF: &str = "staff.test";
const PUBLIC: &str = "public.test";
const RECIPIENT: &str = "recipient@example.invalid";

struct Database {
    root: PgPool,
    pool: PgPool,
    schema: String,
}

impl Database {
    async fn open() -> TestResult<Self> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let root = PgPool::connect(&url).await?;
        let schema = format!("staff_review_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await?;
        let search_path = format!("SET search_path TO {schema}");
        let pool = PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(search_path))
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok(Self { root, pool, schema })
    }

    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema).await?;
        self.root.close().await;
        Ok(())
    }

    async fn account(&self, email: &str, role: Option<&str>) -> TestResult<Browser> {
        let actor: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
             VALUES($1,'fixture','en','active',now()) RETURNING id",
        )
        .bind(email)
        .fetch_one(&self.pool)
        .await?;
        sqlx::query(
            "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
        )
        .bind(actor)
        .bind(role)
        .execute(&self.pool)
        .await?;
        let proof = crate::test_staff::proof(&self.pool, actor).await?;
        let bearer = hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()));
        let csrf = sqlx::query_scalar(
            "UPDATE web_sessions SET id_hash=$2 WHERE id_hash=$1 RETURNING csrf_token",
        )
        .bind(proof.session_hash.as_slice())
        .bind(Sha256::digest(bearer.as_bytes()).to_vec())
        .fetch_one(&self.pool)
        .await?;
        Ok(Browser {
            actor,
            cookie: format!("{COOKIE_NAME}={bearer}"),
            csrf,
        })
    }

    async fn audit_count(&self, actor: Uuid, action: &str) -> TestResult<i64> {
        Ok(
            sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE actor=$1 AND action=$2")
                .bind(actor)
                .bind(action)
                .fetch_one(&self.pool)
                .await?,
        )
    }

    fn compose(&self, app: Router) -> Router {
        app.layer(Extension(oteryn_web::Language::En))
            .layer(Extension(RateLimiter::new(self.pool.clone())))
            .layer(Extension(oteryn_web::ratelimit::TrustedProxies::default()))
    }
}

struct Browser {
    actor: Uuid,
    cookie: String,
    csrf: String,
}

impl Browser {
    async fn request(
        &self,
        app: &Router,
        host: &str,
        path: &str,
        form: Option<&str>,
    ) -> TestResult<Response> {
        let request = Request::builder()
            .method(if form.is_some() {
                Method::POST
            } else {
                Method::GET
            })
            .uri(path)
            .header(header::HOST, host)
            .header(header::ORIGIN, format!("https://{host}"))
            .header(header::ACCEPT_LANGUAGE, "en")
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo(SocketAddr::from(([192, 0, 2, 44], 3200))))
            .body(form.map_or_else(Body::empty, |value| Body::from(value.to_owned())))?;
        Ok(app.clone().oneshot(request).await?)
    }

    async fn hidden(&self, app: &Router, path: &str, field: &str) -> TestResult<String> {
        let page = self.request(app, STAFF, path, None).await?;
        assert_eq!(page.status(), StatusCode::OK, "{path}");
        let html = String::from_utf8(to_bytes(page.into_body(), 500_000).await?.to_vec())?;
        Ok(html
            .split(&format!("name=\"{field}\" value=\""))
            .nth(1)
            .and_then(|value| value.split('"').next())
            .ok_or_else(|| format!("{path} has no {field}"))?
            .to_owned())
    }
}

fn panel_config(admin_panel: bool) -> PanelConfig {
    PanelConfig {
        admin_panel,
        host: STAFF.into(),
    }
}

fn child(test: &str) -> TestResult<bool> {
    child_with(test, &[])
}

fn child_with(test: &str, extra: &[(&str, &str)]) -> TestResult<bool> {
    if std::env::var_os("PORTAL_STAFF_REVIEW_CHILD").is_some() {
        return Ok(false);
    }
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test, "--nocapture"])
        .envs(extra.iter().copied())
        .env("PORTAL_STAFF_REVIEW_CHILD", "1")
        .env("OTERYN_ADMIN_PANEL", "true")
        .env("OTERYN_ADMIN_HOST", STAFF)
        .env("OTERYN_ADMIN_PRIVILEGED_GRANTS", "true")
        .env("OTERYN_MFA_KEY", "07".repeat(32))
        .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
        .env("OTERYN_SMTP_HOST", "smtp.test")
        .env("OTERYN_SMTP_USERNAME", "fixture")
        .env("OTERYN_SMTP_PASSWORD", "fixture")
        .env("OTERYN_MAIL_FROM", "portal@public.test")
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{}",
        String::from_utf8_lossy(&[output.stdout, output.stderr].concat())
    );
    Ok(true)
}

async fn assert_receipt(
    app: &Router,
    browser: &Browser,
    path: &str,
    form: &str,
    changed: &str,
) -> TestResult<axum::http::HeaderValue> {
    let no_csrf = form.replace(&browser.csrf, "invalid");
    assert_eq!(
        browser
            .request(app, STAFF, path, Some(&no_csrf))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let (first, second) = tokio::try_join!(
        browser.request(app, STAFF, path, Some(form)),
        browser.request(app, STAFF, path, Some(form)),
    )?;
    assert_eq!(first.status(), StatusCode::SEE_OTHER, "{path}");
    assert_eq!(second.status(), StatusCode::SEE_OTHER, "{path}");
    assert_eq!(
        first.headers()[header::LOCATION],
        second.headers()[header::LOCATION]
    );
    assert_eq!(
        browser
            .request(app, STAFF, path, Some(changed))
            .await?
            .status(),
        StatusCode::CONFLICT,
        "{path}"
    );
    Ok(first.headers()[header::LOCATION].clone())
}

#[tokio::test]
async fn staff_duplicate_create_requests_return_one_receipt() -> TestResult {
    // Privileged grant requests need password confirmation to be available.
    if child_with(
        concat!(
            module_path!(),
            "::staff_duplicate_create_requests_return_one_receipt"
        )
        .trim_start_matches("oteryn_admin::"),
        &[("OTERYN_ACCOUNT_CREDENTIALS", "true")],
    )? {
        return Ok(());
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?;
    let actor = db
        .account("manager@example.invalid", Some("platform_admin"))
        .await?;
    let target = db.account(RECIPIENT, None).await?;
    let app = db.compose(configured_router(db.pool.clone(), false)?);

    let path = "/admin/newsletter";
    let key = actor.hidden(&app, path, "request_key").await?;
    let form = format!(
        "_csrf={}&request_key={key}&audience=all&subject_en=English&subject_pl=Polski&body_en=Hello&body_pl=Czesc",
        actor.csrf
    );
    assert_receipt(&app, &actor, path, &form, &form.replace("Hello", "Changed")).await?;
    assert_eq!(
        db.audit_count(actor.actor, "newsletter.campaign.saved")
            .await?,
        1
    );

    let path = "/admin/incidents";
    let key = actor.hidden(&app, path, "request_key").await?;
    let form = format!(
        "_csrf={}&request_key={key}&investigator={}&world_id=world&node_id=&character_id=&account_ref=&alarm_id=",
        actor.csrf, actor.actor
    );
    assert_receipt(
        &app,
        &actor,
        path,
        &form,
        &form.replace("world_id=world", "world_id=changed"),
    )
    .await?;
    assert_eq!(db.audit_count(actor.actor, "incident.created").await?, 1);

    let path = "/admin/roles";
    sqlx::query(
        "UPDATE web_sessions SET sudo_until=clock_timestamp()+interval '15 minutes' WHERE account_id=$1",
    )
    .bind(actor.actor)
    .execute(&db.pool)
    .await?;
    let key = actor.hidden(&app, path, "request_key").await?;
    let roles: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM roles WHERE key IN ('platform_admin','security_admin') ORDER BY key",
    )
    .fetch_all(&db.pool)
    .await?;
    let form = format!(
        "_csrf={}&request_key={key}&action=request-grant&account={}&role={}&reason=role_assignment",
        actor.csrf, target.actor, roles[0]
    );
    assert_receipt(
        &app,
        &actor,
        path,
        &form,
        &form.replace(&roles[0].to_string(), &roles[1].to_string()),
    )
    .await?;
    assert_eq!(
        db.audit_count(actor.actor, "rbac.role.grant_requested")
            .await?,
        1
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM privileged_role_grants WHERE requester=$1")
            .bind(actor.actor)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(count, 1);

    db.close().await
}

#[tokio::test]
async fn staff_collision_retries_recover_world_and_invitation_receipts() -> TestResult {
    if child(
        concat!(
            module_path!(),
            "::staff_collision_retries_recover_world_and_invitation_receipts"
        )
        .trim_start_matches("oteryn_admin::"),
    )? {
        return Ok(());
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?;
    let actor = db
        .account("planner@example.invalid", Some("platform_admin"))
        .await?;
    let other = db
        .account("another@example.invalid", Some("platform_admin"))
        .await?;
    let app = db.compose(configured_router(db.pool.clone(), false)?);

    let world: Uuid = sqlx::query_scalar(
        "INSERT INTO world_status(id,name) VALUES(uuidv7(),'World') RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    sqlx::query("INSERT INTO world_operation_planning_grants(account_id,world_id,action) VALUES($1,$3,'restart'),($2,$3,'restart')")
        .bind(actor.actor).bind(other.actor).bind(world).execute(&db.pool).await?;
    let (starts, ends): (String, String) = sqlx::query_as(
        "SELECT to_char(timezone('UTC',now())+interval '1 hour','YYYY-MM-DD\"T\"HH24:MI'),
                to_char(timezone('UTC',now())+interval '2 hours','YYYY-MM-DD\"T\"HH24:MI')",
    )
    .fetch_one(&db.pool)
    .await?;
    let path = "/admin/world-operations";
    let id = actor
        .hidden(&app, &format!("{path}?scope={world}%2Frestart"), "id")
        .await?;
    let form = format!(
        "_csrf={}&id={id}&world={world}&action=restart&starts={starts}&ends={ends}&ticket=CASE-1&target={}",
        actor.csrf,
        Uuid::now_v7()
    );
    let location =
        assert_receipt(&app, &actor, path, &form, &form.replace("CASE-1", "CASE-2")).await?;
    assert_eq!(location, format!("{path}/{id}"));
    let competitor = form.replace(&actor.csrf, &other.csrf);
    assert_eq!(
        other
            .request(&app, STAFF, path, Some(&competitor))
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        db.audit_count(actor.actor, "admin.world_operations.proposed")
            .await?,
        1
    );

    let path = "/admin/roles/invitations";
    let key = actor.hidden(&app, path, "request_key").await?;
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='support'")
        .fetch_one(&db.pool)
        .await?;
    let form = format!(
        "_csrf={}&request_key={key}&email={RECIPIENT}&role={role}&days=2",
        actor.csrf
    );
    assert_receipt(&app, &actor, path, &form, &form.replace("days=2", "days=3")).await?;
    let competing_key = form.replace(&key, &Uuid::now_v7().to_string());
    assert_eq!(
        actor
            .request(&app, STAFF, path, Some(&competing_key))
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        db.audit_count(actor.actor, "rbac.invitation.created")
            .await?,
        1
    );
    let pending: i64 =
        sqlx::query_scalar("SELECT count(*) FROM outbox WHERE kind='email.staff_invitation'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(pending, 1);

    db.close().await
}

#[tokio::test]
async fn legacy_invite_redemption_waits_for_panel_reenable() -> TestResult {
    if child(
        concat!(
            module_path!(),
            "::legacy_invite_redemption_waits_for_panel_reenable"
        )
        .trim_start_matches("oteryn_admin::"),
    )? {
        return Ok(());
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?;
    let inviter = db
        .account("inviter@example.invalid", Some("platform_admin"))
        .await?;
    let recipient = db.account(RECIPIENT, None).await?;
    let outsider = db.account("outsider@example.invalid", None).await?;
    let enabled = db.compose(configured_router(db.pool.clone(), false)?);
    let off = db.compose(invitations::acceptance_router(
        db.pool.clone(),
        panel_config(false),
    ));
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='support'")
        .fetch_one(&db.pool)
        .await?;
    let form = format!(
        "_csrf={}&email={RECIPIENT}&role={role}&days=2",
        inviter.csrf
    );
    assert_eq!(
        inviter
            .request(&enabled, STAFF, "/admin/roles/invitations", Some(&form))
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let id = sqlx::query_scalar("SELECT id FROM staff_invitations WHERE inviter=$1")
        .bind(inviter.actor)
        .fetch_one(&db.pool)
        .await?;
    let key = crate::rbac::staff::InvitationKey::configured().ok_or("missing invitation key")?;
    let mail = crate::rbac::staff::mail(&db.pool, &key, id, &format!("https://{PUBLIC}"))
        .await?
        .ok_or("missing invitation mail")?;
    let (_, token) = mail
        .body
        .rsplit_once("token=")
        .ok_or("missing invitation token")?;
    let path = "/en/staff-invitation";
    let link = format!("{path}?token={token}");
    let confirm = |browser: &Browser| format!("_csrf={}&token={token}", browser.csrf);
    assert_eq!(
        recipient.request(&off, PUBLIC, &link, None).await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        recipient
            .request(&off, PUBLIC, path, Some(&confirm(&recipient)))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let still_pending: bool =
        sqlx::query_scalar("SELECT accepted_at IS NULL FROM staff_invitations WHERE id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    assert!(still_pending);
    assert_eq!(
        outsider
            .request(&enabled, PUBLIC, path, Some(&confirm(&outsider)))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        recipient
            .request(&enabled, PUBLIC, &link, None)
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        recipient
            .request(&enabled, PUBLIC, path, Some(&confirm(&recipient)))
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        db.audit_count(recipient.actor, "rbac.invitation.accepted")
            .await?,
        1
    );
    db.close().await
}

#[tokio::test]
async fn character_service_counts_require_staff_host_panel_and_mfa() -> TestResult {
    if child(
        concat!(
            module_path!(),
            "::character_service_counts_require_staff_host_panel_and_mfa"
        )
        .trim_start_matches("oteryn_admin::"),
    )? {
        return Ok(());
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?;
    let actor = db
        .account("operator@example.invalid", Some("game_master_senior"))
        .await?;
    let other = db.account("player@example.invalid", None).await?;
    let enabled = configured_router(db.pool.clone(), false)?;
    let off = character_services_router(db.pool.clone(), panel_config(false));
    for lang in ["en", "pl"] {
        let path = format!("/{lang}/admin/character-services");
        assert_eq!(
            actor.request(&off, STAFF, &path, None).await?.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            actor.request(&enabled, PUBLIC, &path, None).await?.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            other.request(&enabled, STAFF, &path, None).await?.status(),
            StatusCode::FORBIDDEN
        );
        let response = actor.request(&enabled, STAFF, &path, None).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-store, private"
        );
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains("data-counter=\"operator-pending\">0</dd>"));
        if lang == "en" {
            assert!(html.contains("Character service operations"));
        }
        assert!(!html.contains("operator@example.invalid"));
    }
    sqlx::query("UPDATE web_sessions SET data='{}' WHERE account_id=$1")
        .bind(actor.actor)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        actor
            .request(&enabled, STAFF, "/en/admin/character-services", None)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    db.close().await
}

#[tokio::test]
async fn postgres_character_services_navigation_stays_on_staff_panel() -> TestResult {
    if child(
        "web::staff_review_tests::postgres_character_services_navigation_stays_on_staff_panel",
    )? {
        return Ok(());
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?;
    let staff = db
        .account(
            "character-staff@example.invalid",
            Some("game_master_senior"),
        )
        .await?;
    let ordinary = db.account("character-owner@example.invalid", None).await?;
    let app = db.compose(configured_router(db.pool.clone(), false)?);
    let disabled = character_services_router(db.pool.clone(), panel_config(false));
    for lang in ["en", "pl"] {
        let path = format!("/{lang}/admin/character-services");
        let admin = format!("/admin?lang={lang}");
        let response = staff.request(&app, STAFF, &admin, None).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 500_000).await?.to_vec())?;
        assert!(html.contains(&format!("href=\"{path}\"")));
        let response = staff.request(&app, STAFF, &path, None).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 500_000).await?.to_vec())?;
        assert!(html.contains(&format!("href=\"{admin}\"")));
        assert_eq!(
            staff.request(&app, PUBLIC, &path, None).await?.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            ordinary.request(&app, STAFF, &path, None).await?.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            staff.request(&disabled, STAFF, &path, None).await?.status(),
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        staff
            .request(&app, STAFF, "/invalid/admin/character-services", None)
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    db.close().await
}
