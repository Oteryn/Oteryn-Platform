use crate::rbac::{Authorizer, CheckContext, Permission};
use sqlx::{AssertSqlSafe, PgPool, postgres::PgPoolOptions};
use std::sync::Arc;
use uuid::Uuid;
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
struct Fixture {
    pool: PgPool,
    root: PgPool,
    schema: String,
    actor: CheckContext,
}
impl Fixture {
    async fn open(size: u32) -> TestResult<Self> {
        Self::open_at(size, None).await
    }
    async fn open_at(size: u32, version: Option<i64>) -> TestResult<Self> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let root = PgPoolOptions::new()
            .max_connections(5)
            .connect(&url)
            .await?;
        let schema = format!("pool_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await?;
        let path = format!("SET search_path TO {schema}");
        let pool = PgPoolOptions::new()
            .max_connections(size)
            .acquire_timeout(std::time::Duration::from_secs(1))
            .after_connect(move |c, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(path)).execute(&mut *c).await?;
                    sqlx::query("SELECT set_config('application_name',current_schema(),false)")
                        .execute(c)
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
        let actor = CheckContext {
            account: Uuid::now_v7(),
            require_staff_mfa: true,
            mfa_verified: true,
            session_proof: None,
        };
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(actor.account).execute(&pool).await?;
        Ok(Self {
            pool,
            root,
            schema,
            actor,
        })
    }
    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema).await?;
        self.root.close().await;
        Ok(())
    }
}
use crate::web::{
    PanelConfig, PortalIdentity, StaffIdentity, StaffSession, panel_router_with_confirmation,
    router,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use oteryn_web::session::BrowserSession;
use tower::ServiceExt;
#[derive(Clone)]
struct Session(Uuid, PgPool);
impl StaffSession for Session {
    async fn resolve(&self, session: &BrowserSession) -> Option<StaffIdentity> {
        crate::test_staff_authenticate(&self.1, session, self.0)
            .await
            .ok()?;
        Some(StaffIdentity {
            account: self.0,
            mfa_satisfied: true,
        })
    }
}
fn app(db: &Fixture) -> Router {
    app_for(db, db.actor.account)
}
fn app_for(db: &Fixture, actor: Uuid) -> Router {
    panel_router_with_confirmation(
        db.pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(actor, db.pool.clone()),
        PortalIdentity::configured(db.pool.clone()),
        false,
        false,
        true,
    )
}
/// Confirm the password on every browser session of `account` (the panel step-up).
async fn confirm_password(db: &Fixture, account: Uuid) -> TestResult {
    sqlx::query("UPDATE web_sessions SET sudo_until=clock_timestamp()+interval '15 minutes' WHERE account_id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    Ok(())
}
async fn insert_account(db: &Fixture, id: Uuid, status: &str) -> TestResult {
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'unused',$3,'en',now())")
        .bind(id).bind(format!("{id}@local.test")).bind(status).execute(&db.pool).await?;
    Ok(())
}
async fn insert_totp(db: &Fixture, account: Uuid, confirmed: bool) -> TestResult {
    sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,$3)")
        .bind(account)
        .bind([0u8; 32].as_slice())
        .bind(confirmed)
        .execute(&db.pool)
        .await?;
    Ok(())
}
async fn browser(db: &Fixture) -> TestResult<(String, String)> {
    let (cookie, csrf, _) = role_page(db, app(db), db.actor.account).await?;
    Ok((cookie, csrf))
}
async fn role_page(
    db: &Fixture,
    routes: Router,
    actor: Uuid,
) -> TestResult<(String, String, String)> {
    let response = routes
        .oneshot(
            Request::get("/admin/roles")
                .header("host", "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get("set-cookie")
        .ok_or("missing session cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("invalid cookie")?
        .to_owned();
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .ok_or("missing CSRF")?
        .to_owned();
    assert!(html.contains("value=\"create\""));
    assert!(html.contains("value=\"set-permissions\""));
    crate::test_staff::browser(&db.pool, actor, &cookie).await?;
    Ok((cookie, csrf, html))
}
async fn post(db: &Fixture, cookie: &str, csrf: &str, body: String) -> TestResult<StatusCode> {
    post_role(app(db), cookie, csrf, body).await
}
async fn post_role(
    routes: Router,
    cookie: &str,
    csrf: &str,
    body: String,
) -> TestResult<StatusCode> {
    Ok(routes
        .oneshot(
            Request::post("/admin/roles")
                .header("host", "staff.test")
                .header("cookie", cookie)
                .header("x-csrf-token", csrf)
                .header("origin", "https://staff.test")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body))?,
        )
        .await?
        .status())
}
#[tokio::test]
async fn panel_refuses_last_eligible_administrator_revocation() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let db = Fixture::open(3).await?;
    insert_account(&db, db.actor.account, "active").await?;
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(&db.pool)
        .await?;
    for status in ["suspended", "closed"] {
        let id = Uuid::now_v7();
        insert_account(&db, id, status).await?;
        sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
            .bind(id)
            .bind(role)
            .execute(&db.pool)
            .await?;
    }
    let missing = Uuid::now_v7();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(missing)
        .bind(role)
        .execute(&db.pool)
        .await?;
    let (cookie, csrf) = browser(&db).await?;
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            format!(
                "action=revoke&account={}&role={role}&reason=role_assignment",
                db.actor.account
            )
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    let assigned: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM account_roles WHERE account_id=$1 AND role_id=$2)",
    )
    .bind(db.actor.account)
    .bind(role)
    .fetch_one(&db.pool)
    .await?;
    assert!(assigned);
    // An eligible second holder permits revocation; its eligibility is read in
    // the mutation transaction, using the same production identity adapter.
    let owner: Uuid = sqlx::query_scalar("INSERT INTO roles(key) VALUES('owner') RETURNING id")
        .fetch_one(&db.pool)
        .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2),($3,$2)")
        .bind(db.actor.account)
        .bind(owner)
        .bind(missing)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            format!(
                "action=revoke&account={}&role={owner}&reason=role_assignment",
                db.actor.account
            )
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    let eligible = Uuid::now_v7();
    insert_account(&db, eligible, "active").await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(eligible)
        .bind(role)
        .execute(&db.pool)
        .await?;
    insert_totp(&db, eligible, true).await?;
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            format!(
                "action=revoke&account={}&role={role}&reason=role_assignment",
                db.actor.account
            )
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    db.close().await?;
    eprintln!(
        "panel_refuses_last_eligible_administrator_revocation: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn panel_revocation_requires_confirmed_staff_mfa_survivor() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(3).await?;
    let actor = db.actor.account;
    let survivor = Uuid::now_v7();
    insert_account(&db, actor, "active").await?;
    insert_account(&db, survivor, "active").await?;
    let role: Uuid = sqlx::query_scalar(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key='platform_admin' RETURNING role_id",
    )
    .bind(survivor)
    .fetch_one(&db.pool)
    .await?;
    let (cookie, csrf) = browser(&db).await?;
    let bearer = Uuid::now_v7().simple().to_string().repeat(2);
    let survivor_csrf = Uuid::now_v7().simple().to_string().repeat(2);
    let survivor_cookie = format!("__Host-oteryn_session={bearer}");
    let password_session = |account, bearer: String, csrf: String| {
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                                      user_agent_summary,csrf_token,sudo_until,authorization_generation)
             SELECT sha256(convert_to($2,'UTF8')),id,now()+interval '1 hour',now()+interval '1 day',
                    'password-only fixture',$3,now()+interval '5 minutes',native_security_generation
             FROM accounts WHERE id=$1",
        )
        .bind(account)
        .bind(bearer)
        .bind(csrf)
        .execute(&db.pool)
    };
    password_session(survivor, bearer, survivor_csrf.clone()).await?;
    let routes = |admin_panel| {
        let identity = PortalIdentity::configured_from(db.pool.clone(), &|key| {
            (key == "OTERYN_MFA_KEY").then(|| "12".repeat(32))
        });
        router(
            db.pool.clone(),
            PanelConfig {
                admin_panel,
                host: "staff.test".into(),
            },
            identity.clone(),
            identity,
        )
    };
    let get = |path, cookie: &str, lang: &str| {
        Request::get(path)
            .header("host", "staff.test")
            .header("cookie", cookie)
            .header("accept-language", lang)
            .body(Body::empty())
    };
    let revoke = format!("action=revoke&account={actor}&role={role}&reason=role_assignment");
    let submit = |body| post_role(routes(true), &cookie, &csrf, body);
    let persisted = || async {
        sqlx::query_as::<_, (bool, i64)>(
            "SELECT EXISTS(SELECT FROM account_roles WHERE account_id=$1 AND role_id=$2),
                    (SELECT count(*) FROM audit_log WHERE action='rbac.role.revoked' AND target=($1::uuid)::text)",
        )
        .bind(actor)
        .bind(role)
        .fetch_one(&db.pool)
        .await
    };
    for path in ["/admin", "/admin/roles"] {
        let response = routes(false).oneshot(get(path, &cookie, "en")?).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(
            !String::from_utf8_lossy(&to_bytes(response.into_body(), 100_000).await?)
                .contains("href=\"/admin/roles")
        );
    }
    assert_eq!(
        post_role(routes(false), &cookie, &csrf, revoke.clone()).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        submit(format!("action=revoke&role={role}&reason=role_assignment")).await?,
        StatusCode::BAD_REQUEST
    );
    for (lang, message) in [("pl", "wieloskładnikowe"), ("en", "Multi-factor")] {
        let response = routes(true)
            .oneshot(get("/admin/roles", &survivor_cookie, lang)?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let html = to_bytes(response.into_body(), 100_000).await?;
        assert!(String::from_utf8_lossy(&html).contains(message));
    }
    assert_eq!(submit(revoke.clone()).await?, StatusCode::FORBIDDEN);
    assert_eq!(persisted().await?, (true, 0));
    insert_totp(&db, survivor, false).await?;
    assert_eq!(submit(revoke.clone()).await?, StatusCode::FORBIDDEN);
    assert_eq!(persisted().await?, (true, 0));

    // Attach a durable, MFA-authenticated session to the replacement's browser.
    crate::test_staff::browser(&db.pool, survivor, &survivor_cookie).await?;
    assert_eq!(
        post_role(routes(true), &cookie, "invalid", revoke.clone()).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(persisted().await?, (true, 0));
    assert_eq!(submit(revoke.clone()).await?, StatusCode::SEE_OTHER);
    assert_eq!(persisted().await?, (false, 1));

    // A freshly mounted router reads the committed role and session changes.
    for (lang, path) in [("pl", "/admin"), ("en", "/admin/roles")] {
        let response = routes(true)
            .oneshot(get(path, &survivor_cookie, lang)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = to_bytes(response.into_body(), 100_000).await?;
        assert!(String::from_utf8_lossy(&html).contains(&format!("lang=\"{lang}\"")));
        assert!(
            String::from_utf8_lossy(&html).contains(&format!("href=\"/admin/roles?lang={lang}\""))
        );
    }
    assert_eq!(
        routes(true)
            .oneshot(get("/admin/roles", &cookie, "en")?)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post_role(routes(true), &survivor_cookie, &survivor_csrf, revoke).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(persisted().await?, (false, 1));
    let new_bearer = Uuid::now_v7().simple().to_string().repeat(2);
    password_session(actor, new_bearer.clone(), csrf).await?;
    let export = oteryn_identity::export::stream_download(
        &db.pool,
        &oteryn_identity::export::ExportConfig { enabled: true },
        &new_bearer,
    )
    .await
    .map_err(|status| status.to_string())?;
    let data: serde_json::Value = serde_json::from_slice(&to_bytes(export, 100_000).await?)?;
    assert_eq!(data["account"]["id"], actor.to_string());
    assert_eq!(data["account_roles"], serde_json::json!([]));
    db.close().await
}

#[tokio::test]
async fn panel_creates_and_edits_roles_with_csrf_and_privilege_guards() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let db = Fixture::open(3).await?;
    insert_account(&db, db.actor.account, "active").await?;
    let (cookie, csrf) = browser(&db).await?;
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            "action=create&key=missing_reason".into()
        )
        .await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        post(
            &db,
            &cookie,
            "invalid",
            "action=create&key=missing_csrf".into()
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            "action=create&key=panel_editor&permissions=admin.access&reason=role_assignment".into()
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    for (key, expected) in [
        ("panel_editor", StatusCode::CONFLICT),
        ("invalid%20key", StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(
            post(
                &db,
                &cookie,
                &csrf,
                format!("action=create&key={key}&reason=role_assignment")
            )
            .await?,
            expected
        );
    }
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='panel_editor'")
        .fetch_one(&db.pool)
        .await?;
    let target = Uuid::now_v7();
    insert_account(&db, target, "active").await?;
    crate::test_staff::recent_password(&db.pool, &cookie).await?;
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            format!("action=grant&account={target}&role={role}&reason=role_assignment")
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    let protected: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(&db.pool)
        .await?;
    for (account, role) in [(db.actor.account, role), (target, protected)] {
        assert_eq!(
            post(
                &db,
                &cookie,
                &csrf,
                format!("action=grant&account={account}&role={role}&reason=role_assignment")
            )
            .await?,
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='admin.access.denied' AND target='/admin/roles'"
        ).bind(db.actor.account).fetch_one(&db.pool).await?,
        2
    );
    let context = CheckContext {
        account: target,
        ..db.actor
    };
    let create_grant =
        "action=create-grant-role&key=panel_grant_authority&permissions=admin.roles.grant";
    assert_eq!(
        post(&db, &cookie, &csrf, create_grant.into()).await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    sqlx::query("UPDATE web_sessions SET sudo_until=NULL WHERE account_id=$1")
        .bind(db.actor.account)
        .execute(&db.pool)
        .await?;
    let create_grant = format!("{create_grant}&reason=role_assignment");
    assert_eq!(
        post(&db, &cookie, &csrf, create_grant.clone()).await?,
        StatusCode::FORBIDDEN
    );
    crate::test_staff::recent_password(&db.pool, &cookie).await?;
    assert_eq!(
        post(&db, &cookie, &csrf, create_grant).await?,
        StatusCode::SEE_OTHER
    );
    let reason: String = sqlx::query_scalar(
        "SELECT a.staff_reason FROM audit_log a JOIN roles r ON a.target=r.id::text
         JOIN role_permissions p ON p.role_id=r.id AND p.permission='admin.roles.grant'
         WHERE r.key='panel_grant_authority' AND a.action='rbac.role.created' AND a.actor=$1",
    )
    .bind(db.actor.account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(reason, "role_assignment");
    let auth = Authorizer::new(db.pool.clone(), PortalIdentity::configured(db.pool.clone()));
    assert!(matches!(
        auth.check(context, Permission::ManageWikiArticles).await,
        Err(super::Error::Denied)
    ));
    let widen = format!(
        "action=set-permissions&role={role}&permissions=admin.access%20{}",
        Permission::ManageWikiArticles.as_str()
    );
    sqlx::query("DELETE FROM role_permissions WHERE role_id=$1 AND permission='admin.roles.grant'")
        .bind(protected)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            format!("{widen}&reason=role_assignment")
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.roles.grant')")
        .bind(protected)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        post(&db, &cookie, &csrf, widen.clone()).await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert!(matches!(
        auth.check(context, Permission::ManageWikiArticles).await,
        Err(super::Error::Denied)
    ));
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            format!("{widen}&reason=role_assignment")
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT staff_reason FROM audit_log WHERE target=$1 AND action='rbac.role.permissions_changed'"
        ).bind(role.to_string()).fetch_one(&db.pool).await?,
        "role_assignment"
    );
    auth.check(context, Permission::ManageWikiArticles).await?;
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            format!("action=set-permissions&role={role}&permissions=admin.roles.manage&reason=role_assignment")
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            "action=create&key=privileged_editor&permissions=admin.roles.manage&reason=role_assignment".into()
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            format!("action=set-permissions&role={protected}&permissions=&reason=role_assignment")
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            format!(
                "action=set-permissions&role={role}&permissions=admin.access&reason=role_assignment"
            )
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert!(matches!(
        auth.check(context, Permission::ManageWikiArticles).await,
        Err(super::Error::Denied)
    ));
    let revoke = format!("action=revoke&account={target}&role={role}");
    assert_eq!(
        post(&db, &cookie, &csrf, revoke.clone()).await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            format!("{revoke}&reason=role_assignment")
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    let reasons: Vec<String> = sqlx::query_scalar(
        "SELECT staff_reason FROM audit_log WHERE
         (target=$1 AND action IN ('rbac.role.created','rbac.role.permissions_changed'))
         OR (target=$2 AND action IN ('rbac.role.granted','rbac.role.revoked'))",
    )
    .bind(role.to_string())
    .bind(target.to_string())
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(reasons, vec!["role_assignment"; 5]);
    db.close().await?;
    eprintln!(
        "panel_creates_and_edits_roles_with_csrf_and_privilege_guards: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn player_notes_complete_when_small_pool_is_queued_on_role_fence() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    use crate::players::{Flags, IdentityAccounts, Players};
    let started = std::time::Instant::now();
    let mut db = Fixture::open(2).await?;
    insert_account(&db, db.actor.account, "active").await?;
    db.actor.session_proof = Some(crate::test_staff::proof(&db.pool, db.actor.account).await?);
    let players = std::sync::Arc::new(Players::new(
        db.pool.clone(),
        Flags {
            players: true,
            ..Flags::default()
        },
        PortalIdentity::configured(db.pool.clone()),
        IdentityAccounts {
            accounts: oteryn_identity::accounts::Accounts {
                pool: db.pool.clone(),
            },
            projection: None,
        },
    ));
    let mut blocker = db.root.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(71010)")
        .execute(&mut *blocker)
        .await?;
    let mut tasks = Vec::new();
    for body in [
        "First verified support note",
        "Second verified support note",
    ] {
        let players = players.clone();
        let actor = db.actor;
        tasks.push(tokio::spawn(async move {
            players.note(actor, actor.account, body).await
        }));
    }
    // Same-account mutations now queue at account preparation before the fence.
    // Both connections must still be occupied and both operations must commit.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let count = staff_waiters(&db).await?;
            if count >= 2 {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    blocker.commit().await?;
    for task in tasks {
        tokio::time::timeout(std::time::Duration::from_secs(3), task).await???;
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM player_notes WHERE account_id=$1")
        .bind(db.actor.account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 2);
    db.close().await?;
    eprintln!(
        "player_notes_complete_when_small_pool_is_queued_on_role_fence: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn role_fence_wait_is_bounded_and_releases_pool_capacity() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let mut db = Fixture::open(1).await?;
    let auth = Authorizer::new(db.pool.clone(), PortalIdentity::configured(db.pool.clone()));
    insert_account(&db, db.actor.account, "active").await?;
    db.actor.session_proof = Some(crate::test_staff::proof(&db.pool, db.actor.account).await?);
    let mut blocker = db.root.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(71010)")
        .execute(&mut *blocker)
        .await?;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        auth.change_from_panel(
            db.actor,
            Uuid::now_v7(),
            super::Change::CreateRole {
                key: "bounded_wait",
                permissions: &[],
            },
        ),
    )
    .await?;
    assert!(
        matches!(result,Err(super::Error::Storage(ref e)) if matches!(e.as_database_error().and_then(|e| e.code()).as_deref(), Some("55P03" | "57014")))
    );
    blocker.rollback().await?;
    assert_eq!(
        sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    db.close().await?;
    eprintln!(
        "role_fence_wait_is_bounded_and_releases_pool_capacity: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_role_pages_and_survivor_batches_are_bounded() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let db = Fixture::open(3).await?;
    insert_account(&db, db.actor.account, "active").await?;
    sqlx::query("INSERT INTO roles(key) SELECT 'batch_'||n FROM generate_series(1,125) n")
        .execute(&db.pool)
        .await?;
    let mut cursor = None;
    let mut seen = std::collections::BTreeSet::new();
    loop {
        let page = crate::web::role_page(&db.pool, cursor).await?;
        assert!(page.len() <= 50);
        if page.is_empty() {
            break;
        }
        cursor = page.last().map(|r| r.0);
        for (id, _) in page {
            assert!(seen.insert(id));
        }
    }
    assert!(seen.len() > 125);
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(&db.pool)
        .await?;
    // More disabled candidates than a batch, followed by one eligible survivor.
    let mut holders = Vec::new();
    for n in 1..=125_u128 {
        let id = Uuid::from_u128(n);
        insert_account(&db, id, if n == 125 { "active" } else { "suspended" }).await?;
        sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
            .bind(id)
            .bind(role)
            .execute(&db.pool)
            .await?;
        holders.push(id);
    }
    let batch = crate::web::holder_batch(&db.pool, role, db.actor.account, None).await?;
    assert_eq!(batch.len(), 50);
    assert_eq!(batch, holders[..50]);
    insert_totp(&db, holders[124], true).await?;
    let (cookie, csrf) = browser(&db).await?;
    sqlx::query("INSERT INTO account_terminations(account_id,scheduled_for) VALUES($1,now()+interval '14 days')")
        .bind(holders[124]).execute(&db.pool).await?;
    let revoke = format!(
        "action=revoke&account={}&role={role}&reason=role_assignment",
        db.actor.account
    );
    assert_eq!(
        post(&db, &cookie, &csrf, revoke).await?,
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE account_terminations SET cancelled_at=now() WHERE account_id=$1")
        .bind(holders[124])
        .execute(&db.pool)
        .await?;
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            format!(
                "action=revoke&account={}&role={role}&reason=role_assignment",
                db.actor.account
            )
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    // The remaining eligible administrator may not revoke itself.
    let last = Fixture {
        pool: db.pool.clone(),
        root: db.root.clone(),
        schema: db.schema.clone(),
        actor: CheckContext {
            account: holders[124],
            ..db.actor
        },
    };
    let (cookie, csrf) = browser(&last).await?;
    assert_eq!(
        post(
            &last,
            &cookie,
            &csrf,
            format!(
                "action=revoke&account={}&role={role}&reason=role_assignment",
                holders[124]
            )
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    db.close().await?;
    eprintln!(
        "postgres_role_pages_and_survivor_batches_are_bounded duration={:?}",
        started.elapsed()
    );
    Ok(())
}

#[derive(Clone)]
struct PausedPortalIdentity {
    identity: PortalIdentity,
    authenticated: Arc<tokio::sync::Notify>,
    resume: Arc<tokio::sync::Notify>,
}
impl StaffSession for PausedPortalIdentity {
    async fn resolve(&self, session: &BrowserSession) -> Option<StaffIdentity> {
        let identity = self.identity.resolve(session).await?;
        self.authenticated.notify_one();
        self.resume.notified().await;
        Some(identity)
    }
}

#[tokio::test]
async fn postgres_a3_real_player_request_refuses_revoked_session_after_authentication() -> TestResult
{
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    use sha2::{Digest, Sha256};
    let started = std::time::Instant::now();
    let db = Fixture::open(4).await?;
    insert_account(&db, db.actor.account, "active").await?;
    let target = Uuid::now_v7();
    insert_account(&db, target, "active").await?;
    let session_id = hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()));
    let grant = hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()));
    let csrf = hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()));
    sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true)")
        .bind(db.actor.account)
        .bind(Sha256::digest(Uuid::now_v7().as_bytes()).to_vec())
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at) SELECT $1,a.id,m.generation,$2,'grant',clock_timestamp()+interval '1 hour' FROM accounts a JOIN account_mfa_totp m ON m.account_id=a.id WHERE a.id=$3")
        .bind(Sha256::digest(grant.as_bytes()).to_vec()).bind(Sha256::digest(b"unused").to_vec()).bind(db.actor.account).execute(&db.pool).await?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,idle_expires_at,absolute_expires_at,data,csrf_token,authorization_generation) SELECT $1,id,'a3-browser',now()+interval '1 hour',now()+interval '1 day',jsonb_build_object('mfa_grant',$2::text),$3,native_security_generation FROM accounts WHERE id=$4")
        .bind(Sha256::digest(session_id.as_bytes()).to_vec()).bind(&grant).bind(&csrf).bind(db.actor.account).execute(&db.pool).await?;
    let identity = PortalIdentity::configured_from(db.pool.clone(), &|key| {
        (key == "OTERYN_MFA_KEY").then(|| "12".repeat(32))
    });
    let authenticated = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let app = crate::players::http::router(
        db.pool.clone(),
        crate::players::Flags {
            players: true,
            ..Default::default()
        },
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        PausedPortalIdentity {
            identity: identity.clone(),
            authenticated: authenticated.clone(),
            resume: resume.clone(),
        },
        identity,
        crate::players::IdentityAccounts {
            accounts: oteryn_identity::accounts::Accounts {
                pool: db.pool.clone(),
            },
            projection: None,
        },
    );
    let request = Request::post(format!("/admin/players/{target}"))
        .header("host", "staff.test")
        .header("origin", "https://staff.test")
        .header("cookie", format!("__Host-oteryn_session={session_id}"))
        .header("x-csrf-token", csrf)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "action=note&body=Session+revocation+regression&reason=support_case&submission={}",
            Uuid::now_v7()
        )))?;
    let task = tokio::spawn(async move { app.oneshot(request).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), authenticated.notified()).await?;
    let mut revoke = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(db.actor.account)
        .execute(&mut *revoke)
        .await?;
    oteryn_identity::sessions::staff_revoke_all(&mut revoke, db.actor.account).await?;
    revoke.commit().await?;
    resume.notify_one();
    assert_eq!(task.await??.status(), StatusCode::FORBIDDEN);
    let notes: i64 = sqlx::query_scalar("SELECT count(*) FROM player_notes WHERE account_id=$1")
        .bind(target)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(notes, 0);
    let success: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='players.note.added'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(success, 0);
    db.close().await?;
    eprintln!(
        "postgres_a3_real_player_request_refuses_revoked_session_after_authentication duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

async fn staff_waiters(db: &Fixture) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE application_name=$1 AND datid=(SELECT oid FROM pg_database WHERE datname=current_database()) AND wait_event_type='Lock' AND (query='SELECT pg_advisory_xact_lock(71010)' OR query='SELECT id FROM accounts WHERE id=ANY($1) ORDER BY id FOR UPDATE')")
        .bind(&db.schema).fetch_one(&db.root).await
}
#[tokio::test]
async fn postgres_a3_staff_barrier_ignores_another_fixture_waiter() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let db = Fixture::open(2).await?;
    let other = Fixture::open(2).await?;
    let mut blocker = db.root.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(71010)")
        .execute(&mut *blocker)
        .await?;
    let mut unrelated = other.pool.begin().await?;
    let unrelated_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *unrelated)
        .await?;
    let unrelated_task = tokio::spawn(async move {
        super::lock_mutation(&mut unrelated).await?;
        unrelated.commit().await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2),async {
        loop {
            let waiting: bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid=$1 AND wait_event_type='Lock')").bind(unrelated_pid).fetch_one(&db.root).await?;
            if waiting { break Ok::<(),sqlx::Error>(()); }
            tokio::task::yield_now().await;
        }
    }).await??;
    let mut own = db.pool.begin().await?;
    let resume = Arc::new(tokio::sync::Notify::new());
    let go = resume.clone();
    let own_task = tokio::spawn(async move {
        go.notified().await;
        super::lock_mutation(&mut own).await?;
        own.commit().await
    });
    assert_eq!(
        staff_waiters(&db).await?,
        0,
        "a foreign fixture must not open the barrier"
    );
    resume.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if staff_waiters(&db).await? == 1 {
                break Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    blocker.commit().await?;
    own_task.await??;
    unrelated_task.await??;
    other.close().await?;
    db.close().await?;
    eprintln!(
        "postgres_a3_staff_barrier_ignores_another_fixture_waiter duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_a3_role_writer_rechecks_current_session_mfa_binding() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let db = Fixture::open(3).await?;
    insert_account(&db, db.actor.account, "active").await?;
    let mut context = db.actor;
    context.session_proof = Some(crate::test_staff::proof(&db.pool, context.account).await?);
    let auth = Authorizer::new(db.pool.clone(), PortalIdentity::configured(db.pool.clone()));
    let mut blocker = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(context.account)
        .execute(&mut *blocker)
        .await?;
    let task = tokio::spawn(async move {
        auth.change_from_panel(
            context,
            Uuid::now_v7(),
            super::Change::CreateRole {
                key: "current_mfa_binding",
                permissions: &[],
            },
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if staff_waiters(&db).await? == 1 {
                break Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    // The credential-bound token remains live, but this session no longer has
    // an MFA proof. Reusing the captured token would authorize stale authority.
    sqlx::query("UPDATE web_sessions SET data=data-'mfa_grant' WHERE account_id=$1")
        .bind(context.account)
        .execute(&mut *blocker)
        .await?;
    blocker.commit().await?;
    assert!(matches!(task.await?, Err(super::Error::Denied)));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM roles WHERE key='current_mfa_binding'")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log WHERE action='rbac.role.created'"
        )
        .fetch_one(&db.pool)
        .await?,
        0
    );
    db.close().await?;
    eprintln!(
        "postgres_a3_role_writer_rechecks_current_session_mfa_binding duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn generic_role_revocation_requires_a_nonterminating_survivor() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(3).await?;
    insert_account(&db, db.actor.account, "active").await?;
    let target = db.actor.account;
    let pending = Uuid::now_v7();
    let actor = Uuid::now_v7();
    insert_account(&db, pending, "active").await?;
    insert_account(&db, actor, "active").await?;
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(&db.pool)
        .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(pending)
        .bind(role)
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO account_terminations(account_id,scheduled_for) VALUES($1,now()+interval '14 days')")
        .bind(pending).execute(&db.pool).await?;
    insert_totp(&db, pending, true).await?;
    let manager: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('delegated_role_manager') RETURNING id")
            .fetch_one(&db.pool)
            .await?;
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.roles.manage')")
        .bind(manager)
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(actor)
        .bind(manager)
        .execute(&db.pool)
        .await?;
    let context = CheckContext {
        account: actor,
        session_proof: Some(crate::test_staff::proof(&db.pool, actor).await?),
        ..db.actor
    };
    let authorizer = Authorizer::new(db.pool.clone(), PortalIdentity::configured(db.pool.clone()));
    authorizer.check(context, Permission::ManageRoles).await?;
    let revoke = || {
        authorizer.change(
            context,
            Uuid::now_v7(),
            super::Change::Revoke {
                account: target,
                role,
            },
        )
    };
    assert!(matches!(revoke().await, Err(super::Error::Denied)));
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.roles.grant')")
        .bind(manager)
        .execute(&db.pool)
        .await?;
    assert!(matches!(revoke().await, Err(super::Error::Denied)));
    sqlx::query("UPDATE account_terminations SET cancelled_at=now() WHERE account_id=$1")
        .bind(pending)
        .execute(&db.pool)
        .await?;
    // A survivor enrollment held by a pending reset is waited for, never counted:
    // the bounded wait ends in a retryable lock timeout instead of a decision.
    let mut reset = db.pool.begin().await?;
    sqlx::query("DELETE FROM account_mfa_totp WHERE account_id=$1")
        .bind(pending)
        .execute(&mut *reset)
        .await?;
    assert!(matches!(
        revoke().await,
        Err(super::Error::Storage(ref e))
            if matches!(e.as_database_error().and_then(|e| e.code()).as_deref(), Some("55P03" | "57014"))
    ));
    reset.commit().await?;
    assert!(matches!(revoke().await, Err(super::Error::Denied)));
    insert_totp(&db, pending, true).await?;
    // A survivor whose enrollment is briefly locked by its own sign-in still counts.
    let mut busy = db.pool.begin().await?;
    sqlx::query("SELECT 1 FROM account_mfa_totp WHERE account_id=$1 FOR UPDATE")
        .bind(pending)
        .execute(&mut *busy)
        .await?;
    let release = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        busy.commit().await
    });
    assert_eq!(revoke().await?, Some(role));
    release.await??;
    db.close().await
}

#[tokio::test]
async fn role_revocation_invalidates_pending_invitations_for_that_role() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(3).await?;
    let manager = db.actor.account;
    let target = Uuid::now_v7();
    insert_account(&db, manager, "active").await?;
    insert_account(&db, target, "active").await?;
    let role = |key: &'static str| {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM roles WHERE key=$1")
            .bind(key)
            .fetch_one(&db.pool)
    };
    let (support, moderator) = (role("support").await?, role("moderator").await?);
    let assign = || {
        sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
            .bind(target)
            .bind(support)
            .execute(&db.pool)
    };
    let target_email = format!("{target}@local.test");
    // Pending invitations of both kinds: for the revoked role and recipient, for
    // another role, and for another recipient.
    let invitation = |email: String, role: Uuid| {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,expires_at)
             VALUES($1,$2,$3,'en',sha256(uuid_send(uuidv7())),now()+interval '1 day') RETURNING id",
        )
        .bind(manager)
        .bind(email)
        .bind(role)
        .fetch_one(&db.pool)
    };
    let invite = |email: String, role: Uuid| {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO staff_invites(id,email,role_ids,invited_by,token_hash,locale,created_at,expires_at)
             VALUES(uuidv7(),$1,ARRAY[$2::uuid],$3,sha256(uuid_send(uuidv7())),'en',now(),now()+interval '1 day')
             RETURNING id",
        )
        .bind(email)
        .bind(role)
        .bind(manager)
        .fetch_one(&db.pool)
    };
    let pool = &db.pool;
    let revoked = |ids: Vec<Uuid>| async move {
        sqlx::query_scalar::<_, bool>(
            "SELECT revoked_at IS NOT NULL FROM (
                 SELECT id, revoked_at FROM staff_invitations
                 UNION ALL SELECT id, revoked_at FROM staff_invites
             ) i JOIN unnest($1::uuid[]) WITH ORDINALITY AS wanted(id, n) USING (id) ORDER BY n",
        )
        .bind(ids)
        .fetch_all(pool)
        .await
    };
    let fixture = || async {
        Ok::<_, sqlx::Error>(vec![
            invitation(target_email.clone(), support).await?,
            invite(target_email.clone(), support).await?,
            invitation(target_email.clone(), moderator).await?,
            invite(target_email.clone(), moderator).await?,
            invitation("other@local.test".into(), support).await?,
            invite("other@local.test".into(), support).await?,
        ])
    };

    // Panel revocation of an ordinary role.
    assign().await?;
    let pending = fixture().await?;
    let (cookie, csrf) = browser(&db).await?;
    let revoke = format!("action=revoke&account={target}&role={support}&reason=role_assignment");
    assert_eq!(
        post(&db, &cookie, "invalid", revoke.clone()).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(revoked(pending.clone()).await?, [false; 6]);
    assert_eq!(
        post(&db, &cookie, &csrf, revoke.clone()).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        revoked(pending).await?,
        [true, true, false, false, false, false]
    );
    // Revoking a role that is no longer held changes no invitation.
    let unheld = fixture().await?;
    assert_eq!(
        post(&db, &cookie, &csrf, revoke).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(revoked(unheld).await?, [false; 6]);
    sqlx::query("UPDATE staff_invitations SET revoked_at=now() WHERE revoked_at IS NULL")
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE staff_invites SET revoked_at=now() WHERE revoked_at IS NULL")
        .execute(&db.pool)
        .await?;

    // The role-change service applies the same rule.
    assign().await?;
    let pending = fixture().await?;
    let context = CheckContext {
        session_proof: Some(crate::test_staff::proof(&db.pool, manager).await?),
        ..db.actor
    };
    Authorizer::new(db.pool.clone(), PortalIdentity::configured(db.pool.clone()))
        .change(
            context,
            Uuid::now_v7(),
            super::Change::Revoke {
                account: target,
                role: support,
            },
        )
        .await?;
    assert_eq!(
        revoked(pending).await?,
        [true, true, false, false, false, false]
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='rbac.role.revoked' AND target=$1",
    )
    .bind(target.to_string())
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(audited, 2);
    db.close().await
}

#[tokio::test]
async fn panel_permission_replacement_refuses_a_stale_form() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(3).await?;
    insert_account(&db, db.actor.account, "active").await?;
    let role: Uuid = sqlx::query_scalar(
        "WITH r AS (INSERT INTO roles(key) VALUES('stale_form_role') RETURNING id)
         INSERT INTO role_permissions(role_id,permission) SELECT id,'admin.access' FROM r
         RETURNING role_id",
    )
    .fetch_one(&db.pool)
    .await?;
    let revisions = |html: &str| -> TestResult<String> {
        Ok(html
            .split("name=\"permission_revisions\" value=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .ok_or("missing permission revisions")?
            .to_owned())
    };
    let (cookie, csrf, html) = role_page(&db, app(&db), db.actor.account).await?;
    let first = revisions(&html)?;
    assert!(first.contains(&format!("{role}:")));
    let permissions = || async {
        sqlx::query_scalar::<_, Vec<String>>(
            "SELECT ARRAY(SELECT permission FROM role_permissions WHERE role_id=$1 ORDER BY permission)",
        )
        .bind(role)
        .fetch_one(&db.pool)
        .await
    };
    let edit = |revisions: &str, permissions: &str| {
        format!(
            "action=set-permissions&role={role}&permissions={permissions}&reason=role_assignment&permission_revisions={}",
            revisions.replace(' ', "+").replace(':', "%3A")
        )
    };
    // A malformed or unrelated revision list is refused before any change.
    for bad in [
        "x",
        &format!("{role}:abc"),
        &format!("{}:{}", Uuid::now_v7(), "0".repeat(64)),
    ] {
        assert_eq!(
            post(&db, &cookie, &csrf, edit(bad, "")).await?,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(permissions().await?, ["admin.access"]);
    // The form rendered with the current revision applies once.
    assert_eq!(
        post(&db, &cookie, &csrf, edit(&first, "")).await?,
        StatusCode::SEE_OTHER
    );
    assert!(permissions().await?.is_empty());
    // Submitting the same rendered form again is stale and changes nothing.
    assert_eq!(
        post(&db, &cookie, &csrf, edit(&first, "admin.access")).await?,
        StatusCode::CONFLICT
    );
    assert!(permissions().await?.is_empty());
    // A change outside the panel also invalidates the rendered form.
    let (cookie, csrf, html) = role_page(&db, app(&db), db.actor.account).await?;
    let second = revisions(&html)?;
    assert_ne!(first, second);
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.access')")
        .bind(role)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        post(&db, &cookie, &csrf, edit(&second, "")).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(permissions().await?, ["admin.access"]);
    let changes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='rbac.role.permissions_changed' AND target=$1",
    )
    .bind(role.to_string())
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(changes, 1);
    db.close().await
}

#[tokio::test]
async fn incident_index_uses_staff_session_boundary() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
    let app = router(
        pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        crate::web::PendingAuthentication,
        crate::web::PendingAuthentication,
    );
    let response = app
        .oneshot(
            Request::get("/admin/incidents")
                .header("host", "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    Ok(())
}

#[tokio::test]
async fn incident_read_uses_current_staff_grants() -> TestResult {
    let db = Fixture::open(5).await?;
    insert_account(&db, db.actor.account, "active").await?;
    let (cookie, _) = browser(&db).await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO admin_incident_cases(investigator, world_id) VALUES($1, 'world-1') RETURNING id",
    )
    .bind(db.actor.account)
    .fetch_one(&db.pool)
    .await?;
    let mut change = db.pool.begin().await?;
    super::lock_accounts_and_mutation(&mut change, &[db.actor.account]).await?;
    let request = Request::get(format!("/admin/incidents/{id}"))
        .header("host", "staff.test")
        .header("cookie", cookie)
        .body(Body::empty())?;
    let router = app(&db);
    let read = tokio::spawn(async move { router.oneshot(request).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if staff_waiters(&db).await? == 1 {
                break Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(db.actor.account)
        .execute(&mut *change)
        .await?;
    change.commit().await?;
    assert_eq!(read.await??.status(), StatusCode::FORBIDDEN);
    let views: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='incident.viewed' AND target=$1",
    )
    .bind(id.to_string())
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(views, 0);
    db.close().await
}

#[tokio::test]
async fn incident_case_and_response_history_follow_assignment() -> TestResult {
    let db = Fixture::open(5).await?;
    let investigator = Uuid::now_v7();
    insert_account(&db, db.actor.account, "active").await?;
    insert_account(&db, investigator, "active").await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(investigator).execute(&db.pool).await?;
    let (cookie, csrf) = browser(&db).await?;
    let alarm: Uuid = sqlx::query_scalar(
        "INSERT INTO audit_log (action, target, before, after, request_id)
         VALUES ('ops.playerdata_binding_conflict', 'binding-reference', 'null',
                 '{\"record_id\":\"raw-alarm-marker\"}', uuidv7()) RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    let create = |world: &str, alarm: Uuid, authorized: bool| {
        let mut request = Request::post("/admin/incidents")
            .header("host", "staff.test")
            .header("cookie", &cookie)
            .header("origin", "https://staff.test")
            .header("content-type", "application/x-www-form-urlencoded");
        if authorized {
            request = request.header("x-csrf-token", &csrf);
        }
        request.body(Body::from(format!(
            "investigator={}&world_id={world}&node_id=&character_id=hero-1&account_ref=&alarm_id={alarm}",
            db.actor.account,
        )))
    };
    let missing_token = app(&db).oneshot(create("world-1", alarm, false)?).await?;
    assert_eq!(missing_token.status(), StatusCode::FORBIDDEN);
    let bad_scope = app(&db).oneshot(create("world%2F1", alarm, true)?).await?;
    assert_eq!(bad_scope.status(), StatusCode::BAD_REQUEST);
    let unknown_alarm = app(&db)
        .oneshot(create("world-1", Uuid::now_v7(), true)?)
        .await?;
    assert_eq!(unknown_alarm.status(), StatusCode::BAD_REQUEST);
    let opened = app(&db).oneshot(create("world-1", alarm, true)?).await?;
    assert_eq!(opened.status(), StatusCode::SEE_OTHER);
    let duplicate = app(&db).oneshot(create("world-1", alarm, true)?).await?;
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);
    let path = opened
        .headers()
        .get("location")
        .ok_or("case location")?
        .to_str()?;
    let id: Uuid = path.rsplit('/').next().ok_or("case id")?.parse()?;

    let preview: Uuid = sqlx::query_scalar(
        "WITH requests AS (INSERT INTO admin_control_requests
         (request_id,admin_operation_id,operation,operation_version,kind,target,params,params_digest,
          dry_run,risk_class,actor,reason,approvals,issued_at,expires_at,nonce,signer_key_id,canonical_envelope,signature,status)
         SELECT uuidv7(),uuidv7(),operation,1,'command',jsonb_build_object('world_id',world,'character_id',subject),
                '{}',decode(repeat('00',32),'hex'),true,'R4',$1,jsonb_build_object('ticket_ref',$2::text),'[]',
                now(),now()+interval '2 minutes',decode(repeat('00',16),'hex'),'test','x',
                decode(repeat('00',64),'hex'),'succeeded'
         FROM (VALUES ('case.operation','world-1','hero-1'),
                      ('foreign.operation','world-2','hero-1'),
                      ('other.character','world-1','hero-2')) AS scopes(operation,world,subject)
         RETURNING request_id, operation)
         SELECT request_id FROM requests WHERE operation='case.operation'",
    )
    .bind(db.actor.account)
    .bind(id.to_string())
    .fetch_one(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO admin_control_previews (id,requester,operation,permission,intent_digest,preview_digest,preview,reason)
         VALUES($1,$2,'case.operation','game.ops.read',repeat('0',64),repeat('1',64),
                '{\"message\":\"raw-preview-marker\"}', '{}')",
    )
    .bind(preview)
    .bind(db.actor.account)
    .execute(&db.pool)
    .await?;
    let approve = |actor| {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO admin_control_approvals (id,preview_id,admin_id,step_up_at,approved_at)
             VALUES(uuidv7(),$1,$2,1,2) RETURNING id",
        )
        .bind(preview)
        .bind(actor)
    };
    assert!(approve(db.actor.account).fetch_one(&db.pool).await.is_err());
    let approval = approve(investigator).fetch_one(&db.pool).await?;
    sqlx::query(
        "INSERT INTO audit_log (action,target,before,after,request_id)
         VALUES ('admin.control.transition',$1::uuid::text,'null','{\"status\":\"succeeded\"}',$1)",
    )
    .bind(preview)
    .execute(&db.pool)
    .await?;

    let get = |path: &str| {
        Request::get(path)
            .header("host", "staff.test")
            .header("cookie", &cookie)
            .header("accept-language", "en")
            .body(Body::empty())
    };
    let detail = app(&db).oneshot(get(path)?).await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(detail.into_body(), 100_000).await?.to_vec())?;
    for text in [
        "Binding conflict alarm",
        "Independent approval recorded",
        "<strong>Platform recorded ADM status</strong> · Succeeded",
        "Unavailable",
        "case.operation",
        &approval.to_string(),
    ] {
        assert!(html.contains(text), "{text}");
    }
    for text in [
        "foreign.operation",
        "other.character",
        "raw-alarm-marker",
        "raw-preview-marker",
    ] {
        assert!(!html.contains(text), "{text}");
    }
    let viewed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='incident.viewed' AND target=$2",
    )
    .bind(db.actor.account)
    .bind(id.to_string())
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(viewed, 1);
    let inverted = format!("{path}?from=2026-11-02&through=2026-11-01");
    assert_eq!(
        app(&db).oneshot(get(&inverted)?).await?.status(),
        StatusCode::BAD_REQUEST
    );

    let assignment_url = format!("/admin/incidents?assign_case_id={id}");
    let mut revisions = Vec::new();
    for _ in 0..2 {
        let form = app(&db).oneshot(get(&assignment_url)?).await?;
        assert_eq!(form.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(form.into_body(), 100_000).await?.to_vec())?;
        let revision = html
            .split_once("name=\"revision\" type=\"hidden\" value=\"")
            .and_then(|(_, value)| value.split_once('"'))
            .ok_or("missing assignment revision")?
            .0
            .parse::<i64>()?;
        revisions.push(revision);
    }
    let reassign = |revision, investigator| {
        Request::post("/admin/incidents/assign")
            .header("host", "staff.test")
            .header("cookie", &cookie)
            .header("x-csrf-token", &csrf)
            .header("origin", "https://staff.test")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "case_id={id}&investigator={investigator}&revision={revision}"
            )))
    };
    let reassigned = app(&db)
        .oneshot(reassign(revisions[0], investigator)?)
        .await?;
    assert_eq!(reassigned.status(), StatusCode::SEE_OTHER);
    let stale = app(&db)
        .oneshot(reassign(revisions[1], db.actor.account)?)
        .await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let invalid = app(&db).oneshot(reassign(0, db.actor.account)?).await?;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        app(&db).oneshot(get(path)?).await?.status(),
        StatusCode::NOT_FOUND
    );
    sqlx::query(
        "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
         SELECT policy.name,sha256(uuid_send($1)),window_start,policy.quota
         FROM (VALUES ('incident-read',60), ('incident-change',30)) AS policy(name,quota)
         CROSS JOIN generate_series(date_trunc('minute',statement_timestamp()),
             date_trunc('minute',statement_timestamp()) + interval '1 minute',
             interval '1 minute') AS windows(window_start)
         ON CONFLICT(limiter_name,key_hash,window_start) DO UPDATE SET count=excluded.count",
    )
    .bind(db.actor.account)
    .execute(&db.pool)
    .await?;
    for request in [
        get("/admin/incidents")?,
        get(path)?,
        create("world-1", alarm, true)?,
    ] {
        let response = app(&db).oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry: u64 = response.headers()["retry-after"].to_str()?.parse()?;
        assert!((1..=60).contains(&retry));
    }
    db.close().await
}

