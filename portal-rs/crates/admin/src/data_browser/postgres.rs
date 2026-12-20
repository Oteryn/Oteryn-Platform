use super::*;
use crate::web::{self, PanelConfig, PortalIdentity, StaffIdentity, StaffSession};
use axum::{
    Extension,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::Request,
};
use oteryn_web::{ratelimit::RateLimiter, session::BrowserSession};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use std::net::SocketAddr;
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone)]
struct Staff(Uuid, PgPool);

impl StaffSession for Staff {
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

struct Fixture {
    root: PgPool,
    pool: PgPool,
    name: String,
    actor: Uuid,
    password: String,
}

impl Fixture {
    async fn open() -> TestResult<Self> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let root = PgPool::connect(&url).await?;
        let name = format!("browser_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {name}")))
            .execute(&root)
            .await?;
        let search_path = name.clone();
        let pool = PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(search_path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        let password = Uuid::now_v7().to_string();
        let password_hash = oteryn_identity::password::hash(&password)?;
        let actor: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,email_verified_at,password_hash,status,locale)
             VALUES ('browser@example.test',now(),$1,'active','en') RETURNING id",
        )
        .bind(password_hash)
        .fetch_one(&pool)
        .await?;
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
            .bind(actor).execute(&pool).await?;
        sqlx::query(AssertSqlSafe(format!(
            "CREATE TABLE public.{name} (
                id int, shard text, note text, quantity int DEFAULT 7, api_token text DEFAULT 'masked-fixture',
                PRIMARY KEY (id, shard)
             )"
        ))).execute(&root).await?;
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO public.{name}(id,shard,note) VALUES (1,'north','before')"
        )))
        .execute(&root)
        .await?;
        Ok(Self {
            root,
            pool,
            name,
            actor,
            password,
        })
    }

    fn app(&self, mode: Mode) -> Router {
        let identity = PortalIdentity::configured(self.pool.clone());
        let auth = Arc::new(Authorizer::new(self.pool.clone(), identity.clone()));
        web::guarded(
            routes(mode, self.pool.clone(), auth)
                .route("/bootstrap", get(|| async { StatusCode::OK })),
            self.pool.clone(),
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Staff(self.actor, self.pool.clone()),
            identity,
            Permission::Access,
        )
        .layer(Extension(ConnectInfo(SocketAddr::from((
            [127, 0, 0, 1],
            12345,
        )))))
        .layer(Extension(RateLimiter::new(self.pool.clone())))
    }

    async fn close(self) -> TestResult {
        self.pool.close().await;
        sqlx::query(AssertSqlSafe(format!("DROP TABLE public.{}", self.name)))
            .execute(&self.root)
            .await?;
        sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {} CASCADE", self.name)))
            .execute(&self.root)
            .await?;
        Ok(())
    }
}

struct Browser {
    routes: Router,
    cookie: String,
    csrf: String,
}

impl Browser {
    async fn open(routes: Router, row: &str) -> TestResult<Self> {
        let initial = routes
            .clone()
            .oneshot(
                Request::get(row)
                    .header("host", "staff.test")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(initial.status(), StatusCode::OK);
        let cookie = initial
            .headers()
            .get("set-cookie")
            .ok_or("missing session cookie")?
            .to_str()?
            .split(';')
            .next()
            .ok_or("invalid session cookie")?
            .to_owned();
        let html = html(initial).await?;
        let csrf = hidden(&html, "_csrf")?.to_owned();
        assert!(html.contains("•••"));
        assert!(html.contains("name=\"value.note\""));
        assert!(!html.contains("name=\"value.api_token\""));
        assert!(!html.contains("masked-fixture"));
        Ok(Self {
            routes,
            cookie,
            csrf,
        })
    }

    async fn get(&self, path: &str) -> TestResult<Response> {
        Ok(self
            .routes
            .clone()
            .oneshot(
                Request::get(path)
                    .header("host", "staff.test")
                    .header("cookie", &self.cookie)
                    .body(Body::empty())?,
            )
            .await?)
    }

    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> TestResult<Response> {
        let body = serde_urlencoded::to_string(fields)?;
        Ok(self
            .routes
            .clone()
            .oneshot(
                Request::post(path)
                    .header("host", "staff.test")
                    .header("cookie", &self.cookie)
                    .header("x-csrf-token", &self.csrf)
                    .header("origin", "https://staff.test")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
            .await?)
    }
}

async fn html(response: Response) -> TestResult<String> {
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 100_000).await?.to_vec(),
    )?)
}

fn hidden<'a>(html: &'a str, name: &str) -> TestResult<&'a str> {
    html.split(&format!("name=\"{name}\" value=\""))
        .nth(1)
        .and_then(|field| field.split('"').next())
        .ok_or_else(|| format!("missing {name}").into())
}

#[tokio::test]
async fn browser_enforces_flag_permissions_masking_concurrency_and_audit() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Fixture::open().await?;
    let result = exercise(&db).await;
    db.close().await?;
    result
}

