#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "../../../../test-support/clock.rs"]
mod test_clock;
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, header},
};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

#[derive(Clone)]
struct Staff(Uuid);
impl web::StaffSession for Staff {
    async fn resolve(&self, _: &BrowserSession) -> Option<web::StaffIdentity> {
        Some(web::StaffIdentity {
            account: self.0,
            mfa_satisfied: true,
        })
    }
}
impl AccountStateReader for Staff {
    // Synthetic session authority for this fixture; production denies missing proofs.
    async fn authenticated_in(
        &self,
        connection: &mut sqlx::PgConnection,
        context: oteryn_admin::rbac::CheckContext,
    ) -> std::result::Result<bool, oteryn_admin::rbac::AccountStateUnavailable> {
        if let Some(proof) = context.session_proof {
            oteryn_admin::rbac::durable_session_in(connection, context.account, proof).await
        } else {
            Ok(!context.require_staff_mfa || context.mfa_verified)
        }
    }

    async fn state(&self, _: Uuid) -> Result<rbac::AccountState, rbac::AccountStateUnavailable> {
        Ok(rbac::AccountState::Active)
    }
}
struct Grants(bool);
impl Permissions for Grants {
    async fn check(&self, _: CheckContext, _: Operation) -> Result<(), Error> {
        if self.0 { Ok(()) } else { Err(Error::Denied) }
    }
}
#[derive(Clone)]
struct Fixture {
    mode: u8,
    calls: Arc<AtomicUsize>,
}
impl Channel for Fixture {
    async fn read(
        &self,
        actor: Uuid,
        agent: &str,
        op: Operation,
        target: Option<&str>,
        request: Option<Uuid>,
    ) -> Result<AgentView, Error> {
        let now = SystemTime::now();
        Ok(AgentView {
            owner_epoch: 1,
            status: if self.mode == 7 {
                QueryStatus::Expired
            } else {
                QueryStatus::Succeeded
            },
            last_contact: if self.mode == 1 {
                now - Duration::from_secs(30)
            } else {
                now
            },
            current_owner: self.mode != 3,
            operations: if self.mode == 2 {
                vec![]
            } else {
                vec![(op, 1)]
            },
            result: Some(CachedResult {
                partial: false,
                owner_epoch: if self.mode == 6 { 2 } else { 1 },
                request_id: request.unwrap_or_else(Uuid::now_v7),
                actor: if self.mode == 4 {
                    Uuid::now_v7()
                } else {
                    actor
                },
                agent: agent.into(),
                operation: op,
                target: target.map(str::to_owned),
                observed_at: now - Duration::from_secs(if self.mode == 5 { 90 } else { 1 }),
                revision: "fixture-revision".into(),
                records: vec![Record {
                    name: RecordName::Text("<script>alert(1)</script>".into()),
                    fields: vec![Field {
                        label: FieldLabel::Health,
                        value: FieldValue::Text("fixture-healthy".into()),
                    }],
                }],
            }),
        })
    }
    async fn enqueue(
        &self,
        _: CheckContext,
        _: &BrowserSession,
        _: &str,
        _: Operation,
        _: Option<&str>,
    ) -> Result<Uuid, Error> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Uuid::now_v7())
    }
}
fn fixture(mode: u8) -> Fixture {
    Fixture {
        mode,
        calls: Arc::new(AtomicUsize::new(0)),
    }
}
fn app(pool: PgPool, actor: Uuid, fixture: Fixture, allowed: bool, enabled: bool) -> Router {
    router(
        Console {
            enabled,
            permissions: Grants(allowed),
            channel: fixture,
            pool,
        },
        web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Staff(actor),
        Staff(actor),
    )
}
async fn get(app: Router, path: &str) -> Response {
    app.oneshot(
        Request::get(path)
            .header("host", "staff.test")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
}
async fn body(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}
pub(super) struct Db {
    root: PgPool,
    pub(super) pool: PgPool,
    schema: String,
}
impl Db {
    pub(super) async fn new() -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("Skipping PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let root = PgPool::connect(&url).await.unwrap();
        let schema = format!("adm_p2d_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await
            .unwrap();
        let path = format!("SET search_path TO {schema},pg_catalog");
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |c, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(path)).execute(c).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        oteryn_db::migrate(&pool).await.unwrap();
        Some(Self { root, pool, schema })
    }
    async fn staff(&self) -> Uuid {
        let actor = Uuid::now_v7();
        let role: Uuid =
            sqlx::query_scalar("INSERT INTO roles(key) VALUES('console_fixture') RETURNING id")
                .fetch_one(&self.pool)
                .await
                .unwrap();
        sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.access')")
            .bind(role)
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
            .bind(actor)
            .bind(role)
            .execute(&self.pool)
            .await
            .unwrap();
        actor
    }
    pub(super) async fn close(self) {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema)
            .await
            .unwrap();
        self.root.close().await;
    }
}
#[test]
fn capabilities_connection_and_input_fail_closed() {
    let now = SystemTime::now();
    let mut view = AgentView {
        owner_epoch: 1,
        status: QueryStatus::Succeeded,
        last_contact: now,
        current_owner: true,
        operations: vec![(Operation::Overview, 1)],
        result: None,
    };
    assert!(connected(&view, Operation::Overview, now));
    for age in [30, 31] {
        view.last_contact = now - Duration::from_secs(age);
        assert!(!connected(&view, Operation::Overview, now));
    }
    view.last_contact = now + Duration::from_secs(1);
    assert!(!connected(&view, Operation::Overview, now));
    view.last_contact = now;
    view.operations.push((Operation::Overview, 2));
    assert!(!connected(&view, Operation::Overview, now));
    for agent in ["", "a/b", "a&x=y", "<script>", &"x".repeat(129)] {
        assert!(
            Selection {
                agent: Some(agent.into()),
                ..Selection::default()
            }
            .validate()
            .is_err()
        );
    }
    assert!(
        Selection {
            agent: Some("agent-1".into()),
            target: Some("world_1".into()),
            ..Selection::default()
        }
        .validate()
        .is_ok()
    );
    for op in [
        Operation::Overview,
        Operation::Worlds,
        Operation::World,
        Operation::Nodes,
        Operation::Node,
        Operation::Database,
        Operation::Migrations,
    ] {
        assert!(op.permission().starts_with("game."));
        for lang in ["pl", "en"] {
            assert!(!text(lang, op.title()).is_empty());
        }
    }
}
#[tokio::test]
async fn postgres_pages_permissions_unavailable_and_happy_render() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await else {
        return;
    };
    let actor = db.staff().await;
    let fixture = fixture(0);
    for path in ["dashboard", "worlds", "nodes", "database"] {
        let url = format!("/console/{path}?agent=agent-1&lang=en");
        let response = get(
            app(db.pool.clone(), actor, fixture.clone(), false, true),
            &url,
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = get(
            app(db.pool.clone(), actor, fixture.clone(), true, false),
            &url,
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        for lang in ["pl", "en"] {
            let response = get(
                app(db.pool.clone(), actor, fixture.clone(), true, true),
                &format!("/console/{path}?agent=agent-1&lang={lang}"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let html = body(response).await;
            std::fs::write(format!("/tmp/adm-p2d-{path}-{lang}.html"), &html).unwrap();
            assert!(html.contains("fixture-healthy"));
            assert!(html.contains("fixture-revision"));
            assert!(html.contains("&#60;script&#62;"));
            assert!(!html.contains("<script>"));
            assert!(html.contains("width=device-width"));
            assert!(!html.contains("<header"));
            assert!(html.contains(r##"<a class="op-skip" href="#main">"##));
            assert!(html.contains(r#"<main id="main" tabindex="-1""#));
            let positions = ["dashboard", "worlds", "nodes", "database"].map(|tab| {
                html.find(&format!(r#"href="/console/{tab}?lang={lang}""#))
                    .expect("granted console tab")
            });
            assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
            assert!(html.contains(r#"<label for="agent""#));
            // HTML pattern uses the Unicode Sets (v) regex flag, which requires
            // a literal hyphen in a character class to be escaped.
            assert_eq!(html.matches(r#"pattern="[A-Za-z0-9_.\-]+""#).count(), 2);
            assert!(html.contains(&format!(r#"lang="{lang}""#)));
        }
        for mode in 1..=7 {
            if mode == 5 {
                continue;
            }
            let response = get(
                app(
                    db.pool.clone(),
                    actor,
                    super::tests::fixture(mode),
                    true,
                    true,
                ),
                &url,
            )
            .await;
            let html = body(response).await;
            assert!(!html.contains("fixture-healthy"));
            assert!(html.contains(if mode == 7 {
                "Query expired"
            } else {
                "Unavailable"
            }));
        }
    }
    for path in ["worlds", "nodes"] {
        assert!(
            body(
                get(
                    app(db.pool.clone(), actor, fixture.clone(), true, true),
                    &format!("/console/{path}?agent=agent-1&target=world-1&lang=en")
                )
                .await
            )
            .await
            .contains("fixture-healthy")
        );
    }
    let stale = body(
        get(
            app(db.pool.clone(), actor, super::tests::fixture(5), true, true),
            "/console/worlds?agent=agent-1&lang=en",
        )
        .await,
    )
    .await;
    assert!(stale.contains("Stale cached data"));
    let missing = body(
        get(
            app(db.pool.clone(), actor, fixture.clone(), true, true),
            "/console/worlds?lang=en",
        )
        .await,
    )
    .await;
    assert!(missing.contains("Unavailable"));
    for path in [
        "/console/worlds?agent=bad%2Fid",
        "/console/worlds?lang=xx",
        "/console/dashboard?target=world-1",
        "/console/nodes?request=bad",
        "/console/database?unknown=1",
    ] {
        assert_eq!(
            get(
                app(db.pool.clone(), actor, fixture.clone(), true, true),
                path
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        fixture.calls.load(Ordering::SeqCst),
        0,
        "render must never enqueue or contact Game"
    );
    db.close().await;
}
#[tokio::test]
async fn postgres_query_csrf_permission_and_local_polling() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await else {
        return;
    };
    let actor = db.staff().await;
    let fixture = fixture(0);
    let application = app(db.pool.clone(), actor, fixture.clone(), true, true);
    let response = get(application.clone(), "/console/worlds?agent=agent-1&lang=en").await;
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = body(response).await;
    let csrf = html
        .split(r#"name="_csrf" value=""#)
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    for (allowed, token, operation, status) in [
        (true, "wrong", "world.list", StatusCode::FORBIDDEN),
        (false, csrf, "world.list", StatusCode::FORBIDDEN),
        (true, csrf, "node.list", StatusCode::BAD_REQUEST),
        (true, csrf, "world.list", StatusCode::SEE_OTHER),
    ] {
        let response = app(db.pool.clone(), actor, fixture.clone(), allowed, true)
            .oneshot(
                Request::post("/console/worlds?lang=en")
                    .header("host", "staff.test")
                    .header(header::ACCEPT_LANGUAGE, "pl")
                    .header("cookie", &cookie)
                    .header("origin", "https://staff.test")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "operation={operation}&agent=agent-1&lang=en&_csrf={token}"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()[header::CONTENT_LANGUAGE], "en");
        if status == StatusCode::SEE_OTHER {
            let location = response.headers()[header::LOCATION].to_str().unwrap();
            assert!(location.contains("request="));
            assert!(
                body(get(application.clone(), location).await)
                    .await
                    .contains("fixture-healthy")
            );
        } else {
            let message = if status == StatusCode::FORBIDDEN {
                "Access denied"
            } else {
                "Check the values in the form."
            };
            assert!(body(response).await.contains(message));
        }
    }
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    db.close().await;
}
#[tokio::test]
async fn postgres_platform_metrics_and_closed_permission_catalog() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Db::new().await else {
        return;
    };
    let instant = time::OffsetDateTime::from_unix_timestamp(1_790_035_199).unwrap();
    test_clock::install(&db.pool, instant).await.unwrap();
    // Defaults are bound when created; bind fixture timestamps to the test clock.
    sqlx::raw_sql("ALTER TABLE accounts ALTER COLUMN created_at SET DEFAULT now(); ALTER TABLE security_events ALTER COLUMN created_at SET DEFAULT now(); ALTER TABLE payment_events ALTER COLUMN created_at SET DEFAULT now();")
        .execute(&db.pool).await.unwrap();
    let actor = db.staff().await;
    let auth = PgPermissions {
        pool: db.pool.clone(),
        accounts: Staff(actor),
    };
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    for op in [
        Operation::Overview,
        Operation::Worlds,
        Operation::Nodes,
        Operation::Database,
    ] {
        assert!(matches!(auth.check(context, op).await, Err(Error::Denied)));
    }
    let account:Uuid=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale) VALUES('fixture@example.invalid','fixture','en') RETURNING id").fetch_one(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO security_events(account_id,kind) VALUES($1,'login_succeeded'),($1,'all_sessions_revoked')").bind(account).execute(&db.pool).await.unwrap();
    let intent = Uuid::now_v7();
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state,created_at) VALUES($1,$2,'fixture','receipt',12345,'PLN','succeeded',now()-interval '2 days')").bind(intent).bind(account).execute(&db.pool).await.unwrap();
    for _ in 0..2 {
        sqlx::query("INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state) VALUES($1,'fixture',$2,$3,'succeeded')").bind(Uuid::now_v7()).bind(Uuid::now_v7().to_string()).bind(intent).execute(&db.pool).await.unwrap();
    }
    let section = dashboard::section(&db.pool, "en").await;
    assert_eq!(section.source, "Platform");
    assert_eq!(section.state, "Fresh");
    let fields = &section.records[0].fields;
    assert!(fields.contains(&("Registrations".into(), "1".into())));
    assert!(fields.contains(&("Successful logins".into(), "1".into())));
    assert!(fields.contains(&("Revenue (minor units) (PLN)".into(), "12345".into())));
    sqlx::query("INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state,created_at) VALUES($1,'fixture',$2,$3,'succeeded',now()-interval '2 days')").bind(Uuid::now_v7()).bind(Uuid::now_v7().to_string()).bind(intent).execute(&db.pool).await.unwrap();
    let section = dashboard::section(&db.pool, "en").await;
    assert!(section.records[0].fields.contains(&(
        "Revenue (minor units)".into(),
        "No successful payments today".into()
    )));
    // Crossing midnight must remove yesterday's registrations and logins.
    test_clock::set(&db.pool, instant + time::Duration::seconds(1))
        .await
        .unwrap();
    let section = dashboard::section(&db.pool, "en").await;
    let fields = &section.records[0].fields;
    assert!(fields.contains(&("Registrations".into(), "0".into())));
    assert!(fields.contains(&("Successful logins".into(), "0".into())));
    db.close().await;
}

#[tokio::test]
async fn postgres_binding_alerts_require_the_dedicated_permission() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::new().await.expect("PORTAL_TEST_DATABASE_URL required");
    let actor = db.staff().await;
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'alerts@example.invalid','fixture','active','en',now())")
        .bind(actor).execute(&db.pool).await.unwrap();
    let alarm:Uuid=sqlx::query_scalar("INSERT INTO audit_log(actor,action,target,before,after,request_id) VALUES(NULL,'ops.playerdata_binding_conflict','binding-fingerprint','null',$1,$2) RETURNING id")
        .bind(serde_json::json!({"authority":"oteryn:journal:primary","family":"BANK","record_id":"019a0000-0000-7000-8000-000000000008"})).bind(Uuid::now_v7()).fetch_one(&db.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO character_commands
         (id, issuer_decision_id, request_key, command, account_id, binding_json, intent_json, state, receipt_json)
         VALUES
           (uuidv7(), uuidv7(), 'fixture:pending', 'CreateCharacter', $1, '{}', $2, 'PENDING', NULL),
           (uuidv7(), uuidv7(), 'fixture:committed', 'CreateCharacter', $1, '{}', '{}', 'TERMINAL', $3),
           (uuidv7(), uuidv7(), 'fixture:rejected', 'CreateCharacter', $1, '{}', '{}', 'TERMINAL', $4)",
    )
    .bind(actor)
    .bind(r#"{"expires_at_source":"1"}"#)
    .bind(r#"{"outcome":"COMMITTED"}"#)
    .bind(r#"{"outcome":"REJECTED"}"#)
    .execute(&db.pool)
    .await
    .unwrap();
    let read = |overview| {
        get(
            app(db.pool.clone(), actor, fixture(3), overview, true),
            "/console/dashboard?lang=en",
        )
    };
    let response = read(true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let denied = body(response).await;
    assert!(!denied.contains("IMMUTABLE_BINDING"));
    assert!(!denied.contains(&alarm.to_string()));
    assert!(!denied.contains("binding-fingerprint"));
    assert!(!denied.contains("second-binding"));

    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_admin' AND built_in")
        .bind(actor).execute(&db.pool).await.unwrap();
    let page = body(read(true).await).await;
    let _ = body(read(true).await).await;
    for target in ["dashboard.binding_alerts", "dashboard.character_creation"] {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='console.viewed' AND target=$2",
        ).bind(actor).bind(target).fetch_one(&db.pool).await.unwrap();
        assert_eq!(count, 2);
    }
    assert!(page.contains("IMMUTABLE_BINDING"));
    assert!(page.contains(&alarm.to_string()));
    assert!(page.contains("binding-fingerprint"));
    for label in [
        "Requests awaiting a receipt",
        "Awaiting a receipt after intent expiry",
        "Committed receipts in the last 24 hours",
        "Rejected receipts in the last 24 hours",
    ] {
        assert!(page.contains(&format!("<dt>{label}</dt><dd>1</dd>")));
    }

    let denied = get(
        app(db.pool.clone(), actor, fixture(3), false, true),
        "/console/dashboard?lang=pl",
    )
    .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let denied = body(denied).await;
    assert!(!denied.contains(&alarm.to_string()));
    assert!(!denied.contains("Requests awaiting a receipt"));
    db.close().await;
}

#[tokio::test]
async fn game_freshness_uses_observed_time_and_marks_partial_or_unavailable() {
    let actor = Uuid::now_v7();
    let operation = Operation::Database;
    let selection = Selection {
        agent: Some("agent-a".into()),
        ..Selection::default()
    };
    let Ok(mut view) = fixture(0)
        .read(actor, "agent-a", operation, None, None)
        .await
    else {
        panic!("fixture should return a view");
    };
    let Some(result) = view.result.as_mut() else {
        panic!("fixture should return a result");
    };
    result.partial = true;
    let now = view.last_contact;
    result.observed_at = now - Duration::from_secs(2);
    let partial = game_section("en", actor, &selection, operation, Some(view.clone()), now);
    assert_eq!(partial.state, "Partial");
    assert_eq!(partial.freshness, locale::seconds_ago("en", 2));
    assert!(partial.observed_at.is_some());
    assert_eq!(partial.records.len(), 1);

    view.result = None;
    let missing = game_section("en", actor, &selection, operation, Some(view), now);
    assert_eq!(missing.state, "Unavailable");
    assert_eq!(missing.freshness, "Unavailable");
    assert!(missing.observed_at.is_none());
    assert!(missing.records.is_empty());
}

#[tokio::test]
async fn postgres_topology_views_append_audit_before_disclosure() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Db::new().await.expect("PostgreSQL required");
    let actor = db.staff().await;
    let router = app(db.pool.clone(), actor, fixture(0), true, true);
    for path in [
        "/console/worlds?agent=agent-a&lang=en",
        "/console/worlds?agent=agent-a&lang=en",
        "/console/nodes?agent=agent-a&target=node-a&lang=en",
    ] {
        let response = get(router.clone(), path).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(body(response).await.contains("fixture-healthy"));
    }
    let viewed: Vec<String> = sqlx::query_scalar(
        "SELECT target FROM audit_log WHERE actor=$1 AND action='console.topology.viewed' ORDER BY target",
    )
    .bind(actor)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(viewed, ["node.get", "world.list", "world.list"]);

    sqlx::query(
        "ALTER TABLE audit_log ADD CONSTRAINT test_refuse_topology_view
         CHECK (action <> 'console.topology.viewed') NOT VALID",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let response = get(router, "/console/worlds?agent=agent-a&lang=en").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!body(response).await.contains("fixture-healthy"));
    db.close().await;
}

struct LimitedReportGrant(Permission);

impl Permissions for LimitedReportGrant {
    async fn navigation(&self, _: CheckContext) -> Result<(), Error> {
        Ok(())
    }

    async fn check(&self, _: CheckContext, _: Operation) -> Result<(), Error> {
        Err(Error::Denied)
    }

    async fn check_report(&self, _: CheckContext, permission: Permission) -> Result<(), Error> {
        if self.0 == permission {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }
}

#[tokio::test]
async fn adm3_limited_staff_landing_preserves_adm2_reports() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused@localhost/unused")
        .unwrap();
    let actor = CheckContext {
        account: Uuid::now_v7(),
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    for (grant, location) in [
        (
            Permission::GameAnalyticsRead,
            "/console/reports/gold_supply?lang=pl",
        ),
        (Permission::GameOpsLogsRead, "/console/reports/logs?lang=pl"),
    ] {
        let app = routes(Console {
            enabled: true,
            permissions: LimitedReportGrant(grant),
            channel: fixture(0),
            pool: pool.clone(),
        })
        .layer(Extension(actor));
        let response = get(app, "/console?lang=pl").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], location);
    }
}

#[tokio::test]
async fn adm3_world_daily_navigation_is_shared_and_permission_gated() {
    let actor = CheckContext {
        account: Uuid::now_v7(),
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    let path = "/console/worlds/daily?lang=en";
    let allowed = navigation(&Grants(true), actor, "en").await;
    assert_eq!(allowed.iter().filter(|link| link.url == path).count(), 1);
    let denied = navigation(&Grants(false), actor, "en").await;
    assert!(!denied.iter().any(|link| link.url == path));
}