#[tokio::test]
async fn panel_protected_revoke_requires_independent_live_approval() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(5).await?;
    let requester = db.actor.account;
    let approver = Uuid::now_v7();
    let target = Uuid::now_v7();
    for account in [requester, approver, target] {
        insert_account(&db, account, "active").await?;
    }
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(&db.pool)
        .await?;
    let assign = "INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)";
    sqlx::query(assign)
        .bind(approver)
        .bind(role)
        .execute(&db.pool)
        .await?;
    let enabled =
        |actor| app_for(&db, actor).layer(axum::Extension(crate::web::PrivilegedGrantsEnabled));
    let requester_app = enabled(requester);
    let approver_app = enabled(approver);
    let (cookie, csrf, _) = role_page(&db, requester_app.clone(), requester).await?;
    let submit = |action| format!("action={action}&account={target}&role={role}");
    let assigned = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM account_roles WHERE account_id=$1 AND role_id=$2)",
        )
        .bind(target)
        .bind(role)
        .fetch_one(&db.pool)
        .await
    };
    sqlx::query(assign)
        .bind(target)
        .bind(role)
        .execute(&db.pool)
        .await?;
    crate::test_staff::proof(&db.pool, target).await?;
    let invitation: Uuid = sqlx::query_scalar(
        "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,expires_at)
         VALUES($1,$2,$3,'en',sha256(uuid_send(uuidv7())),now()+interval '1 day') RETURNING id",
    )
    .bind(approver)
    .bind(format!("{target}@local.test"))
    .bind(role)
    .fetch_one(&db.pool)
    .await?;
    for decision in [
        "expire",
        "decline-revoke",
        "withdraw-revoke",
        "reassigned",
        "approve-revoke",
    ] {
        assert_eq!(
            post_role(
                requester_app.clone(),
                &cookie,
                &csrf,
                format!("{}&reason=role_assignment", submit("revoke"))
            )
            .await?,
            StatusCode::SEE_OTHER
        );
        assert!(assigned().await?);
        let (second_cookie, second_csrf, html) =
            role_page(&db, approver_app.clone(), approver).await?;
        assert!(html.contains("decline-revoke") && html.contains("approve-revoke"));
        let id: Uuid = html
            .split("name=\"grant_request\" value=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .ok_or("missing revoke form")?
            .parse()?;
        let requested: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM audit_log WHERE request_id=$1 AND action='rbac.role.revoke_requested' AND actor=$2)")
            .bind(id).bind(requester).fetch_one(&db.pool).await?;
        assert!(requested);
        let form =
            |action| format!("action={action}&grant_request={id}&version=1&reason=role_assignment");
        let review = |action| {
            post_role(
                approver_app.clone(),
                &second_cookie,
                &second_csrf,
                form(action),
            )
        };
        assert_eq!(
            post_role(
                requester_app.clone(),
                &cookie,
                &csrf,
                form("approve-revoke")
            )
            .await?,
            StatusCode::FORBIDDEN
        );
        assert_eq!(review("approve-grant").await?, StatusCode::FORBIDDEN);
        let auth = Authorizer::new(db.pool.clone(), PortalIdentity::configured(db.pool.clone()));
        assert!(matches!(
            auth.review_privileged_change(
                CheckContext {
                    account: approver,
                    mfa_verified: false,
                    session_proof: Some(crate::test_staff::proof(&db.pool, approver).await?),
                    ..db.actor
                },
                id,
                1,
                super::privileged_grants::Review::Revoke,
                "role_assignment"
            )
            .await,
            Err(super::Error::Denied)
        ));
        if decision == "expire" {
            sqlx::query(
                "DELETE FROM role_permissions WHERE role_id=$1 AND permission='admin.roles.grant'",
            )
            .bind(role)
            .execute(&db.pool)
            .await?;
            assert_eq!(review("approve-revoke").await?, StatusCode::FORBIDDEN);
            assert_eq!(review("decline-revoke").await?, StatusCode::FORBIDDEN);
            assert!(assigned().await?);
            sqlx::query(
                "INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.roles.grant')",
            )
            .bind(role)
            .execute(&db.pool)
            .await?;
            sqlx::query("UPDATE privileged_role_grants SET expires_at=now() WHERE id=$1")
                .bind(id)
                .execute(&db.pool)
                .await?;
        } else if decision == "withdraw-revoke" {
            let body = format!(
                "action=withdraw-revoke&grant_request={id}&version=1&reason=no_longer_needed"
            );
            assert_eq!(
                post_role(
                    approver_app.clone(),
                    &second_cookie,
                    &second_csrf,
                    body.clone()
                )
                .await?,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                post_role(requester_app.clone(), &cookie, &csrf, body).await?,
                StatusCode::SEE_OTHER
            );
        } else if decision == "reassigned" {
            // The target loses the role and receives it again while the request is
            // pending; approving the old request must not remove the new assignment.
            sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=$2")
                .bind(target)
                .bind(role)
                .execute(&db.pool)
                .await?;
            sqlx::query(assign)
                .bind(target)
                .bind(role)
                .execute(&db.pool)
                .await?;
            assert_eq!(review("approve-revoke").await?, StatusCode::FORBIDDEN);
            assert!(assigned().await?);
            sqlx::query("UPDATE privileged_role_grants SET expires_at=now() WHERE id=$1")
                .bind(id)
                .execute(&db.pool)
                .await?;
        } else {
            assert_eq!(review(decision).await?, StatusCode::SEE_OTHER);
        }
        assert_eq!(review("approve-revoke").await?, StatusCode::FORBIDDEN);
        assert_eq!(assigned().await?, decision != "approve-revoke");
        let credentials: (bool, bool) = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE account_id=$1),
                    EXISTS(SELECT 1 FROM account_mfa_tokens WHERE account_id=$1)",
        )
        .bind(target)
        .fetch_one(&db.pool)
        .await?;
        let retained = decision != "approve-revoke";
        assert_eq!(credentials, (retained, retained));
        let invitation_revoked: bool =
            sqlx::query_scalar("SELECT revoked_at IS NOT NULL FROM staff_invitations WHERE id=$1")
                .bind(invitation)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(invitation_revoked, !retained);
    }
    db.close().await
}

