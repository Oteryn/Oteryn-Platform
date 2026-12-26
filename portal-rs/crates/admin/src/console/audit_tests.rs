use super::*;
use crate::{
    console::access::{AccessSnapshot, Flags, PendingBackend, router},
    rbac::{AccountState, AccountStateReader, AccountStateUnavailable},
    web::{PanelConfig, StaffIdentity, StaffSession},
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use oteryn_web::session::BrowserSession;
use serde_json::json;
use sqlx::{PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Clone)]
struct Staff(Uuid);

impl StaffSession for Staff {
    async fn resolve(&self, _: &BrowserSession) -> Option<StaffIdentity> {
        Some(StaffIdentity {
            account: self.0,
            mfa_satisfied: true,
        })
    }
}

impl AccountStateReader for Staff {
    async fn authenticated_in(
        &self,
        _: &mut sqlx::PgConnection,
        context: CheckContext,
    ) -> Result<bool, AccountStateUnavailable> {
        Ok(context.account == self.0 && context.mfa_verified)
    }

    async fn state(&self, _: Uuid) -> Result<AccountState, AccountStateUnavailable> {
        Ok(AccountState::Active)
    }
}

#[derive(Clone)]
struct BackendFixture {
    platform: bool,
    game: bool,
    request: Uuid,
    binding_alarms: bool,
    ledger_error: bool,
}

impl Backend for BackendFixture {
    async fn permitted(&self, _: CheckContext, permission: &'static str) -> bool {
        match permission {
            "audit.view" => self.platform,
            "game.audit.read" => self.game,
            "ops.playerdata_binding_conflict.read" => self.binding_alarms,
            _ => false,
        }
    }

    async fn advertised(&self, operation: &str) -> bool {
        operation == "admin.ledger.query"
    }

    async fn players(
        &self,
        actor: CheckContext,
        input: &crate::console::players::Input,
        operation: &'static str,
    ) -> Result<Option<crate::console::players::Snapshot>, Error> {
        PendingBackend.players(actor, input, operation).await
    }

    async fn ledger(
        &self,
        actor: CheckContext,
        _: &Filter,
    ) -> Result<Option<LedgerSnapshot>, Error> {
        assert!(self.game, "Game ledger called without game.audit.read");
        if self.ledger_error {
            return Err(Error::Unavailable);
        }
        Ok(Some(LedgerSnapshot {
            query_id: self.request,
            observed_at: "2026-11-25T00:00:00Z".into(),
            partial: false,
            next_cursor: None,
            rows: vec![LedgerRow {
                request_id: self.request,
                ledger_id: "verified-ledger-row".into(),
                admin: actor.account.to_string(),
                operation: "rbac.role.granted".into(),
                target: super::super::audit::LedgerTarget {
                    character: Some("fixture & target".into()),
                    ..Default::default()
                },
                status: "succeeded".into(),
                observed_at: "2026-11-25T00:00:00Z".into(),
            }],
        }))
    }

    async fn access(&self) -> Result<AccessSnapshot, Error> {
        PendingBackend.access().await
    }

    async fn policy(
        &self,
        actor: CheckContext,
    ) -> Result<Option<crate::console::access::PolicySnapshot>, Error> {
        PendingBackend.policy(actor).await
    }

    async fn approvals(
        &self,
        actor: CheckContext,
    ) -> Result<Option<Vec<crate::console::approvals::Pending>>, Error> {
        PendingBackend.approvals(actor).await
    }
}

async fn with_db() -> TestResult<Option<(PgPool, PgPool, String)>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping PostgreSQL audit console test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(None);
    };
    let root = PgPoolOptions::new().connect(&url).await?;
    let schema = format!("audit_console_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let path = format!("SET search_path TO {schema}");
    let pool = PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(path)).execute(conn).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    Ok(Some((pool, root, schema)))
}

async fn cleanup(pool: PgPool, root: PgPool, schema: String) -> TestResult {
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

async fn app(pool: &PgPool, backend: BackendFixture) -> TestResult<(Router, Uuid)> {
    let actor = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'",
    )
    .bind(actor)
    .execute(pool)
    .await?;
    Ok((
        router(
            pool.clone(),
            Flags { console: true },
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Staff(actor),
            Staff(actor),
            backend,
        ),
        actor,
    ))
}

