#![allow(clippy::unwrap_used)]
use super::super::access::{AccessSnapshot, AgentStatus, Flags, PendingBackend, Policy};
use super::*;
use askama::Template;
use sqlx::postgres::PgPoolOptions;

#[test]
fn audit_template_escapes_before_and_after_cells() -> Result<(), askama::Error> {
    use super::super::{
        access::SectionLine,
        audit::{Change, DiffLabels},
    };

    let mut page = Page::new("en", "audit");
    page.audit_diff = Some(DiffLabels {
        field: "Field".into(),
        before: "Before".into(),
        after: "After".into(),
    });
    page.section_with_query(
        "platform-source",
        Some(vec![SectionLine {
            identifier: None,
            text: "Fixture".into(),
            changes: vec![Change {
                field: "Example".into(),
                before: "<b>before</b>".into(),
                after: "<i>after & more</i>".into(),
            }],
        }]),
        None,
        None,
    );
    let html = page.render()?;
    assert!(html.contains("<td>&#60;b&#62;before&#60;/b&#62;</td>"));
    assert!(html.contains("<td>&#60;i&#62;after &#38; more&#60;/i&#62;</td>"));
    assert!(!html.contains("<td><b>"));
    assert!(!html.contains("<td><i>"));
    Ok(())
}

#[derive(Clone)]
struct Fake {
    allowed: bool,
    advertised: bool,
    snapshot: Option<Snapshot>,
}
impl Backend for Fake {
    fn approval_review(&self) -> bool {
        true
    }

