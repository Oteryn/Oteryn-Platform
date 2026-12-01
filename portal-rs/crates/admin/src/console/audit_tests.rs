use super::*;
use crate::{
    console::access::{AccessSnapshot, Flags, PendingBackend, Policy, router},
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
}

impl Backend for BackendFixture {
    async fn permitted(&self, _: CheckContext, permission: &'static str) -> bool {
        match permission {
            "audit.view" => self.platform,
            "game.audit.read" => self.game,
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
        Ok(Some(LedgerSnapshot {
            query_id: self.request,
            next_cursor: None,
            rows: vec![LedgerRow {
                request_id: self.request,
                ledger_id: "verified-ledger-row".into(),
                admin: actor.account.to_string(),
                operation: "rbac.role.granted".into(),
                target: LedgerTarget {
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

    async fn policy(&self, actor: CheckContext) -> Result<Option<Vec<Policy>>, Error> {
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
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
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
        },
    )
    .await?;
    let (status, html) = get(&app, "/admin/console/audit?lang=pl").await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("target_kind"));
    assert!(!html.contains("Starsze wpisy gry"));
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
    cleanup(pool, root, schema).await
}

#[tokio::test]
async fn postgres_platform_audit_diff_and_game_ledger_permissions() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((pool, root, schema)) = with_db().await? else {
        return Ok(());
    };
    let request = Uuid::now_v7();
    for (platform, game) in [(true, false), (true, true), (false, true), (false, false)] {
        let (app, actor) = app(
            &pool,
            BackendFixture {
                platform,
                game,
                request,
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
            html.matches("assigned: false → true").count(),
            usize::from(platform)
        );
        assert_eq!(html.contains("verified-ledger-row"), game);
        assert_eq!(
            html.contains(&format!("{request} · verified-ledger-row")),
            game
        );
        assert!(!html.contains("fixture-blocked-"));
        assert!(!html.contains("reset_token"));
        assert!(!html.contains("fixture & target"));
    }
    cleanup(pool, root, schema).await
}