async fn get(app: &Router, path: &str) -> TestResult<(StatusCode, String)> {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header("host", "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    let status = response.status();
    let html = String::from_utf8(to_bytes(response.into_body(), 200_000).await?.to_vec())?;
    Ok((status, html))
}

#[test]
fn game_cursor_round_trips_opaque_peer_value_and_original_window() -> TestResult {
    let today = OffsetDateTime::now_utc().replace_time(time::Time::MIDNIGHT);
    let previous_day = today - time::Duration::days(1);
    let peer = "opaque+/=&~2";
    let cursor = format!("{}~{peer}", previous_day.unix_timestamp());
    let inputs = serde_urlencoded::to_string([("game_before", &cursor)])?;
    let filter: Filter = serde_urlencoded::from_str(&inputs)?;
    filter
        .validate()
        .map_err(|_| "previous day's cursor was refused")?;
    let day = filter.game_day();
    assert_eq!(day, previous_day);
    let params = filter
        .game_params(day)
        .map_err(|_| "cursor window unavailable")?;
    assert_eq!(params["cursor"], peer);
    assert_eq!(params["to"], today.format(&Rfc3339)?);
    for invalid in [
        format!("{}~", today.unix_timestamp()),
        format!("{}~x", today.unix_timestamp() + 1),
        format!("{}~{}", today.unix_timestamp(), "x".repeat(513)),
    ] {
        assert!(invalid.parse::<GameCursor>().is_err());
    }
    let expired = Filter {
        game_before: Some(GameCursor {
            day: previous_day - time::Duration::days(1),
            peer: peer.into(),
        }),
        ..Default::default()
    };
    assert!(matches!(expired.validate(), Err(Error::BadInput)));
    Ok(())
}

#[tokio::test]
async fn postgres_query_only_console_has_no_approval_review() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, root, schema) = with_db().await?.ok_or("PostgreSQL required")?;
    let actor: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES ('audit-review@example.test','fixture','active',now(),'en') RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(actor).execute(&pool).await?;
    let app = router(
        pool.clone(),
        Flags { console: true },
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Staff(actor),
        Staff(actor),
        super::super::access::StoredMetadata::new(
            pool.clone(),
            Flags { console: true },
            Staff(actor),
            crate::control::Config { enabled: false },
        ),
    );
    for lang in ["pl", "en"] {
        let (status, html) = get(&app, &format!("/admin/console/audit?lang={lang}")).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains("/admin/console/approvals"));
        let (status, _) = get(&app, &format!("/admin/console/approvals?lang={lang}")).await?;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    cleanup(pool, root, schema).await
}

#[tokio::test]
async fn postgres_console_flag_off_leaves_roles_available_without_audit_link() -> TestResult {
    const CHILD: &str = "PORTAL_TEST_AUDIT_FLAG_OFF_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let module = module_path!()
            .split_once("::")
            .ok_or("missing test module")?
            .1;
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                &format!(
                    "{module}::postgres_console_flag_off_leaves_roles_available_without_audit_link"
                ),
            ])
            .env(CHILD, "1")
            .env("OTERYN_ADMIN_CONSOLE", "false")
            .status()?;
        assert!(status.success());
        return Ok(());
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, root, schema) = with_db()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let actor: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES ('audit-off@example.test','fixture','active',now(),'en') RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(actor).execute(&pool).await?;
    let panel = crate::web::router(
        pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Staff(actor),
        Staff(actor),
    )
    .merge(super::super::access::configured_router(pool.clone())?);
    for lang in ["pl", "en"] {
        let (status, html) = get(&panel, &format!("/admin/roles?lang={lang}")).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains("/admin/console/audit"));
        let (status, _) = get(&panel, &format!("/admin/console/audit?lang={lang}")).await?;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    cleanup(pool, root, schema).await
}