#[tokio::test]
async fn panel_privileged_grant_stays_within_requester_and_approver() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(5).await?;
    let target = Uuid::now_v7();
    insert_account(&db, target, "active").await?;
    let role_id = |key: &'static str| {
        let pool = db.pool.clone();
        async move {
            sqlx::query_scalar::<_, Uuid>("SELECT id FROM roles WHERE key=$1")
                .bind(key)
                .fetch_one(&pool)
                .await
        }
    };
    let custom: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('grant_managers') RETURNING id")
            .fetch_one(&db.pool)
            .await?;
    for permission in ["admin.access", "admin.roles.manage", "admin.roles.grant"] {
        sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,$2)")
            .bind(custom)
            .bind(permission)
            .execute(&db.pool)
            .await?;
    }
    let pair = |role: Uuid| {
        let db = &db;
        async move {
            let accounts = [Uuid::now_v7(), Uuid::now_v7()];
            for account in accounts {
                insert_account(db, account, "active").await?;
                sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
                    .bind(account)
                    .bind(role)
                    .execute(&db.pool)
                    .await?;
            }
            TestResult::Ok(accounts)
        }
    };
    let enabled =
        |actor| app_for(&db, actor).layer(axum::Extension(crate::web::PrivilegedGrantsEnabled));
    let request = |actor: Uuid, role: Uuid| {
        let routes = enabled(actor);
        let db = &db;
        async move {
            let (cookie, csrf, _) = role_page(db, routes.clone(), actor).await?;
            confirm_password(db, actor).await?;
            post_role(
                routes,
                &cookie,
                &csrf,
                format!("action=request-grant&account={target}&role={role}&reason=role_assignment"),
            )
            .await
        }
    };
    let requests = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM privileged_role_grants WHERE target=$1")
            .bind(target)
            .fetch_one(&db.pool)
            .await
    };
    let platform_admin = role_id("platform_admin").await?;
    let security_admin = role_id("security_admin").await?;

    // Managers holding only the role-management permissions cannot hand out more.
    let [managers, _] = pair(custom).await?;
    assert_eq!(
        request(managers, platform_admin).await?,
        StatusCode::FORBIDDEN
    );
    let [security, _] = pair(security_admin).await?;
    assert_eq!(
        request(security, platform_admin).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(requests().await?, 0);

    // Full administrators may grant a role they contain, and the approver is
    // checked again when approving.
    let [requester, approver] = pair(platform_admin).await?;
    assert_eq!(
        request(requester, security_admin).await?,
        StatusCode::SEE_OTHER
    );
    let id: Uuid = sqlx::query_scalar("SELECT id FROM privileged_role_grants WHERE target=$1")
        .bind(target)
        .fetch_one(&db.pool)
        .await?;
    let approver_app = enabled(approver);
    let (cookie, csrf, _) = role_page(&db, approver_app.clone(), approver).await?;
    confirm_password(&db, approver).await?;
    let approve = || {
        post_role(
            approver_app.clone(),
            &cookie,
            &csrf,
            format!("action=approve-grant&grant_request={id}&version=1&reason=role_assignment"),
        )
    };
    sqlx::query("UPDATE account_roles SET role_id=$2 WHERE account_id=$1")
        .bind(approver)
        .bind(custom)
        .execute(&db.pool)
        .await?;
    assert_eq!(approve().await?, StatusCode::FORBIDDEN);
    let assigned = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM account_roles WHERE account_id=$1 AND role_id=$2)",
        )
        .bind(target)
        .bind(security_admin)
        .fetch_one(&db.pool)
        .await
    };
    assert!(!assigned().await?);
    sqlx::query("UPDATE account_roles SET role_id=$2 WHERE account_id=$1")
        .bind(approver)
        .bind(platform_admin)
        .execute(&db.pool)
        .await?;
    assert_eq!(approve().await?, StatusCode::SEE_OTHER);
    assert!(assigned().await?);

    // Ownership is never granted through the workflow, even by a full administrator.
    let owner: Uuid = sqlx::query_scalar(
        "INSERT INTO roles(key) VALUES('owner') ON CONFLICT (key) DO UPDATE SET key=EXCLUDED.key RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        post_role(
            approver_app.clone(),
            &cookie,
            &csrf,
            format!("action=request-grant&account={target}&role={owner}&reason=role_assignment"),
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    let owner_requests: i64 =
        sqlx::query_scalar("SELECT count(*) FROM privileged_role_grants WHERE role=$1")
            .bind(owner)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(owner_requests, 0);
    let owners: i64 = sqlx::query_scalar("SELECT count(*) FROM account_roles WHERE role_id=$1")
        .bind(owner)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(owners, 0);
    Ok(())
}