async fn exercise(db: &Fixture) -> TestResult {
    let table = format!("/admin/data/{}", db.name);
    let row = format!("{table}/row?lang=en&pk.id=1&pk.shard=north");
    let mut browser = Browser::open(db.app(Mode::Write), &row).await?;
    let initial = html(browser.get(&row).await?).await?;
    assert!(initial.contains("name=\"totp\""));
    let response = browser
        .post(PATH, &[("current_password", &db.password)])
        .await?;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let version = hidden(&initial, "version")?;
    let edit = [
        ("action", "edit"),
        ("version", version),
        ("reason", "testing"),
        ("value.note", "after"),
    ];
    assert_eq!(
        browser.post(&row, &edit).await?.status(),
        StatusCode::FORBIDDEN
    );

    sqlx::query(
        "UPDATE web_sessions SET sudo_until=now()+interval '10 minutes' WHERE account_id=$1",
    )
    .bind(db.actor)
    .execute(&db.pool)
    .await?;
    browser.routes = db.app(Mode::Off);
    assert_eq!(browser.get(PATH).await?.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        browser.post(&row, &edit).await?.status(),
        StatusCode::NOT_FOUND
    );
    browser.routes = db.app(Mode::Read);
    assert_eq!(browser.get(&row).await?.status(), StatusCode::OK);
    assert_eq!(
        browser.post(&row, &edit).await?.status(),
        StatusCode::FORBIDDEN
    );

    browser.routes = db.app(Mode::Write);
    sqlx::query("DELETE FROM role_permissions WHERE permission='admin.data.manage'")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        browser.post(&row, &edit).await?.status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO role_permissions(role_id,permission) SELECT id,'admin.data.manage' FROM roles WHERE key='platform_admin'")
        .execute(&db.pool).await?;

    assert_eq!(
        browser.get("/admin/data/missing_fixture").await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        browser
            .get(&format!("{table}?sort=unknown"))
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        browser
            .get(&format!("{table}?sort=api_token"))
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let listing = html(browser.get(&table).await?).await?;
    assert!(listing.contains("•••"));
    assert!(!listing.contains("masked-fixture"));
    let mut forged = edit.to_vec();
    forged.push(("value.api_token", "forged"));
    assert_eq!(
        browser.post(&row, &forged).await?.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let mut invalid = edit.to_vec();
    invalid.push(("value.quantity", "invalid integer"));
    let response = browser.post(&row, &invalid).await?;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(html(response).await?.contains("invalid input syntax"));

    assert_eq!(
        browser.post(&row, &edit).await?.status(),
        StatusCode::SEE_OTHER
    );
    let stale = browser.post(&row, &edit).await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert!(html(stale).await?.contains("The row changed"));
    let rows: Vec<(Uuid, serde_json::Value, serde_json::Value)> = sqlx::query_as(
        "SELECT actor,before,after FROM audit_log WHERE action='data.row.updated' AND target=$1",
    )
    .bind(&db.name)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(rows.len(), 1);
    let (actor, before, after) = &rows[0];
    assert_eq!(*actor, db.actor);
    assert_eq!(before["columns"], serde_json::json!({"note":"before"}));
    assert_eq!(after["columns"], serde_json::json!({"note":"after"}));
    assert_eq!(after["pk"], serde_json::json!({"id":"1","shard":"north"}));
    assert_eq!(after["reason"], "testing");
    assert!(!after.to_string().contains("api_token"));
    let stored: (String, String) = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT note,api_token FROM public.{} WHERE id=1 AND shard='north'",
        db.name
    )))
    .fetch_one(&db.root)
    .await?;
    assert_eq!(stored, ("after".into(), "masked-fixture".into()));

    let insert = format!("{table}/insert?lang=en");
    let response = browser
        .post(
            &insert,
            &[
                ("value.id", "2"),
                ("value.shard", "south"),
                ("value.note", "inserted"),
                ("value.quantity", ""),
                ("reason", "test defaults"),
            ],
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let inserted = format!("{table}/row?lang=en&pk.id=2&pk.shard=south");
    let inserted_html = html(browser.get(&inserted).await?).await?;
    let version = hidden(&inserted_html, "version")?;
    let mut delete = [
        ("action", "delete"),
        ("version", version),
        ("reason", "cleanup"),
        ("confirm-table", "wrong"),
    ];
    assert_eq!(
        browser.post(&inserted, &delete).await?.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    delete[3].1 = &db.name;
    assert_eq!(
        browser.post(&inserted, &delete).await?.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        browser.get(&inserted).await?.status(),
        StatusCode::NOT_FOUND
    );
    let events: Vec<(String, serde_json::Value)> = sqlx::query_as(
        "SELECT action, CASE WHEN action='data.row.inserted' THEN after ELSE before END
         FROM audit_log WHERE target=$1 AND action IN ('data.row.inserted', 'data.row.deleted')
         ORDER BY action",
    )
    .bind(&db.name)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(events.len(), 2);
    for (_, event) in events {
        assert_eq!(event["columns"]["quantity"], "7");
        assert!(!event.to_string().contains("api_token"));
    }
    Ok(())
}