#[tokio::test]
async fn postgres_platform_audit_pages_ties_with_filters() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((pool, root, schema)) = with_db().await? else {
        return Ok(());
    };
    let (app, actor) = app(
        &pool,
        BackendFixture {
            platform: true,
            game: false,
            request: Uuid::now_v7(),
            binding_alarms: false,
            ledger_error: false,
        },
    )
    .await?;
    let requests: Vec<_> = (1..=205).map(|n| Uuid::from_u128(1000 + n)).collect();
    let event_ids: Vec<_> = (1..=205)
        .map(|n| Uuid::from_u128(if n <= 5 { 500 + n } else { n }))
        .collect();
    sqlx::query(
        "INSERT INTO audit_log(id, actor, action, target, before, after, request_id, created_at)
         SELECT id, $1, 'rbac.role.granted', 'fixture & target', '{}', '{}', request,
                CASE WHEN position <= 5 THEN '2026-11-24T00:00:00Z'::timestamptz
                     ELSE '2026-11-25T00:00:00.123456Z'::timestamptz END
         FROM unnest($2::uuid[], $3::uuid[]) WITH ORDINALITY AS events(id, request, position)",
    )
    .bind(actor)
    .bind(&event_ids)
    .bind(&requests)
    .execute(&pool)
    .await?;
    let excluded: Vec<_> = (1..=3).map(|_| Uuid::now_v7()).collect();
    sqlx::query(
        "INSERT INTO audit_log(actor, action, target, before, after, request_id)
         VALUES (NULL, 'rbac.role.granted', 'fixture & target', '{}', '{}', $2),
                ($1, 'rbac.role.revoked', 'fixture & target', '{}', '{}', $3),
                ($1, 'rbac.role.granted', 'different target', '{}', '{}', $4)",
    )
    .bind(actor)
    .bind(excluded[0])
    .bind(excluded[1])
    .bind(excluded[2])
    .execute(&pool)
    .await?;

    let mut path = format!(
        "/admin/console/audit?lang=en&admin={actor}&operation=rbac.role.granted&target=fixture%20%26%20target"
    );
    let (status, _) = get(&app, &format!("{path}&before=bad")).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for (page, expected) in requests.rchunks(100).enumerate() {
        let (status, html) = get(&app, &path).await?;
        assert_eq!(status, StatusCode::OK);
        let mut remaining = html.as_str();
        for request in expected.iter().rev() {
            assert_eq!(
                html.matches(&request.to_string()).count(),
                1,
                "request {request}"
            );
            remaining = remaining
                .split_once(&request.to_string())
                .ok_or_else(|| format!("request {request} missing on page {}", page + 1))?
                .1;
        }
        for request in requests
            .iter()
            .filter(|request| !expected.contains(request))
            .chain(&excluded)
        {
            assert!(
                !html.contains(&request.to_string()),
                "unexpected request {request} on page {}",
                page + 1
            );
        }
        let next = html
            .split_once("rel=\"next\" href=\"")
            .and_then(|(_, link)| link.split_once('"'));
        if page < 2 {
            path = next
                .ok_or("more matching entries")?
                .0
                .replace("&amp;", "&")
                .replace("&#38;", "&");
        } else {
            assert!(next.is_none());
        }
    }
    let private_request = Uuid::now_v7();
    let denial_request = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO audit_log(actor, action, target, before, after, request_id)
         VALUES ($1, 'cms.page.saved', 'unpublished-page', '{}', '{}', $2),
                ($1, 'admin.access.denied', '/admin/pages/unpublished-page/pl', '{}', '{}', $3)",
    )
    .bind(actor)
    .bind(private_request)
    .bind(denial_request)
    .execute(&pool)
    .await?;
    let (_, filtered) = get(&app, "/admin/console/audit?lang=en&target=unpublished-page").await?;
    assert!(!filtered.contains(&private_request.to_string()));
    let (status, visible) = get(
        &app,
        &format!("/admin/console/audit?lang=en&request_id={private_request}"),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(visible.contains("Page target hidden"));
    assert!(!visible.contains("unpublished-page"));
    let (status, denial) = get(
        &app,
        &format!("/admin/console/audit?lang=en&request_id={denial_request}"),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(denial.contains("/admin/pages/{slug}/{locale}"));
    assert!(!denial.contains("unpublished-page"));
    cleanup(pool, root, schema).await
}

#[tokio::test]
async fn postgres_platform_audit_diff_and_game_ledger_permissions() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((pool, root, schema)) = with_db().await? else {
        return Ok(());
    };
    let request = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO audit_log(action,target,before,after,request_id) VALUES
         ($1,'restricted-binding','null','{}',$2)",
    )
    .bind(crate::audit::BINDING_ALARM_ACTION)
    .bind(request)
    .execute(&pool)
    .await?;
    for (platform, game) in [(true, false), (true, true), (false, true), (false, false)] {
        let (app, actor) = app(
            &pool,
            BackendFixture {
                platform,
                game,
                request,
                binding_alarms: game,
                ledger_error: false,
            },
        )
        .await?;
        let after = json!({
            "assigned": true, "reset_token": "fixture-blocked-top-level",
            "role": {"token": "fixture-blocked-nested"},
            "reason": "fixture-blocked-free-text"
        });
        sqlx::query(
            "INSERT INTO audit_log(actor, action, target, before, after, request_id)
             VALUES ($1, 'rbac.role.granted', 'fixture & target', $2, $3, $4),
                    ($1, 'rbac.role.revoked', 'fixture & target', '{}', $5, $4),
                    ($1, 'fixture.unknown', 'fixture & target', $2, $3, $4),
                    ($1, 'rbac.role.granted', 'fixture & target', $2, $3, uuidv7())",
        )
        .bind(actor)
        .bind(json!({"assigned": false, "email": "fixture-blocked-before"}))
        .bind(after)
        .bind(request)
        .bind(json!({"assigned": "fixture-blocked-wrong-type"}))
        .execute(&pool)
        .await?;
        let path = format!("/admin/console/audit?lang=en&request_id={request}&admin={actor}");
        let (status, html) = get(&app, &path).await?;
        assert_eq!(
            status,
            if platform || game {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            }
        );
        assert_eq!(
            html.matches(r#"<th scope="row">Assigned</th><td>No</td><td>Yes</td>"#)
                .count(),
            usize::from(platform)
        );
        assert_eq!(html.contains("verified-ledger-row"), game);
        let (_, _) = get(&app, &path).await?;
        let audit_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='console.audit.viewed' AND target=$2",
        ).bind(actor).bind(request.to_string()).fetch_one(&pool).await?;
        assert_eq!(audit_count, if platform { 2 } else { 0 });
        let scope = "Game returns up to 100 entries per page";
        assert_eq!(html.contains(scope), game);
        if game {
            let (status, no_match) = get(
                &app,
                &format!("/admin/console/audit?lang=en&request_id={}", Uuid::now_v7(),),
            )
            .await?;
            assert_eq!(status, StatusCode::OK);
            assert!(no_match.contains(scope));
            assert!(!no_match.contains("verified-ledger-row"));
        }
        assert_eq!(
            html.contains(&format!("{request} · verified-ledger-row")),
            game
        );
        assert!(!html.contains("fixture-blocked-"));
        assert!(!html.contains("reset_token"));
        assert!(!html.contains("fixture & target"));
        if platform {
            let (status, all_actors) = get(
                &app,
                &format!("/admin/console/audit?lang=en&request_id={request}"),
            )
            .await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(all_actors.contains("restricted-binding"), game);
        }
    }
    cleanup(pool, root, schema).await
}