#[tokio::test]
async fn panel_role_request_decisions_are_final() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(5).await?;
    let requester = db.actor.account;
    let approver = Uuid::now_v7();
    let target = Uuid::now_v7();
    for account in [requester, approver, target] {
        insert_account(&db, account, "active").await?;
    }
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(&db.pool)
        .await?;
    let assign = "INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)";
    sqlx::query(assign)
        .bind(approver)
        .bind(role)
        .execute(&db.pool)
        .await?;
    let enabled =
        |actor| app_for(&db, actor).layer(axum::Extension(crate::web::PrivilegedGrantsEnabled));
    let requester_app = enabled(requester);
    let approver_app = enabled(approver);
    let (cookie, csrf, _) = role_page(&db, requester_app.clone(), requester).await?;
    let (second_cookie, second_csrf, _) = role_page(&db, approver_app.clone(), approver).await?;
    confirm_password(&db, requester).await?;
    confirm_password(&db, approver).await?;
    for action in ["decline-grant", "withdraw-grant"] {
        assert_eq!(
            post_role(
                requester_app.clone(),
                &cookie,
                &csrf,
                format!("action=request-grant&account={target}&role={role}&reason=role_assignment")
            )
            .await?,
            StatusCode::SEE_OTHER
        );
        let id: Uuid = sqlx::query_scalar(
            "SELECT id FROM privileged_role_grants WHERE requester=$1 ORDER BY id DESC LIMIT 1",
        )
        .bind(requester)
        .fetch_one(&db.pool)
        .await?;
        let body = |reason| format!("action={action}&grant_request={id}&version=1&reason={reason}");
        let (right, wrong) = if action == "withdraw-grant" {
            (
                (&requester_app, &cookie, &csrf),
                (&approver_app, &second_cookie, &second_csrf),
            )
        } else {
            (
                (&approver_app, &second_cookie, &second_csrf),
                (&requester_app, &cookie, &csrf),
            )
        };
        assert_eq!(
            post_role(wrong.0.clone(), wrong.1, wrong.2, body("incorrect_request")).await?,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post_role(right.0.clone(), right.1, right.2, body("unknown")).await?,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let decide = || post_role(right.0.clone(), right.1, right.2, body("incorrect_request"));
        let (first, second) = tokio::join!(decide(), decide());
        let outcomes = [first?, second?];
        assert!(outcomes.contains(&StatusCode::SEE_OTHER));
        assert!(outcomes.contains(&StatusCode::FORBIDDEN));
        assert_eq!(
            post_role(
                approver_app.clone(),
                &second_cookie,
                &second_csrf,
                format!("action=approve-grant&grant_request={id}&version=1&reason=role_assignment")
            )
            .await?,
            StatusCode::FORBIDDEN
        );
        let rows = super::privileged_grants::requests(&db.pool, None, 25, true).await?;
        let row = rows
            .iter()
            .find(|row| row.id == id)
            .ok_or("missing decision")?;
        assert_eq!(row.decision_reason.as_deref(), Some("incorrect_request"));
        assert_eq!(
            row.decision_actor,
            Some(if action == "withdraw-grant" {
                requester
            } else {
                approver
            })
        );
    }
    let response = requester_app
        .oneshot(
            Request::get("/admin/roles?lang=en")
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let history = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(history.contains("Rejected") && history.contains("Withdrawn"));
    assert!(history.contains("Request entered by mistake"));
    db.close().await
}

#[tokio::test]
async fn panel_protected_grant_requires_independent_live_approval() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(5).await?;
    let requester = db.actor.account;
    let approver = Uuid::now_v7();
    let target = Uuid::now_v7();
    for account in [requester, approver, target] {
        insert_account(&db, account, "active").await?;
    }
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(&db.pool)
        .await?;
    let assign = "INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)";
    sqlx::query(assign)
        .bind(approver)
        .bind(role)
        .execute(&db.pool)
        .await?;
    let enabled =
        |actor| app_for(&db, actor).layer(axum::Extension(crate::web::PrivilegedGrantsEnabled));
    let requester_app = enabled(requester);
    let approver_app = enabled(approver);
    let (cookie, csrf, _) = role_page(&db, requester_app.clone(), requester).await?;
    let submit = |action| format!("action={action}&account={target}&role={role}");
    assert_eq!(
        post_role(
            requester_app.clone(),
            &cookie,
            &csrf,
            format!("{}&reason=role_assignment", submit("grant"))
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_role(app(&db), &cookie, &csrf, submit("request-grant")).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post_role(
            requester_app.clone(),
            &cookie,
            &csrf,
            submit("request-grant")
        )
        .await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // A grant request needs a recent password confirmation.
    let request_grant = || {
        post_role(
            requester_app.clone(),
            &cookie,
            &csrf,
            format!("{}&reason=role_assignment", submit("request-grant")),
        )
    };
    assert_eq!(request_grant().await?, StatusCode::FORBIDDEN);
    confirm_password(&db, requester).await?;
    assert_eq!(request_grant().await?, StatusCode::SEE_OTHER);
    let assigned = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM account_roles WHERE account_id=$1 AND role_id=$2)",
        )
        .bind(target)
        .bind(role)
        .fetch_one(&db.pool)
        .await
    };
    assert!(!assigned().await?);
    let (second_cookie, second_csrf, html) = role_page(&db, approver_app.clone(), approver).await?;
    assert!(html.contains(&target.to_string()));
    assert!(html.contains("platform_admin"));
    confirm_password(&db, approver).await?;
    let request: Uuid = html
        .split("name=\"grant_request\" value=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .ok_or("missing grant approval form")?
        .parse()?;
    let approve = |version| {
        format!(
            "action=approve-grant&grant_request={request}&version={version}&reason=role_assignment"
        )
    };
    assert_eq!(
        post_role(
            approver_app.clone(),
            &second_cookie,
            &second_csrf,
            format!("action=approve-grant&grant_request={request}&version=1")
        )
        .await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        post_role(requester_app, &cookie, &csrf, approve(1)).await?,
        StatusCode::FORBIDDEN
    );
    let approve_as_second = |version| {
        post_role(
            approver_app.clone(),
            &second_cookie,
            &second_csrf,
            approve(version),
        )
    };
    assert_eq!(approve_as_second(2).await?, StatusCode::FORBIDDEN);

    sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=$2")
        .bind(requester)
        .bind(role)
        .execute(&db.pool)
        .await?;
    assert_eq!(approve_as_second(1).await?, StatusCode::FORBIDDEN);
    sqlx::query(assign)
        .bind(requester)
        .bind(role)
        .execute(&db.pool)
        .await?;

    sqlx::query("DELETE FROM role_permissions WHERE role_id=$1 AND permission='audit.view'")
        .bind(role)
        .execute(&db.pool)
        .await?;
    assert_eq!(approve_as_second(1).await?, StatusCode::FORBIDDEN);
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'audit.view')")
        .bind(role)
        .execute(&db.pool)
        .await?;

    sqlx::query(
        "ALTER TABLE audit_log ADD CONSTRAINT refuse_grant_audit
        CHECK (action <> 'rbac.role.granted') NOT VALID",
    )
    .execute(&db.pool)
    .await?;
    assert_eq!(approve_as_second(1).await?, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!assigned().await?);
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT refuse_grant_audit")
        .execute(&db.pool)
        .await?;

    let (first, second) = tokio::join!(approve_as_second(1), approve_as_second(1));
    let outcomes = [first?, second?];
    assert!(outcomes.contains(&StatusCode::SEE_OTHER));
    assert!(outcomes.contains(&StatusCode::FORBIDDEN));
    assert!(assigned().await?);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='rbac.role.granted' AND actor=$1 AND target=$2 AND request_id=$3",
    )
    .bind(approver)
    .bind(target.to_string())
    .bind(request)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(count, 1);
    let reasons: Vec<String> = sqlx::query_scalar(
        "SELECT staff_reason FROM audit_log WHERE request_id=$1 AND action IN ('rbac.role.granted','rbac.role.grant_requested') ORDER BY action",
    ).bind(request).fetch_all(&db.pool).await?;
    assert_eq!(reasons, ["role_assignment", "role_assignment"]);
    db.close().await
}

