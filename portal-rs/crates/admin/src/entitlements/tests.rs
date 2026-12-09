use super::{PERMISSION, http};
use crate::web::{self, PanelConfig, PortalIdentity, StaffIdentity, StaffSession};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use oteryn_store::entitlement_config::EntitlementLedgerFlags;
use oteryn_web::session::BrowserSession;
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone)]
struct Staff(StaffIdentity);

impl StaffSession for Staff {
    async fn resolve(&self, _: &BrowserSession) -> Option<StaffIdentity> {
        Some(self.0)
    }
}

struct Fixture {
    root: PgPool,
    pool: PgPool,
    schema: String,
    actor: Uuid,
    account: Uuid,
}

impl Fixture {
    async fn open() -> TestResult<Self> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")
            .map_err(|_| "PORTAL_TEST_DATABASE_URL is required for inspector tests")?;
        let root = PgPool::connect(&url).await?;
        let schema = format!("st2_{}", Uuid::now_v7().simple());
        oteryn_db::test_support::create_fixture_schema(&root, &schema).await?;
        let search_path = format!("SET search_path TO {schema}");
        let pool = PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let query = search_path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(query))
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;

        let actor = Uuid::now_v7();
        let account = Uuid::now_v7();
        for id in [actor, account] {
            sqlx::query(
                "INSERT INTO accounts (id,email,password_hash,status,locale,email_verified_at)
                 VALUES ($1,$2,'fixture','active','en',now())",
            )
            .bind(id)
            .bind(format!("{id}@example.test"))
            .execute(&pool)
            .await?;
        }
        sqlx::query(
            "INSERT INTO account_roles (account_id,role_id)
             SELECT $1,id FROM roles WHERE built_in AND key='platform_admin'",
        )
        .bind(actor)
        .execute(&pool)
        .await?;
        Ok(Self {
            root,
            pool,
            schema,
            actor,
            account,
        })
    }

    fn app(&self, value: &'static str, mfa_satisfied: bool) -> Router {
        let flags = EntitlementLedgerFlags::from_lookup(|key| {
            (key == "PRODUCTS_ENTITLEMENTS_GENERIC_LEDGER_ENABLED").then(|| value.to_owned())
        });
        let routes = http::routes(self.pool.clone(), flags);
        if !routes.has_routes() {
            return routes;
        }
        web::guarded(
            routes,
            self.pool.clone(),
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Staff(StaffIdentity {
                account: self.actor,
                mfa_satisfied,
            }),
            PortalIdentity::configured(self.pool.clone()),
            PERMISSION,
        )
    }

    async fn audit_rows(&self) -> TestResult<Vec<(Uuid, String, Value, Uuid)>> {
        Ok(sqlx::query_as(
            "SELECT actor,target,after,request_id FROM audit_log
             WHERE action='entitlements.inspected' ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    async fn seed_rights(&self, owner: Uuid, product: &str, count: i32) -> TestResult {
        let mut tx = self.pool.begin().await?;
        let schema: String = sqlx::query_scalar("SELECT 'entitlement_' || md5(current_schema())")
            .fetch_one(&mut *tx)
            .await?;
        let sql =
            |statement: &str| AssertSqlSafe(statement.replace("ledger.", &format!("{schema}.")));
        sqlx::query(sql(
            "WITH artifact AS (
                 INSERT INTO ledger.policy_artifacts
                 VALUES (uuidv7(),1,sha256('inspector fixture'::bytea),'inspector fixture'::bytea)
                 RETURNING *
             )
             INSERT INTO ledger.product_versions
                 (product_id,product_version,entitlement_type,profile,scope,allow_open_end,
                  allow_hold,release_rejected,post_delivery,artifact_id,artifact_revision,artifact_digest)
             SELECT $1,1,'service','D','account',true,false,false,'deny_future_use',
                    artifact_id,artifact_revision,digest FROM artifact",
        ))
        .bind(product)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sql("INSERT INTO ledger.activation VALUES ($1,1)"))
            .bind(product)
            .execute(&mut *tx)
            .await?;
        sqlx::query(sql(
            "INSERT INTO ledger.rights (product_id,product_version,profile,scope,allow_open_end,account_id)
             SELECT $1,1,'D','account',true,$2 FROM generate_series(1,$3)",
        ))
        .bind(product)
        .bind(owner)
        .bind(count)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sql("INSERT INTO ledger.events
                 (entitlement_id,revision,operation_id,request_bytes,request_digest,
                  event_kind,state,effective_from,cause_kind,cause_id,decision_at)
             SELECT entitlement_id,1,uuidv7(),'grant',sha256('grant'),'grant_active','active',
                    date_trunc('second',now()),'admin_grant',uuidv7(),now()
             FROM ledger.rights WHERE product_id=$1"))
        .bind(product)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sql(
            "INSERT INTO ledger.source_events
                 (source_kind,source_record_id,source_unit,entitlement_id,revision,product_id,product_version)
             SELECT e.cause_kind,e.cause_id,0,r.entitlement_id,e.revision,r.product_id,r.product_version
             FROM ledger.rights r JOIN ledger.events e USING (entitlement_id) WHERE r.product_id=$1",
        ))
        .bind(product)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema).await?;
        self.root.close().await;
        Ok(())
    }
}

async fn request(app: Router, method: Method, query: &str) -> TestResult<(StatusCode, String)> {
    let response = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(format!("{}{query}", http::PATH))
                .header(header::HOST, "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    let status = response.status();
    if status == StatusCode::OK {
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .ok_or("missing cache policy")?,
            "no-store"
        );
    }
    let html = String::from_utf8(to_bytes(response.into_body(), 200_000).await?.to_vec())?;
    Ok((status, html))
}