#[test]
fn adm2_ops_history_labels_expiry_without_an_outcome() {
    let mut event = Event {
        id: Uuid::now_v7(),
        request_id: Uuid::now_v7(),
        admin: String::new(),
        action: "admin.control.transition".into(),
        operation: "world.restart".into(),
        target: Some("world-a".into()),
        created_at: OffsetDateTime::now_utc(),
        before: serde_json::json!({"status": "delivered"}),
        after: serde_json::json!({"status": "expired"}),
        timed_out_without_result: true,
    };
    assert!(
        event
            .annotation("en")
            .contains("Timed out, outcome unknown")
    );
    event.timed_out_without_result = false;
    assert!(
        !event
            .annotation("en")
            .contains("Timed out, outcome unknown")
    );
}

#[tokio::test]
async fn postgres_platform_audit_records_each_view_and_classifies_delivery_timeout() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((pool, root, schema)) = with_db().await? else {
        return Ok(());
    };
    let (app, actor) = app(
        &pool,
        BackendFixture {
            platform: true,
            game: false,
            request: Uuid::now_v7(),
            binding_alarms: false,
            ledger_error: false,
        },
    )
    .await?;
    sqlx::query(
        "INSERT INTO admin_control_agents
        (agent_id,build,catalog_digest,advertised_operations,served_worlds,served_nodes,owner_epoch)
        VALUES ('worker','test',decode(repeat('00',32),'hex'),'[]','{}','{}',1)",
    )
    .execute(&pool)
    .await?;
    for (before, status, sent, unknown) in [
        ("queued", "expired", false, false),
        ("delivered", "expired", true, true),
        ("accepted", "in_progress", true, true),
    ] {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO admin_control_requests (request_id, admin_operation_id, operation,
            operation_version, kind, target, params, params_digest, dry_run, risk_class, actor,
            reason, approvals, issued_at, expires_at, nonce, signer_key_id, canonical_envelope,
            signature, status, agent_id, delivered_at)
          VALUES ($1,$1,'world.restart',1,'command','{}','{}',decode(repeat('00',32),'hex'),
            false,'R3',$2,'{}','[]',now()-interval '2 minutes',now()-interval '1 minute',
            decode(repeat('00',16),'hex'),'fixture',decode('00','hex'),decode(repeat('00',64),'hex'),
            $3,CASE WHEN $4 THEN 'worker' END, CASE WHEN $4 THEN now()-interval '2 minutes' END)")
            .bind(id).bind(actor).bind(status).bind(sent).execute(&pool).await?;
        sqlx::query(
            "INSERT INTO audit_log (action,target,request_id,before,after)
            VALUES ('admin.control.transition','world-a',$1,jsonb_build_object('status',$2::text),
             jsonb_build_object('status',$3::text))",
        )
        .bind(id)
        .bind(before)
        .bind(status)
        .execute(&pool)
        .await?;
        if status == "in_progress" {
            sqlx::query(
                "INSERT INTO admin_control_results (request_id,agent_id,status,payload)
                VALUES ($1,'worker','in_progress','{}')",
            )
            .bind(id)
            .execute(&pool)
            .await?;
        }
        let (code, html) = get(
            &app,
            &format!("/admin/console/audit?lang=en&request_id={id}"),
        )
        .await?;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(html.contains("Timed out, outcome unknown"), unknown);
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='console.viewed' AND target='audit.platform'",
    ).bind(actor).fetch_one(&pool).await?;
    assert_eq!(count, 3);
    cleanup(pool, root, schema).await
}