#[tokio::test]
async fn panel_grant_only_role_requires_independent_approval() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(3).await?;
    let requester = db.actor.account;
    let approver = Uuid::now_v7();
    let target = Uuid::now_v7();
    for account in [requester, approver, target] {
        insert_account(&db, account, "active").await?;
    }
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'",
    )
    .bind(approver)
    .execute(&db.pool)
    .await?;
    let enabled =
        |actor| app_for(&db, actor).layer(axum::Extension(crate::web::PrivilegedGrantsEnabled));
    let requester_app = enabled(requester);
    let (cookie, csrf, _) = role_page(&db, requester_app.clone(), requester).await?;
    crate::test_staff::recent_password(&db.pool, &cookie).await?;
    let request_as_manager = |body| post_role(requester_app.clone(), &cookie, &csrf, body);
    assert_eq!(
        request_as_manager(
            "action=create-grant-role&key=grant_only&permissions=admin.roles.grant&reason=role_assignment"
                .into(),
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='grant_only'")
        .fetch_one(&db.pool)
        .await?;
    let assignment =
        |action| format!("action={action}&account={target}&role={role}&reason=role_assignment");
    let remove_grant = || {
        sqlx::query("DELETE FROM role_permissions WHERE permission='admin.roles.grant' AND role_id=(SELECT id FROM roles WHERE key='platform_admin')")
            .execute(&db.pool)
    };
    let restore_grant = || {
        sqlx::query("INSERT INTO role_permissions(role_id,permission) SELECT id,'admin.roles.grant' FROM roles WHERE key='platform_admin'")
            .execute(&db.pool)
    };
    remove_grant().await?;
    assert_eq!(
        request_as_manager(assignment("request-grant")).await?,
        StatusCode::FORBIDDEN
    );
    restore_grant().await?;
    assert_eq!(
        request_as_manager(assignment("grant")).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request_as_manager(assignment("request-grant")).await?,
        StatusCode::SEE_OTHER
    );

    let approver_app = enabled(approver);
    let (second_cookie, second_csrf, html) = role_page(&db, approver_app.clone(), approver).await?;
    crate::test_staff::recent_password(&db.pool, &second_cookie).await?;
    let request: Uuid = html
        .split("name=\"grant_request\" value=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .ok_or("missing grant approval form")?
        .parse()?;
    let approve =
        format!("action=approve-grant&grant_request={request}&version=1&reason=role_assignment");
    assert_eq!(
        request_as_manager(approve.clone()).await?,
        StatusCode::FORBIDDEN
    );
    let assigned = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM account_roles WHERE account_id=$1 AND role_id=$2)",
        )
        .bind(target)
        .bind(role)
        .fetch_one(&db.pool)
    };
    assert!(!assigned().await?);
    remove_grant().await?;
    assert_eq!(
        post_role(
            approver_app.clone(),
            &second_cookie,
            &second_csrf,
            approve.clone()
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    restore_grant().await?;
    assert_eq!(
        post_role(
            approver_app.clone(),
            &second_cookie,
            &second_csrf,
            format!(
                "action=approve-grant&grant_request={request}&version=0&reason=role_assignment"
            ),
        )
        .await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post_role(approver_app, &second_cookie, &second_csrf, approve).await?,
        StatusCode::SEE_OTHER
    );
    assert!(assigned().await?);
    db.close().await
}

#[tokio::test]
async fn role_removal_retires_pending_grant_requests() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(3).await?;
    let requester = db.actor.account;
    let approver = Uuid::now_v7();
    let target = Uuid::now_v7();
    for account in [requester, approver, target] {
        insert_account(&db, account, "active").await?;
    }
    for account in [approver, target] {
        sqlx::query(
            "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'",
        )
        .bind(account)
        .execute(&db.pool)
        .await?;
    }
    let role: Uuid = sqlx::query_scalar(
        "WITH new_role AS (INSERT INTO roles(key) VALUES ('grant_only') RETURNING id)
         INSERT INTO role_permissions(role_id,permission)
         SELECT id, 'admin.roles.grant' FROM new_role RETURNING role_id",
    )
    .fetch_one(&db.pool)
    .await?;
    let enabled =
        |actor| app_for(&db, actor).layer(axum::Extension(crate::web::PrivilegedGrantsEnabled));
    let (cookie, csrf, _) = role_page(&db, enabled(requester), requester).await?;
    crate::test_staff::recent_password(&db.pool, &cookie).await?;
    let assignment =
        |action| format!("action={action}&account={target}&role={role}&reason=role_assignment");
    assert_eq!(
        post_role(
            enabled(requester),
            &cookie,
            &csrf,
            assignment("request-grant")
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    let request: Uuid =
        sqlx::query_scalar("SELECT id FROM privileged_role_grants WHERE target=$1 AND role=$2")
            .bind(target)
            .bind(role)
            .fetch_one(&db.pool)
            .await?;

    // The target gains the role outside this request (as an accepted invitation
    // does) and then gives it up through the self-revocation path.
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(target)
        .bind(role)
        .execute(&db.pool)
        .await?;
    let (target_cookie, target_csrf, _) = role_page(&db, enabled(target), target).await?;
    assert_eq!(
        post_role(
            enabled(target),
            &target_cookie,
            &target_csrf,
            assignment("revoke")
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    let assigned = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM account_roles WHERE account_id=$1 AND role_id=$2)",
        )
        .bind(target)
        .bind(role)
        .fetch_one(&db.pool)
    };
    assert!(!assigned().await?);

    let (second_cookie, second_csrf, html) = role_page(&db, enabled(approver), approver).await?;
    crate::test_staff::recent_password(&db.pool, &second_cookie).await?;
    assert!(!html.contains(&request.to_string()));
    let approve =
        format!("action=approve-grant&grant_request={request}&version=1&reason=role_assignment");
    assert_eq!(
        post_role(enabled(approver), &second_cookie, &second_csrf, approve).await?,
        StatusCode::FORBIDDEN
    );
    assert!(!assigned().await?);
    db.close().await
}

#[tokio::test]
async fn upgrade_retires_grant_requests_made_before_a_revocation() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open_at(3, Some(20261218100500)).await?;
    let requester = db.actor.account;
    let target = Uuid::now_v7();
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='security_admin'")
        .fetch_one(&db.pool)
        .await?;
    let insert_request = |id: Uuid| {
        sqlx::query(
            "INSERT INTO privileged_role_grants(id,target,role,requester,role_key,permissions)
             VALUES ($1,$2,$3,$4,'security_admin','{}')",
        )
        .bind(id)
        .bind(target)
        .bind(role)
        .bind(requester)
        .execute(&db.pool)
    };
    let audit = |request: Uuid, action: &'static str| {
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             VALUES ($1,$2,$3,jsonb_build_object('role',$4::uuid),'{}',$5)",
        )
        .bind(requester)
        .bind(action)
        .bind(target.to_string())
        .bind(role)
        .bind(request)
        .execute(&db.pool)
    };
    let stale = Uuid::now_v7();
    insert_request(stale).await?;
    audit(stale, "rbac.role.grant_requested").await?;
    audit(Uuid::now_v7(), "rbac.role.revoked").await?;
    let fresh = Uuid::now_v7();
    insert_request(fresh).await?;
    audit(fresh, "rbac.role.grant_requested").await?;

    oteryn_db::migrate(&db.pool).await?;
    let live = |id: Uuid| {
        sqlx::query_scalar::<_, bool>(
            "SELECT expires_at > clock_timestamp() FROM privileged_role_grants WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&db.pool)
    };
    assert!(!live(stale).await?);
    assert!(live(fresh).await?);
    db.close().await
}