#[tokio::test]
async fn permitted_mfa_reads_both_projections_and_audits_each_page() -> TestResult {
    let db = Fixture::open().await?;
    db.seed_rights(db.account, "oteryn.inspected_test", 51)
        .await?;
    db.seed_rights(db.actor, "oteryn.unrelated_test", 1).await?;
    let app = db.app("true", true);
    let (status, html) = request(app.clone(), Method::GET, "?lang=en").await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Look up account"));
    assert!(db.audit_rows().await?.is_empty());

    let query = format!("?account={}&lang=en", db.account);
    let (status, html) = request(app.clone(), Method::GET, &query).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Current ledger state"));
    assert!(html.contains("Entitlement history"));
    assert_eq!(html.matches("oteryn.inspected_test").count(), 100);
    assert_eq!(html.matches("grant_active").count(), 50);
    assert!(!html.contains("oteryn.unrelated_test"));
    assert!(html.contains("offset=50"));
    assert_eq!(db.audit_rows().await?.len(), 1);

    let query = format!("?account={}&offset=50&lang=pl", db.account);
    let (status, html) = request(app, Method::GET, &query).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Bieżący stan w rejestrze"));
    assert!(html.contains("Historia uprawnień"));
    assert_eq!(html.matches("oteryn.inspected_test").count(), 2);
    assert!(html.contains("offset=0"));
    assert!(!html.contains("offset=100"));
    let rows = db.audit_rows().await?;
    assert_eq!(rows.len(), 2);
    for ((actor, target, after, request_id), offset) in rows.iter().zip([0, 50]) {
        assert_eq!(*actor, db.actor);
        assert_eq!(*target, db.account.to_string());
        assert_eq!(*after, serde_json::json!({"found": true, "offset": offset}));
        assert!(!request_id.is_nil());
    }
    assert_ne!(rows[0].3, rows[1].3);
    db.close().await
}

#[tokio::test]
async fn missing_exact_permission_returns_403() -> TestResult {
    let db = Fixture::open().await?;
    sqlx::query("DELETE FROM role_permissions WHERE permission=$1")
        .bind(PERMISSION.as_str())
        .execute(&db.pool)
        .await?;
    let query = format!("?account={}", db.account);
    assert_eq!(
        request(db.app("true", true), Method::GET, &query).await?.0,
        StatusCode::FORBIDDEN
    );
    assert!(db.audit_rows().await?.is_empty());
    db.close().await
}

#[tokio::test]
async fn missing_mfa_returns_403() -> TestResult {
    let db = Fixture::open().await?;
    let query = format!("?account={}&lang=en", db.account);
    assert_eq!(
        request(db.app("true", false), Method::GET, &query).await?.0,
        StatusCode::FORBIDDEN
    );
    assert!(db.audit_rows().await?.is_empty());
    db.close().await
}

#[tokio::test]
async fn flag_off_returns_404_before_staff_guard() -> TestResult {
    let db = Fixture::open().await?;
    let query = format!("?account={}", db.account);
    assert_eq!(
        request(db.app("false", false), Method::GET, &query)
            .await?
            .0,
        StatusCode::NOT_FOUND
    );
    assert!(db.audit_rows().await?.is_empty());
    db.close().await
}

#[tokio::test]
async fn unknown_account_is_distinct_from_an_empty_account() -> TestResult {
    let db = Fixture::open().await?;
    let unknown = Uuid::now_v7();
    let app = db.app("true", true);
    let (status, html) = request(
        app.clone(),
        Method::GET,
        &format!("?account={unknown}&lang=pl"),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(html.contains("Nie znaleziono konta."));
    let (status, html) = request(
        app,
        Method::GET,
        &format!("?account={}&lang=en", db.account),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("No rights on this page."));
    let rows = db.audit_rows().await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1, unknown.to_string());
    assert_eq!(rows[0].2, serde_json::json!({"found": false, "offset": 0}));
    assert_eq!(rows[1].2, serde_json::json!({"found": true, "offset": 0}));
    db.close().await
}

#[tokio::test]
async fn bad_input_returns_400_without_lookup() -> TestResult {
    let db = Fixture::open().await?;
    let app = db.app("true", true);
    for query in [
        "?account=invalid&lang=en".into(),
        "?account=00000000-0000-0000-0000-000000000000&lang=en".into(),
        "?offset=50".into(),
        format!("?account={}&offset=1", db.account),
        format!("?account={}&account={}", db.account, db.actor),
        format!("?account={}", "a".repeat(257)),
    ] {
        assert_eq!(
            request(app.clone(), Method::GET, &query).await?.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert!(db.audit_rows().await?.is_empty());
    db.close().await
}

#[tokio::test]
async fn failed_audit_refuses_to_release_results() -> TestResult {
    let db = Fixture::open().await?;
    db.seed_rights(db.account, "oteryn.inspected_test", 1)
        .await?;
    sqlx::query("ALTER TABLE audit_log ADD CHECK (action <> 'entitlements.inspected')")
        .execute(&db.pool)
        .await?;
    let (status, html) = request(
        db.app("true", true),
        Method::GET,
        &format!("?account={}", db.account),
    )
    .await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!html.contains("oteryn.inspected_test"));
    assert!(db.audit_rows().await?.is_empty());
    db.close().await
}

#[tokio::test]
async fn post_is_not_a_lookup_route() -> TestResult {
    let db = Fixture::open().await?;
    let flags = EntitlementLedgerFlags::from_lookup(|_| Some("true".into()));
    let routes = http::routes(db.pool.clone(), flags);
    assert_eq!(
        request(routes, Method::POST, "").await?.0,
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        request(db.app("true", true), Method::POST, "").await?.0,
        StatusCode::FORBIDDEN
    );
    assert!(db.audit_rows().await?.is_empty());
    db.close().await
}