#[tokio::test]
async fn postgres_game_ledger_failure_preserves_authorized_platform_audit() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((pool, root, schema)) = with_db().await? else {
        return Ok(());
    };
    let request = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO audit_log(action, target, before, after, request_id, created_at)
         VALUES ('fixture.legacy', 'legacy-platform-row', '{}', '{}', $1, '2026-11-24T00:00:00Z')",
    )
    .bind(request)
    .execute(&pool)
    .await?;
    sqlx::query(
        "ALTER TABLE audit_log ADD CONSTRAINT fixture_refuse_ledger_read
         CHECK (action <> 'admin.ledger.query')",
    )
    .execute(&pool)
    .await?;
    // A backend failure, and a successful fetch whose read audit fails.
    for ledger_error in [true, false] {
        for platform in [true, false] {
            let (app, _) = app(
                &pool,
                BackendFixture {
                    platform,
                    game: true,
                    request,
                    binding_alarms: false,
                    ledger_error,
                },
            )
            .await?;
            for (lang, unavailable) in [("en", "Unavailable"), ("pl", "Niedostępne")] {
                let path = format!("/admin/console/audit?lang={lang}&request_id={request}");
                let (status, html) = get(&app, &path).await?;
                if platform {
                    assert_eq!(status, StatusCode::OK, "{ledger_error} {lang}");
                    assert!(html.contains("legacy-platform-row"));
                    assert!(html.contains(unavailable), "{ledger_error} {lang}");
                } else {
                    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                    assert!(!html.contains("legacy-platform-row"));
                }
                assert!(!html.contains("verified-ledger-row"));
            }
        }
    }
    let recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM audit_log WHERE action = 'admin.ledger.query')",
    )
    .fetch_one(&pool)
    .await?;
    assert!(!recorded);
    cleanup(pool, root, schema).await
}

#[test]
fn first_admin_bootstrap_audit_displays_only_typed_grant_fields() {
    let action = "rbac.first_admin.bootstrapped";
    let target = Uuid::now_v7().to_string();
    let role = Uuid::now_v7();
    let visible = changes(
        "en",
        action,
        &target,
        &json!({"role": role, "assigned": false}),
        &json!({"role": role, "assigned": true, "unlisted": "hidden"}),
    );
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].before, tr("en", "audit-diff-no"));
    assert_eq!(visible[0].after, tr("en", "audit-diff-yes"));

    let visible = changes(
        "en",
        action,
        &target,
        &Value::Null,
        &json!({"role": role, "assigned": true}),
    );
    assert_eq!(visible.len(), 2);
    assert_eq!(visible[1].after, role.to_string());
    assert!(
        changes(
            "en",
            action,
            &target,
            &Value::Null,
            &json!({"role": "raw", "assigned": "true", "unlisted": "hidden"}),
        )
        .is_empty()
    );
}