#[tokio::test]
async fn backlog_pg_role_edit_locks_holder_accounts_before_rbac_fence() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(4).await?;
    insert_account(&db, db.actor.account, "active").await?;
    let holder = Uuid::now_v7();
    insert_account(&db, holder, "active").await?;
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('test_editable') RETURNING id")
            .fetch_one(&db.pool)
            .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(holder)
        .bind(role)
        .execute(&db.pool)
        .await?;
    let (cookie, csrf) = browser(&db).await?;
    crate::test_staff::recent_password(&db.pool, &cookie).await?;
    let routes = app(&db);
    let edit = Request::post("/admin/roles")
        .header("host", "staff.test")
        .header("origin", "https://staff.test")
        .header("cookie", cookie)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "_csrf={csrf}&action=set-permissions&role={role}&permissions=admin.access&reason=role_assignment"
        )))?;
    let response =
        crate::test_staff::race_account_before_fence(&db.pool, holder, routes.oneshot(edit))
            .await??;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    db.close().await
}

#[tokio::test]
async fn widening_an_assigned_role_requires_the_direct_grant_controls() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(3).await?;
    insert_account(&db, db.actor.account, "active").await?;
    let recipient = Uuid::now_v7();
    insert_account(&db, recipient, "active").await?;
    let assigned: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES ('assigned_finance') RETURNING id")
            .fetch_one(&db.pool)
            .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(recipient)
        .bind(assigned)
        .execute(&db.pool)
        .await?;
    let (cookie, csrf) = browser(&db).await?;
    let edit = format!("action=set-permissions&role={assigned}&permissions=payments.reconcile");
    let confirmed = format!("{edit}&reason=role_assignment");
    let grant_role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(&db.pool)
        .await?;
    sqlx::query("DELETE FROM role_permissions WHERE role_id=$1 AND permission='admin.roles.grant'")
        .bind(grant_role)
        .execute(&db.pool)
        .await?;
    crate::test_staff::recent_password(&db.pool, &cookie).await?;
    for form in [&edit, &confirmed] {
        assert_eq!(
            post(&db, &cookie, &csrf, form.clone()).await?,
            StatusCode::FORBIDDEN
        );
    }

    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES ($1,'admin.roles.grant')")
        .bind(grant_role)
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE web_sessions SET sudo_until=clock_timestamp() WHERE account_id=$1")
        .bind(db.actor.account)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        post(&db, &cookie, &csrf, confirmed.clone()).await?,
        StatusCode::FORBIDDEN
    );
    crate::test_staff::recent_password(&db.pool, &cookie).await?;
    assert_eq!(
        post(&db, &cookie, &csrf, edit.clone()).await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        post(&db, &cookie, "invalid", confirmed.clone()).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&db, &cookie, &csrf, format!("{edit}&reason=unapproved")).await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let recipient_context = CheckContext {
        account: recipient,
        ..db.actor
    };
    let auth = Authorizer::new(db.pool.clone(), PortalIdentity::configured(db.pool.clone()));
    let evidence = || async {
        sqlx::query_as::<_, (serde_json::Value, serde_json::Value, String)>(
            "SELECT before,after,staff_reason FROM audit_log WHERE action='rbac.role.permissions_changed' AND target=$1",
        ).bind(assigned.to_string()).fetch_all(&db.pool).await
    };
    assert!(matches!(
        auth.check(recipient_context, Permission::ReconcilePayments)
            .await,
        Err(super::Error::Denied)
    ));
    assert!(evidence().await?.is_empty());
    assert_eq!(
        post(&db, &cookie, &csrf, confirmed.clone()).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(&db, &cookie, &csrf, confirmed).await?,
        StatusCode::SEE_OTHER
    );
    auth.check(recipient_context, Permission::ReconcilePayments)
        .await?;
    assert_eq!(
        evidence().await?,
        vec![(
            serde_json::json!({"permissions": []}),
            serde_json::json!({"permissions": ["payments.reconcile"]}),
            "role_assignment".into()
        )]
    );
    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            format!("action=set-permissions&role={assigned}&permissions=")
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert!(matches!(
        auth.check(recipient_context, Permission::ReconcilePayments)
            .await,
        Err(super::Error::Denied)
    ));
    db.close().await
}