    async fn permitted(&self, _: CheckContext, _: &'static str) -> bool {
        self.allowed
    }
    async fn advertised(&self, _: &str) -> bool {
        self.advertised
    }
    async fn players(
        &self,
        _: CheckContext,
        _: &Input,
        operation: &'static str,
    ) -> Result<Option<Snapshot>, Error> {
        assert!(
            self.allowed && self.advertised,
            "unavailable reads must never reach the backend"
        );
        Ok(self.snapshot.clone().map(|mut s| {
            let offset = match operation {
                "player.inventory.get" => 1,
                "sanction.list" => 2,
                _ => 0,
            };
            s.request_id = Uuid::from_u128(s.request_id.as_u128() + offset);
            s
        }))
    }
    async fn ledger(
        &self,
        actor: CheckContext,
        _: &super::super::audit::Filter,
    ) -> Result<Option<super::super::audit::LedgerSnapshot>, Error> {
        Ok(self
            .snapshot
            .as_ref()
            .map(|snapshot| super::super::audit::LedgerSnapshot {
                query_id: snapshot.request_id,
                observed_at: snapshot.observed_at.clone(),
                partial: false,
                next_cursor: None,
                rows: vec![super::super::audit::LedgerRow {
                    request_id: snapshot.request_id,
                    ledger_id: "test-ledger".into(),
                    admin: actor.account.to_string(),
                    operation: "player.character.get".into(),
                    target: super::super::audit::LedgerTarget {
                        character: Some("c-1".into()),
                        ..Default::default()
                    },
                    status: "succeeded".into(),
                    observed_at: snapshot.observed_at.clone(),
                }],
            }))
    }
    async fn access(&self) -> Result<AccessSnapshot, Error> {
        Ok(AccessSnapshot {
            signers: None,
            agents: Some(vec![AgentStatus {
                agent_id: "test-agent".into(),
                result_authority: true,
                lost: false,
                operations: vec![],
                observed_at: "2026-11-05T19:00:00Z".into(),
            }]),
        })
    }
    async fn policy(
        &self,
        _: CheckContext,
    ) -> Result<Option<super::super::access::PolicySnapshot>, Error> {
        Ok(self
            .advertised
            .then(|| super::super::access::PolicySnapshot {
                observed_at: "2026-11-05T19:00:00Z".into(),
                rows: vec![Policy {
                    operation: "world.retire".into(),
                    minimum_risk: "R4".into(),
                    permission: "game.world.admin".into(),
                }],
            }))
    }
    async fn approvals(
        &self,
        actor: CheckContext,
    ) -> Result<Option<Vec<super::super::approvals::Pending>>, Error> {
        Ok(self.advertised.then(|| {
            vec![super::super::approvals::Pending {
                request_id: Uuid::now_v7(),
                requester: actor.account,
                operation: "world.retire".into(),
                target: "test-world".into(),
                expires_at: "2026-11-05T20:00:00Z".into(),
                preview_digest: "test-digest".into(),
                effects: Some(vec!["safe preview".into()]),
            }]
        }))
    }
}
fn actor() -> CheckContext {
    CheckContext {
        account: Uuid::now_v7(),
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    }
}
fn lazy() -> sqlx::PgPool {
    PgPoolOptions::new()
        .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
        .unwrap()
}
fn fake(allowed: bool, advertised: bool) -> Fake {
    Fake {
        allowed,
        advertised,
        snapshot: None,
    }
}
#[tokio::test]
async fn permission_and_disabled_flag_deny_without_storage() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let state = Console {
        pool: lazy(),
        flags: Flags { console: true },
        backend: fake(false, true),
    };
    assert!(matches!(
        view(&state, actor(), Input::default()).await,
        Err(Error::Denied)
    ));
    let state = Console {
        pool: lazy(),
        flags: Flags::default(),
        backend: fake(true, true),
    };
    assert!(matches!(
        view(&state, actor(), Input::default()).await,
        Err(Error::Denied)
    ));
    assert!(!PendingBackend.permitted(actor(), "game.player.read").await);
}
#[tokio::test]
async fn unavailable_is_explicit_and_bad_input_refused() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let state = Console {
        pool: lazy(),
        flags: Flags { console: true },
        backend: fake(true, false),
    };
    let page = view(
        &state,
        actor(),
        Input {
            lang: Some("en".into()),
            q: Some("Test".into()),
            ..Input::default()
        },
    )
    .await
    .unwrap();
    let html = page.render().unwrap();
    assert!(html.contains("Unavailable"));
    assert!(!html.contains("masked"));
    for q in ["x", "<script>", "a\nb"] {
        assert!(
            Input {
                q: Some(q.into()),
                ..Input::default()
            }
            .validate()
            .is_err()
        );
    }
    assert!(
        Input {
            lang: Some("xx".into()),
            ..Input::default()
        }
        .validate()
        .is_err()
    );
    assert!(
        Input {
            q: Some("Test".into()),
            character: Some("c-1".into()),
            ..Input::default()
        }
        .validate()
        .is_err()
    );
    assert!(
        super::super::audit::Filter {
            target: Some("\n".into()),
            ..Default::default()
        }
        .validate()
        .is_err()
    );
}
#[test]
fn translations_and_escaping_are_complete() {
    for lang in ["pl", "en"] {
        let mut page = Page::new(lang, "access");
        page.section("signers", Some(vec!["<script>alert(1)</script>".into()]));
        let html = page.render().unwrap();
        assert!(!html.contains("<script>"));
        assert!(html.contains("script"));
        assert!(html.contains("alert(1)"));
        assert!(!page.title.is_empty());
    }
}
#[tokio::test]
async fn postgres_masked_view_writes_exactly_one_read_audit()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("skipping PostgreSQL console read audit: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let db = Database::open(&url).await?;
    let pool = db.pool.clone();
    let request_id = Uuid::now_v7();
    let actor = actor();
    let snapshot = Snapshot {
        request_id,
        observed_at: "2026-11-05T19:00:00Z".into(),
        characters: Some(vec![Character {
            id: "c-1".into(),
            name: "Test Knight".into(),
            world: "test-world".into(),
            level: 42,
            dossier: None,
        }]),
        inventory: Some(vec![]),
        stash_balances: vec![],
        sanctions: Some(vec![]),
        has_next_page: false,
    };
    let state = Console {
        pool: pool.clone(),
        flags: Flags { console: true },
        backend: Fake {
            snapshot: Some(snapshot),
            ..fake(true, true)
        },
    };
    let page = view(
        &state,
        actor,
        Input {
            lang: Some("en".into()),
            character: Some("c-1".into()),
            ..Input::default()
        },
    )
    .await
    .map_err(|e| format!("{e:?}"))?;
    let html = page.render()?;
    assert!(html.contains(r#"<nav class="op-panel" aria-label="#));
    assert!(!html.contains("<header"));
    assert!(html.contains("Test Knight"));
    assert!(html.contains("Email: masked"));
    assert!(html.contains("IP: masked"));
    assert!(html.contains("Payment details: masked"));
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE request_id=$1 AND actor=$2 AND operation='player.character.get' AND risk_class='R1'").bind(request_id).bind(actor.account).fetch_one(&pool).await?;
    assert_eq!(count, 1);
    let denied = Console {
        pool: pool.clone(),
        flags: Flags { console: true },
        backend: fake(false, true),
    };
    assert!(matches!(
        view(&denied, actor, Input::default()).await,
        Err(Error::Denied)
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE request_id=$1")
        .bind(request_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);
    db.close().await?;
    Ok(())
}

pub(in crate::console) struct Database {
    pub(in crate::console) pool: sqlx::PgPool,
    root: sqlx::PgPool,
    schema: String,
}
impl Database {
    pub(in crate::console) async fn open(url: &str) -> Result<Self, sqlx::Error> {
        let root = PgPoolOptions::new().max_connections(2).connect(url).await?;
        let schema = format!("console_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await?;
        let search_path = format!("SET search_path TO {schema}");
        let pool = PgPoolOptions::new()
            .max_connections(3)
            .after_connect(move |connection, _| {
                let query = search_path.clone();
                Box::pin(async move {
                    sqlx::query(sqlx::AssertSqlSafe(query))
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(url)
            .await?;
        oteryn_db::migrate(&pool)
            .await
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
        Ok(Self { pool, root, schema })
    }
    pub(in crate::console) async fn close(self) -> Result<(), sqlx::Error> {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema).await?;
        self.root.close().await;
        Ok(())
    }
}
#[derive(Clone)]
struct Browser(Uuid);
impl crate::web::StaffSession for Browser {
    async fn resolve(
        &self,
        _: &oteryn_web::session::BrowserSession,
    ) -> Option<crate::web::StaffIdentity> {
        Some(crate::web::StaffIdentity {
            account: self.0,
            mfa_satisfied: true,
        })
    }
}
#[derive(Clone)]
struct Accounts;
impl crate::rbac::AccountStateReader for Accounts {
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

    async fn state(
        &self,
        _: Uuid,
    ) -> Result<crate::rbac::AccountState, crate::rbac::AccountStateUnavailable> {
        Ok(crate::rbac::AccountState::Active)
    }
}
#[tokio::test]
async fn postgres_http_four_pages_filters_host_and_read_only()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("skipping PostgreSQL console HTTP: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let db = Database::open(&url).await?;
    let actor = actor();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(actor.account).execute(&db.pool).await?;
    let app = super::super::access::router(
        db.pool.clone(),
        Flags { console: true },
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Browser(actor.account),
        Accounts,
        fake(true, false),
    );
    for site in [
        Some("cross-site"),
        Some("same-site"),
        None,
        Some("same-origin"),
        Some("none"),
    ] {
        let mut request =
            Request::get("/admin/console/players?q=Knight").header("host", "staff.test");
        if let Some(site) = site {
            request = request.header("sec-fetch-site", site);
        }
        let response = app.clone().oneshot(request.body(Body::empty())?).await?;
        let expected = if matches!(site, Some("same-origin" | "none")) {
            StatusCode::OK
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(response.status(), expected, "player search with {site:?}");
    }
    for area in ["players", "audit", "access", "approvals"] {
        let path = format!("/admin/console/{area}?lang=en");
        let response = app
            .clone()
            .oneshot(
                Request::get(&path)
                    .header("host", "staff.test")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{area}");
        assert_eq!(response.headers()["cache-control"], "no-store");
        let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
        assert!(html.contains("Unavailable"), "{area}");
        assert!(html.contains("width=device-width"));
        assert!(!html.contains("method=\"post\""));
        if area == "access" {
            assert!(html.contains("<code translate=\"no\">platform_admin: admin.access</code>"));
        }
        // Preserve a real rendered artifact for narrow viewport/accessibility checks.
        if let Ok(dir) = std::env::var("PORTAL_CONSOLE_RENDER_DIR") {
            std::fs::write(format!("{dir}/{area}.html"), html)?;
        }
    }
    for (path, host, status) in [
        (
            "/admin/console/players?q=%3Cscript%3E",
            "staff.test",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/admin/console/audit?request_id=&admin=&operation=&target=",
            "staff.test",
            StatusCode::OK,
        ),
        (
            "/admin/console/audit?admin=bad",
            "staff.test",
            StatusCode::BAD_REQUEST,
        ),
        ("/admin/console/access", "wrong.test", StatusCode::NOT_FOUND),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header("host", host)
                    .header("sec-fetch-site", "same-origin")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), status, "{path}");
    }
    let diff_request = Uuid::now_v7();
    let mut tx = db.pool.begin().await?;
    crate::audit::append(
        &mut tx,
        crate::audit::Entry {
            context: crate::audit::AuditContext {
                actor: Some(actor.account),
                request_id: diff_request,
            },
            action: "cms.news_updated",
            target: "<b>diff-fixture</b>",
            before: serde_json::json!({"title": "Private draft before-title@example.invalid", "email": "alice@example.invalid"}),
            after: serde_json::json!({
                "title": "Private draft 192.0.2.42",
                "email": "bob@example.invalid",
                "totp_secret": "redaction-marker"
            }),
        },
    )
    .await?;
    tx.commit().await?;
    let response = app
        .clone()
        .oneshot(
            Request::get(format!(
                "/admin/console/audit?lang=en&request_id={diff_request}"
            ))
            .header("host", "staff.test")
            .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains("<th scope=\"col\">Before</th><th scope=\"col\">After</th>"));
    assert!(html.contains("&#60;b&#62;diff-fixture&#60;/b&#62;"));
    assert!(html.contains("<td>Value hidden</td><td>Changed (value hidden)</td>"));
    assert!(html.contains("<td>a•••@•••</td><td>b•••@•••</td>"));
    for excluded in [
        "<b>diff-fixture</b>",
        "Private draft",
        "192.0.2.42",
        "example.invalid",
        "totp_secret",
        "redaction-marker",
    ] {
        assert!(!html.contains(excluded));
    }

    let seed_id = Uuid::now_v7();
    record_read(&db.pool, actor, seed_id, "c-1", "player.character.get")
        .await
        .map_err(|e| format!("{e:?}"))?;
    let available = super::super::access::router(
        db.pool.clone(),
        Flags { console: true },
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Browser(actor.account),
        Accounts,
        Fake {
            snapshot: Some(Snapshot {
                request_id: seed_id,
                observed_at: "2026-11-05T19:00:00Z".into(),
                characters: None,
                inventory: None,
                stash_balances: vec![],
                sanctions: None,
                has_next_page: false,
            }),
            ..fake(true, true)
        },
    );
    for (path, expected) in [
        (
            format!(
                "/admin/console/audit?lang=en&request_id={seed_id}&admin={}&operation=player.character.get&target=c-1",
                actor.account
            ),
            "test-ledger",
        ),
        ("/admin/console/access?lang=en".into(), "game.world.admin"),
        ("/admin/console/approvals?lang=en".into(), "safe preview"),
    ] {
        let response = available
            .clone()
            .oneshot(
                Request::get(path)
                    .header("host", "staff.test")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
        assert!(html.contains(expected));
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND operation='admin.ledger.query' AND risk_class='R1'",
    )
    .bind(actor.account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(count, 1);
    for (target, expected) in [("access", 2), ("approvals.previews", 1)] {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='console.viewed' AND target=$2",
        ).bind(actor.account).bind(target).fetch_one(&db.pool).await?;
        assert_eq!(count, expected, "{target}");
    }
    let metadata = super::super::access::StoredMetadata::new(
        db.pool.clone(),
        Flags { console: true },
        Accounts,
        crate::control::Config { enabled: true },
    );
    // Platform admin is not a wildcard for Game permissions.
    assert!(!metadata.permitted(actor, "game.player.read").await);
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_support'").bind(actor.account).execute(&db.pool).await?;
    assert!(metadata.permitted(actor, "game.player.read").await);
    let store =
        crate::control::Store::new(db.pool.clone(), crate::control::Config { enabled: true });
    store
        .register_agent(&crate::control::AgentHello {
            agent_id: "console-test-agent".into(),
            build: "test-build".into(),
            catalog_digest: vec![1; 32],
            advertised_operations: vec![crate::control::AdvertisedOperation {
                operation: "player.search".into(),
                operation_version: 1,
                kind: crate::control::Kind::Query,
            }],
            served_worlds: vec!["test-world".into()],
            served_nodes: vec![],
            owner_epoch: 1,
        })
        .await?;
    assert!(!metadata.advertised("player.search").await);
    assert!(!metadata.advertised("player.inventory.get").await);
    let agents = metadata
        .access()
        .await
        .map_err(|e| format!("{e:?}"))?
        .agents
        .unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].operations, vec!["player.search@1 (query)"]);
    assert!(!agents[0].result_authority);
    assert!(!agents[0].lost);
    let timeout = oteryn_web::observability::admin_agent_lost_after_seconds().max(30);
    sqlx::query("UPDATE admin_control_agents SET last_seen_at=clock_timestamp()-make_interval(secs => $1) WHERE agent_id='console-test-agent'")
        .bind(f64::from(timeout) + 1.0)
        .execute(&db.pool)
        .await?;
    assert!(!metadata.advertised("player.search").await);
    let agents = metadata
        .access()
        .await
        .map_err(|e| format!("{e:?}"))?
        .agents
        .unwrap();
    assert_eq!(agents.len(), 1);
    assert!(agents[0].lost);
    assert!(!agents[0].observed_at.is_empty());
    assert!(!agents[0].result_authority);

    store.heartbeat("console-test-agent", 1).await?;
    let agents = metadata
        .access()
        .await
        .map_err(|e| format!("{e:?}"))?
        .agents
        .unwrap();
    assert_eq!(agents.len(), 1);
    assert!(!agents[0].lost);
    let refused = super::super::access::router(
        db.pool.clone(),
        Flags { console: true },
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Browser(actor.account),
        Accounts,
        fake(false, false),
    );
    let response = refused
        .oneshot(
            Request::get("/admin/console/players")
                .header("host", "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_a_refused_players_or_audit_open_is_audited_once()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED: PORTAL_TEST_DATABASE_URL unset");
        return Ok(());
    };
    let db = Database::open(&url).await?;
    let (ok, no) = (StatusCode::OK, StatusCode::FORBIDDEN);
    for (role, landing, search, audit) in [
        ("content_editor", no, no, no),
        ("security_admin", no, no, ok),
        ("support", ok, no, no),
        ("game_support", ok, ok, ok),
    ] {
        let actor = actor();
        sqlx::query(
            "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
        )
        .bind(actor.account)
        .bind(role)
        .execute(&db.pool)
        .await?;
        let app = super::super::access::router(
            db.pool.clone(),
            Flags { console: true },
            crate::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Browser(actor.account),
            Accounts,
            super::super::access::StoredMetadata::new(
                db.pool.clone(),
                Flags { console: true },
                Accounts,
                crate::control::Config { enabled: false },
            ),
        );
        for lang in ["pl", "en"] {
            for (area, status) in [("players", landing), ("audit", audit)] {
                if status != ok {
                    continue;
                }
                let response = app
                    .clone()
                    .oneshot(
                        Request::get(format!("/admin/console/{area}?lang={lang}"))
                            .header("host", "staff.test")
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), ok);
                let html = String::from_utf8(
                    axum::body::to_bytes(response.into_body(), 100000)
                        .await?
                        .to_vec(),
                )?;
                for (name, allowed) in [
                    ("players", landing == ok),
                    ("audit", audit == ok),
                    ("approvals", false),
                ] {
                    assert_eq!(
                        html.contains(&format!("href=\"/admin/console/{name}?lang={lang}\"")),
                        allowed,
                        "{role} {area} {name}"
                    );
                }
                let access = app
                    .clone()
                    .oneshot(
                        Request::get(format!("/admin/console/access?lang={lang}"))
                            .header("host", "staff.test")
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(
                    html.contains(&format!("href=\"/admin/console/access?lang={lang}\"")),
                    access.status() == ok,
                    "{role} {area}"
                );
            }
        }
        for (path, expected) in [
            ("/admin/console/players", landing),
            ("/admin/console/players?q=Knight", search),
            ("/admin/console/audit", audit),
        ] {
            let count = || {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM audit_log
                     WHERE actor=$1 AND action='admin.access.denied'",
                )
                .bind(actor.account)
                .fetch_one(&db.pool)
            };
            let before = count().await?;
            let response = app
                .clone()
                .oneshot(
                    Request::get(path)
                        .header("host", "staff.test")
                        .header("sec-fetch-site", "same-origin")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), expected, "{role} {path}");
            assert_eq!(
                count().await? - before,
                i64::from(expected == no),
                "{role} {path}"
            );
        }
    }
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn a2_inventory_and_sanctions_audit_distinct_requests_and_fail_closed()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let db = Database::open(&url).await?;
    let request_id = Uuid::now_v7();
    let actor = actor();
    let state = Console {
        pool: db.pool.clone(),
        flags: Flags { console: true },
        backend: Fake {
            allowed: true,
            advertised: true,
            snapshot: Some(Snapshot {
                request_id,
                observed_at: "2026-11-15T00:00:00Z".into(),
                characters: Some(vec![]),
                inventory: Some(vec![Item {
                    instance_id: "private-inventory".into(),
                    type_id: "42".into(),
                    location: "bag".into(),
                    count: "1".into(),
                }]),
                stash_balances: vec![],
                sanctions: Some(vec![]),
                has_next_page: false,
            }),
        },
    };
    let input = || Input {
        character: Some("c-1".into()),
        lang: Some("en".into()),
        ..Input::default()
    };
    let page = view(&state, actor, input())
        .await
        .map_err(|e| format!("{e:?}"))?;
    assert!(page.render()?.contains("private-inventory"));
    for (offset, operation) in [
        (0, "player.character.get"),
        (1, "player.inventory.get"),
        (2, "sanction.list"),
    ] {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE request_id=$1 AND operation=$2 AND actor=$3",
        )
        .bind(Uuid::from_u128(request_id.as_u128() + offset))
        .bind(operation)
        .bind(actor.account)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(count, 1, "{operation}");
    }
    sqlx::raw_sql("CREATE FUNCTION reject_inventory_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.operation='player.inventory.get' THEN RAISE EXCEPTION 'inventory audit refused'; END IF; RETURN NEW; END $$; CREATE TRIGGER reject_inventory BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION reject_inventory_audit();").execute(&db.pool).await?;
    assert!(matches!(
        view(&state, actor, input()).await,
        Err(Error::Unavailable)
    ));
    db.close().await?;
    eprintln!(
        "a2_inventory_and_sanctions_audit_distinct_requests_and_fail_closed duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn staff_can_review_character_correction_requirements() {
    let state = Console {
        pool: lazy(),
        flags: Flags { console: true },
        backend: fake(true, false),
    };
    for lang in ["en", "pl"] {
        let input =
            serde_urlencoded::from_str(&format!("lang={lang}&remediation=overview")).unwrap();
        let html = view(&state, actor(), input)
            .await
            .unwrap()
            .render()
            .unwrap();
        for operation in [
            "character.rescue.teleport",
            "character.session.disconnect",
            "character.outfit.correct",
            "character.item.compensate",
            "character.item.confiscate",
        ] {
            assert!(html.contains(operation), "{lang}: {operation}");
            assert_eq!(crate::control::catalog::advertised_kind(operation, 1), None);
        }
        assert!(html.contains(&tr(lang, "unavailable")));
        assert!(!html.contains("method=\"post\""));
    }
}

#[tokio::test]
async fn character_correction_detail_applies_players_access_and_validates_selection() {
    let query = "lang=en&remediation=confiscate";
    let mut state = Console {
        pool: lazy(),
        flags: Flags { console: true },
        backend: fake(false, false),
    };
    let input = || serde_urlencoded::from_str(query).unwrap();
    assert!(matches!(
        view(&state, actor(), input()).await,
        Err(Error::Denied)
    ));
    state.backend.allowed = true;
    let mut without_mfa = actor();
    without_mfa.mfa_verified = false;
    assert!(matches!(
        view(&state, without_mfa, input()).await,
        Err(Error::Denied)
    ));
    state.flags.console = false;
    assert!(matches!(
        view(&state, actor(), input()).await,
        Err(Error::Denied)
    ));
    state.flags.console = true;
    let html = view(&state, actor(), input())
        .await
        .unwrap()
        .render()
        .unwrap();
    assert!(html.contains("game.player.item.confiscate"));
    assert!(html.contains("R4"));
    assert!(html.contains("Independent approval bound to the preview"));
    assert!(!html.contains("character.item.compensate"));
    assert_eq!(html.matches("data-state=\"unavailable\"").count(), 4);

    for query in [
        "remediation=unknown",
        "remediation=outfit&remediation=rescue",
        "remediation=outfit&expected_appearance_revision=0",
        // The deserializer rejects dossier filters on remediation requests.
        "remediation=outfit&world=other-world",
    ] {
        assert!(
            serde_urlencoded::from_str::<Input>(query).is_err(),
            "{query}"
        );
    }
    for query in [
        "remediation=outfit&lang=unknown",
        "remediation=outfit&character=c-1",
        "remediation=outfit&q=Knight",
    ] {
        let input: Input = serde_urlencoded::from_str(query).unwrap();
        assert!(input.validate().is_err(), "{query}");
    }
}

#[test]
fn translated_correction_details_have_labels_in_both_locales() {
    const DETAILS: [&str; 5] = ["rescue", "disconnect", "outfit", "compensate", "confiscate"];
    for lang in ["en", "pl"] {
        for slug in DETAILS {
            for suffix in ["", "-evidence", "-receipt"] {
                let key = format!("remediation-{slug}{suffix}");
                assert!(!tr(lang, &key).is_empty(), "{lang}: {key}");
            }
        }
        for key in [
            "remediation",
            "remediation-blocked",
            "remediation-target",
            "remediation-preview",
            "remediation-approval",
            "remediation-receipt",
            "remediation-controls-R2",
            "remediation-controls-R3",
            "remediation-controls-R4",
        ] {
            assert!(!tr(lang, key).is_empty(), "{lang}: {key}");
        }
    }
}