#[test]
fn initial_approver_audit_displays_the_requesting_administrator() {
    let target = Uuid::now_v7().to_string();
    let requester = Uuid::now_v7();
    let after = json!({"bootstrap": "second-admin", "requested_by": requester});
    let visible = changes("en", "rbac.role.granted", &target, &Value::Null, &after);
    assert_eq!(
        visible,
        [Change {
            field: tr("en", "audit-field-requested-by"),
            before: "—".into(),
            after: requester.to_string(),
        }]
    );
    for after in [
        json!({"requested_by": requester}),
        json!({"bootstrap": "second-admin", "requested_by": "raw"}),
    ] {
        assert!(changes("en", "rbac.role.granted", &target, &Value::Null, &after).is_empty());
    }
}

#[test]
fn staff_changes_use_typed_case_and_shop_fields() {
    let actor = Uuid::now_v7();
    for lang in ["en", "pl"] {
        for (action, before, after, expected) in [
            (
                "support.ticket_replied",
                json!({"lock_version":1,"status":"open"}),
                json!({"lock_version":2,"status":"waiting_user","body":"private"}),
                2,
            ),
            (
                "support.ticket_assigned",
                json!({}),
                json!({"assigned_to":actor,"assigned_by":"private"}),
                1,
            ),
            (
                "support.enforcement_sanction_revoked",
                json!({"status":"active"}),
                json!({"status":"revoked","public_reason_sha256":"private"}),
                1,
            ),
            (
                "support.enforcement_appeal_submitted",
                json!({"version":1,"status":"none"}),
                json!({"version":2,"status":"requested","outcome":"private"}),
                2,
            ),
            (
                "support.enforcement_appeal_updated",
                json!({"appeal_status":"requested"}),
                json!({"appeal_status":"accepted","moderator_notes":"private"}),
                1,
            ),
            (
                "sanctions.apply_review_approved",
                json!({"revision":1}),
                json!({"revision":2,"authority":"platform_review","kind":"mute"}),
                3,
            ),
            (
                "commerce.denied",
                Value::Null,
                json!({"command":{"kind":"refund"},"details":{"allowed":false,"reason":"private"}}),
                2,
            ),
            (
                "commerce.approved",
                json!({"pending":true}),
                json!({"command":{"kind":"adjust"},"details":{"pending":false,"requested_by":actor,"result":{"coins":-5,"reason_sha256":"private"}}}),
                4,
            ),
        ] {
            let diff = changes(lang, action, "", &before, &after);
            assert_eq!(diff.len(), expected, "{action}: {diff:?}");
            assert!(
                diff.iter()
                    .all(|v| !v.field.is_empty() && !v.after.is_empty() && v.after.len() <= 128)
            );
            assert!(!format!("{diff:?}").contains("private"));
        }
        let malformed = changes(
            lang,
            "commerce.approved",
            "",
            &Value::Null,
            &json!({"command":"private".repeat(2000),"requested_by":"private","coins":1.2,"result":{"days":-4},"pending":"true"}),
        );
        assert_eq!(malformed.len(), 1);
        assert_eq!(malformed[0].after, tr(lang, "audit-diff-unknown"));
    }
}

#[tokio::test]
async fn postgres_shop_decision_diff_reaches_audit_page() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, root, schema) = with_db().await?.ok_or("PostgreSQL required")?;
    let request = Uuid::now_v7();
    let (app, actor) = app(
        &pool,
        BackendFixture {
            platform: true,
            game: false,
            request,
            binding_alarms: false,
            ledger_error: false,
        },
    )
    .await?;
    use crate::commerce::audit_change::{CommerceAudit, ValueDecision};
    let proposer = Uuid::now_v7();
    let (action, target, before, after) = CommerceAudit::ValueDecision {
        id: request,
        target: Uuid::now_v7(),
        proposer,
        change: ValueDecision::WalletApproved {
            coins: 417,
            ledger: Uuid::now_v7(),
        },
    }
    .project();
    let mut tx = pool.begin().await?;
    crate::audit::append(
        &mut tx,
        crate::audit::Entry {
            context: crate::audit::AuditContext {
                actor: Some(actor),
                request_id: request,
            },
            action,
            target: &target.to_string(),
            before,
            after,
        },
    )
    .await?;
    tx.commit().await?;
    for lang in ["pl", "en"] {
        let (status, html) = get(
            &app,
            &format!("/admin/console/audit?lang={lang}&request_id={request}"),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&tr(lang, "audit-field-coins")));
        assert!(html.contains("417") && html.contains(&proposer.to_string()));
        assert!(
            !html.contains("/admin/console/access") && !html.contains("/admin/console/players")
        );
    }
    cleanup(pool, root, schema).await
}