#[tokio::test]
async fn narrowing_a_held_role_commits_before_revoking_the_staff_session() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    for reason in ["", "&reason=role_assignment"] {
        assert_held_role_narrowing(reason).await?;
    }
    Ok(())
}

async fn assert_held_role_narrowing(reason: &str) -> TestResult {
    let db = Fixture::open(3).await?;
    insert_account(&db, db.actor.account, "active").await?;
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES ('secondary_finance') RETURNING id")
            .fetch_one(&db.pool)
            .await?;
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission) VALUES ($1,'payments.reconcile')",
    )
    .bind(role)
    .execute(&db.pool)
    .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(db.actor.account)
        .bind(role)
        .execute(&db.pool)
        .await?;
    let (cookie, csrf) = browser(&db).await?;
    crate::test_staff::recent_password(&db.pool, &cookie).await?;
    sqlx::query("DELETE FROM role_permissions WHERE role_id=(SELECT id FROM roles WHERE key='platform_admin') AND permission='admin.roles.grant'")
        .execute(&db.pool).await?;

    assert_eq!(
        post(
            &db,
            &cookie,
            &csrf,
            format!("action=set-permissions&role={role}&permissions={reason}")
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    let audit: Vec<(serde_json::Value, serde_json::Value, Option<String>)> = sqlx::query_as(
        "SELECT before,after,staff_reason FROM audit_log WHERE action='rbac.role.permissions_changed' AND target=$1",
    ).bind(role.to_string()).fetch_all(&db.pool).await?;
    assert_eq!(
        audit,
        [(
            serde_json::json!({"permissions": ["payments.reconcile"]}),
            serde_json::json!({"permissions": []}),
            None
        )]
    );
    let remaining: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM role_permissions WHERE role_id=$1),
                (SELECT count(*) FROM web_sessions WHERE account_id=$2),
                (SELECT count(*) FROM account_mfa_tokens WHERE account_id=$2)",
    )
    .bind(role)
    .bind(db.actor.account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(remaining, (0, 0, 0));
    db.close().await
}

fn evidence_request(cookie: &str, csrf: &str, day: &str) -> TestResult<Request<Body>> {
    Ok(Request::post("/admin/audit-evidence")
        .header("host", "staff.test")
        .header("cookie", cookie)
        .header("x-csrf-token", csrf)
        .header("origin", "https://staff.test")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!("day={day}")))?)
}

#[tokio::test]
async fn audit_evidence_refuses_alarm_day_without_game_ops_read() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(5).await?;
    let actor = db.actor.account;
    insert_account(&db, actor, "active").await?;
    sqlx::query("UPDATE account_roles SET role_id=(SELECT id FROM roles WHERE key='security_admin') WHERE account_id=$1")
        .bind(actor).execute(&db.pool).await?;
    let router = crate::web::panel_router(
        db.pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Session(actor, db.pool.clone()),
        PortalIdentity::configured(db.pool.clone()),
        false,
        true,
    );
    let (cookie, csrf, _) = role_page(&db, router.clone(), actor).await?;
    let day: String = sqlx::query_scalar(
        "INSERT INTO audit_log (action,target,before,after,request_id,created_at)
         VALUES ($1,'restricted-binding','null','{}',uuidv7(),
                 date_trunc('day', clock_timestamp(), 'UTC') - interval '12 hours')
         RETURNING evidence_day::text",
    )
    .bind(crate::audit::BINDING_ALARM_ACTION)
    .fetch_one(&db.pool)
    .await?;
    let ordinary: String = sqlx::query_scalar("SELECT ($1::text::date-1)::text")
        .bind(&day)
        .fetch_one(&db.pool)
        .await?;
    let ordinary = router
        .clone()
        .oneshot(evidence_request(&cookie, &csrf, &ordinary)?)
        .await?;
    assert_eq!(ordinary.status(), StatusCode::OK);
    let refused = router
        .clone()
        .oneshot(evidence_request(&cookie, &csrf, &day)?)
        .await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(refused.into_body(), 100_000).await?;
    assert!(!String::from_utf8_lossy(&body).contains("restricted-binding"));
    let sealed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_evidence_seals WHERE day=$1::text::date)",
    )
    .bind(&day)
    .fetch_one(&db.pool)
    .await?;
    assert!(!sealed);

    sqlx::query("INSERT INTO account_roles(account_id, role_id) SELECT $1,id FROM roles WHERE key='game_viewer'")
        .bind(actor).execute(&db.pool).await?;
    let allowed = router
        .oneshot(evidence_request(&cookie, &csrf, &day)?)
        .await?;
    assert_eq!(allowed.status(), StatusCode::OK);
    let body = to_bytes(allowed.into_body(), 100_000).await?;
    let evidence: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(
        evidence["entries"][0]["record"]["target"],
        "restricted-binding"
    );
    db.close().await
}

#[tokio::test]
async fn audit_evidence_waits_for_account_before_locking_session() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(5).await?;
    let actor = db.actor.account;
    insert_account(&db, actor, "active").await?;
    let (cookie, csrf) = browser(&db).await?;
    let day: String =
        sqlx::query_scalar("SELECT ((clock_timestamp() AT TIME ZONE 'UTC')::date-1)::text")
            .fetch_one(&db.pool)
            .await?;
    let router = app(&db);
    let request = evidence_request(&cookie, &csrf, &day)?;
    let response = crate::test_staff::race_account_before_fence(&db.pool, actor, async move {
        router.oneshot(request).await
    })
    .await??;
    assert_eq!(response.status(), StatusCode::OK);

    let router = app(&db);
    let request = evidence_request(&cookie, &csrf, &day)?;
    let refused = crate::test_staff::race_session_revocation(&db.pool, actor, async move {
        router.oneshot(request).await
    })
    .await??;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let exports: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='audit.evidence.exported'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(exports, 1);
    db.close().await
}

const STAFF_MAIL_CASE: &str = "TEST_STAFF_INVITATION_MAIL_CASE";

fn run_staff_mail_cases(test: &str, cases: &[(&str, &str, &str)]) -> TestResult {
    // Give each configuration its own process without mutating the test runner's environment.
    for (case, setting, value) in cases {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", test, "--nocapture"])
            .env(STAFF_MAIL_CASE, case)
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.test/")
            .env("OTERYN_SMTP_HOST", "smtp.example.test")
            .env("OTERYN_SMTP_USERNAME", "test-user")
            .env("OTERYN_SMTP_PASSWORD", "test-password")
            .env("OTERYN_SMTP_TLS_MODE", "implicit")
            .env("OTERYN_SMTP_PORT", "2465")
            .env_remove("OTERYN_SMTP_FROM")
            .env("OTERYN_MAIL_FROM", "portal@example.test")
            .env("OTERYN_MFA_KEY", "ab".repeat(32))
            .env(setting, value)
            .status()?;
        assert!(status.success(), "staff invitation mail case {case}");
    }
    Ok(())
}

#[tokio::test]
async fn postgres_staff_invitation_requires_deliverable_mail() -> TestResult {
    let Ok(case) = std::env::var(STAFF_MAIL_CASE) else {
        return run_staff_mail_cases(
            "rbac::panel_tests::postgres_staff_invitation_requires_deliverable_mail",
            &[
                ("http", "OTERYN_PUBLIC_ORIGIN", "http://portal.test"),
                (
                    "fragment",
                    "OTERYN_PUBLIC_ORIGIN",
                    "https://portal.test/#fragment",
                ),
                (
                    "origin-port",
                    "OTERYN_PUBLIC_ORIGIN",
                    "https://portal.test:0",
                ),
                ("tls", "OTERYN_SMTP_TLS_MODE", "plain"),
                ("port", "OTERYN_SMTP_PORT", "0"),
                ("sender", "OTERYN_MAIL_FROM", "not-an-address"),
                ("key", "OTERYN_MFA_KEY", "bad-key"),
                ("valid", "OTERYN_SMTP_TLS_MODE", "implicit"),
            ],
        );
    };

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(3).await?;
    let actor = db.actor.account;
    insert_account(&db, actor, "active").await?;
    let support: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='support'")
        .fetch_one(&db.pool)
        .await?;
    let (cookie, csrf) = browser(&db).await?;
    let app = app(&db);
    let path = "/admin/roles/invitations";
    let post_invite = |routes: Router, lang: &str, role: Uuid, csrf: &str, days: i32| {
        let request = Request::post(path)
            .header("host", "staff.test")
            .header("cookie", &cookie)
            .header("x-csrf-token", csrf)
            .header("origin", "https://staff.test")
            .header("accept-language", lang)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "email={lang}%40example.test&role={role}&days={days}&request_key={}",
                Uuid::now_v7()
            )));
        async move { Ok::<_, Box<dyn std::error::Error + Send + Sync>>(routes.oneshot(request?).await?) }
    };

    let valid = case == "valid";
    for lang in ["en", "pl"] {
        if valid {
            let (first, second) = tokio::join!(
                post_invite(app.clone(), lang, support, &csrf, 7),
                post_invite(app.clone(), lang, support, &csrf, 7)
            );
            let (first, second) = (first?, second?);
            let (response, duplicate) = if first.status() == StatusCode::SEE_OTHER {
                (first, second)
            } else {
                (second, first)
            };
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(duplicate.status(), StatusCode::CONFLICT);
            assert_eq!(
                response.headers()["location"],
                format!("{path}?result=created")
            );
            assert_eq!(
                post_invite(app.clone(), lang, support, &csrf, 7)
                    .await?
                    .status(),
                StatusCode::CONFLICT
            );
        } else {
            let response = post_invite(app.clone(), lang, support, &csrf, 7).await?;
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{case}/{lang}"
            );
            let body = to_bytes(response.into_body(), 100_000).await?;
            let body = std::str::from_utf8(&body)?;
            assert!(body.contains(&crate::web::text(lang, "invite-service-unavailable")));
        }
        let page = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header("host", "staff.test")
                    .header("cookie", &cookie)
                    .header("accept-language", lang)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let body = to_bytes(page.into_body(), 100_000).await?;
        let body = std::str::from_utf8(&body)?;
        assert_eq!(body.contains(&format!("action=\"{path}\"")), valid);
        if valid {
            assert!(body.contains(&format!("{lang}@example.test")));
        } else {
            assert!(body.contains(&crate::web::text(lang, "invite-service-unavailable")));
        }
    }

    if valid {
        let disabled = router(
            db.pool.clone(),
            PanelConfig {
                admin_panel: false,
                host: "staff.test".into(),
            },
            Session(actor, db.pool.clone()),
            PortalIdentity::configured(db.pool.clone()),
        );
        assert_eq!(
            post_invite(disabled.clone(), "en", support, &csrf, 7)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        for path in ["/admin/roles", path] {
            assert_eq!(
                disabled
                    .clone()
                    .oneshot(
                        Request::get(path)
                            .header("host", "staff.test")
                            .header("cookie", &cookie)
                            .body(Body::empty())?
                    )
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
        }
        assert_eq!(
            post_invite(app.clone(), "en", support, "invalid", 7)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post_invite(app.clone(), "en", support, &csrf, 0)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        let admin: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(
            post_invite(app, "en", admin, &csrf, 7).await?.status(),
            StatusCode::FORBIDDEN
        );
    }

    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM staff_invitations),
                (SELECT count(*) FROM outbox WHERE kind = 'email.staff_invitation'),
                (SELECT count(*) FROM audit_log WHERE action = 'rbac.invitation.created')",
    )
    .fetch_one(&db.pool)
    .await?;
    let expected = if valid { 2 } else { 0 };
    assert_eq!(counts, (expected, expected, expected));
    if valid {
        let committed: Vec<(String, String)> = sqlx::query_as(
            "SELECT i.locale, i.email FROM staff_invitations i
             JOIN outbox o ON o.kind = 'email.staff_invitation'
                 AND o.payload = jsonb_build_object('invitation', i.id)
             JOIN audit_log a ON a.action = 'rbac.invitation.created' AND a.target = i.id::text
             WHERE i.role_id = $1 AND i.expires_at = i.created_at + interval '168 hours'
             ORDER BY i.locale",
        )
        .bind(support)
        .fetch_all(&db.pool)
        .await?;
        assert_eq!(
            committed,
            [
                ("en".into(), "en@example.test".into()),
                ("pl".into(), "pl@example.test".into())
            ]
        );
    }
    db.close().await
}

#[tokio::test]
async fn postgres_invitation_views_preserve_existing_rows_when_delivery_is_unavailable()
-> TestResult {
    let Ok(case) = std::env::var(STAFF_MAIL_CASE) else {
        return run_staff_mail_cases(
            "rbac::panel_tests::postgres_invitation_views_preserve_existing_rows_when_delivery_is_unavailable",
            &[
                ("invalid", "OTERYN_SMTP_TLS_MODE", "plain"),
                ("valid", "OTERYN_SMTP_TLS_MODE", "starttls"),
            ],
        );
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(3).await?;
    let actor = db.actor.account;
    insert_account(&db, actor, "active").await?;
    let (cookie, csrf) = browser(&db).await?;
    let invites = app(&db);
    let creator = Uuid::now_v7();
    insert_account(&db, creator, "active").await?;
    let creator_role: Uuid =
        sqlx::query_scalar("INSERT INTO roles (key) VALUES ('creator_fixture') RETURNING id")
            .fetch_one(&db.pool)
            .await?;
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission)
         VALUES ($1,'admin.access'),($1,'admin.staff_invites.create')",
    )
    .bind(creator_role)
    .execute(&db.pool)
    .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(creator)
        .bind(creator_role)
        .execute(&db.pool)
        .await?;
    let (_, creator_cookie) = crate::test_staff::proof_with_cookie(&db.pool, creator).await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,created_at,expires_at)
         SELECT $1,'older@example.test',id,'pl',$2,now()-interval '2 days',now()+interval '1 day'
         FROM roles WHERE key='support' RETURNING id",
    ).bind(actor).bind(vec![0u8; 32]).fetch_one(&db.pool).await?;
    let path = "/admin/roles/invitations";
    let valid = case == "valid";
    for lang in ["en", "pl"] {
        for (routes, browser_cookie, expect_link) in [
            (invites.clone(), cookie.as_str(), true),
            (app_for(&db, creator), &creator_cookie, valid),
        ] {
            let page = routes
                .oneshot(
                    Request::get("/admin")
                        .header("host", "staff.test")
                        .header("cookie", browser_cookie)
                        .header("accept-language", lang)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(page.status(), StatusCode::OK);
            let body = to_bytes(page.into_body(), 100_000).await?;
            assert_eq!(
                std::str::from_utf8(&body)?.contains(&format!("href=\"{path}\"")),
                expect_link
            );
        }
        let page = invites
            .clone()
            .oneshot(
                Request::get(path)
                    .header("host", "staff.test")
                    .header("cookie", &cookie)
                    .header("accept-language", lang)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let body = to_bytes(page.into_body(), 100_000).await?;
        let body = std::str::from_utf8(&body)?;
        assert!(body.contains("older@example.test"));
        assert!(body.contains(&format!("{path}/{id}/revoke")));
        assert_eq!(body.contains(&format!("action=\"{path}\"")), valid);
    }
    let response = invites
        .oneshot(
            Request::post(format!("{path}/{id}/revoke"))
                .header("host", "staff.test")
                .header("cookie", &cookie)
                .header("origin", "https://staff.test")
                .header("x-csrf-token", &csrf)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT revoked_at IS NOT NULL FROM staff_invitations WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?
    );
    db.close().await
}

#[tokio::test]
async fn panel_role_revocation_requires_grant_authority() -> TestResult {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open(5).await?;
    let actor = db.actor.account;
    let target = Uuid::now_v7();
    for account in [actor, target] {
        insert_account(&db, account, "active").await?;
    }
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='support'")
        .fetch_one(&db.pool)
        .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(target)
        .bind(role)
        .execute(&db.pool)
        .await?;
    let routes = app(&db);
    let (cookie, csrf, _) = role_page(&db, routes.clone(), actor).await?;
    let revoke = |target| {
        post_role(
            routes.clone(),
            &cookie,
            &csrf,
            format!("action=revoke&account={target}&role={role}&reason=role_assignment"),
        )
    };
    let permission = "admin.roles.grant";
    let admin_role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(&db.pool)
        .await?;
    sqlx::query("DELETE FROM role_permissions WHERE role_id=$1 AND permission=$2")
        .bind(admin_role)
        .bind(permission)
        .execute(&db.pool)
        .await?;
    assert_eq!(revoke(target).await?, StatusCode::FORBIDDEN);
    let (_, _, html) = role_page(&db, routes.clone(), actor).await?;
    assert!(!html.contains("value=\"revoke\""));
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,$2)")
        .bind(admin_role)
        .bind(permission)
        .execute(&db.pool)
        .await?;
    assert_eq!(revoke(Uuid::nil()).await?, StatusCode::BAD_REQUEST);
    assert_eq!(revoke(target).await?, StatusCode::SEE_OTHER);
    let assigned: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM account_roles WHERE account_id=$1 AND role_id=$2)",
    )
    .bind(target)
    .bind(role)
    .fetch_one(&db.pool)
    .await?;
    assert!(!assigned);
    db.close().await
}
