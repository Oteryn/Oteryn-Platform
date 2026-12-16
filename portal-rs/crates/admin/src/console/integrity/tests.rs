use super::*;
use axum::{
    body::Body,
    http::{Request, header},
    middleware::from_fn_with_state,
};
use oteryn_web::session::{self, SessionLayer};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const CONFIG: &str = "name=Login+volume&kind=login_volume&threshold=1&window_days=1&world=&vocation=&min_level=&max_level=&shadow_days=7";

#[test]
fn adm2_integrity_validates_create_and_edit_input() -> TestResult {
    let form = format!("_csrf=example&{CONFIG}");
    let edit: Edit = serde_urlencoded::from_str(&form)?;
    let (config, days) = edit.config().map_err(|status| status.to_string())?;
    assert_eq!(days, 7);
    assert_eq!(config.threshold, 1.0);
    let edit: Edit = serde_urlencoded::from_str(&format!("{form}&version=2"))?;
    assert_eq!(edit.version, Some(2));
    for (search, invalid) in [
        ("shadow_days=7", "shadow_days=6"),
        ("shadow_days=7", "shadow_days=15"),
        ("window_days=1", "window_days=0"),
        ("threshold=1", "threshold=NaN"),
        ("threshold=1", "threshold=-1"),
        ("min_level=&max_level=", "min_level=100&max_level=99"),
        ("world=", "world=world-a"),
        ("vocation=", "vocation=knight"),
        ("kind=login_volume", "kind=market_price"),
    ] {
        let edit: Edit = serde_urlencoded::from_str(&form.replace(search, invalid))?;
        assert!(matches!(edit.config(), Err(StatusCode::BAD_REQUEST)));
    }
    assert!(serde_urlencoded::from_str::<Edit>(&format!("{form}&unexpected=value")).is_err());
    let version: Version = serde_urlencoded::from_str("_csrf=test&version=2")?;
    assert_eq!(version.version, 2);
    assert!(serde_urlencoded::from_str::<Version>("_csrf=test&version=2&name=changed").is_err());
    assert!(serde_urlencoded::from_str::<Ack>("_csrf=test&version=2").is_err());
    Ok(())
}

#[test]
fn adm2_integrity_promotion_requires_elapsed_shadow_and_current_state() -> TestResult {
    let edit: Edit = serde_urlencoded::from_str(&format!("_csrf=test&{CONFIG}"))?;
    let (config, shadow_days) = edit.config().map_err(|status| status.to_string())?;
    let mut rule = Rule {
        rule_id: Uuid::now_v7(),
        version: 1,
        config: sqlx::types::Json(config),
        created_at: OffsetDateTime::UNIX_EPOCH,
        shadow_days,
        promoted_at: None,
        archived_at: None,
    };
    let due = rule.shadow_until();
    assert!(!rule.promotable(due - time::Duration::nanoseconds(1)));
    assert!(rule.promotable(due));
    rule.promoted_at = Some(due);
    assert!(!rule.promotable(due));
    rule.promoted_at = None;
    rule.archived_at = Some(due);
    assert!(!rule.promotable(due));
    Ok(())
}

#[test]
fn adm2_integrity_only_active_hits_are_visible_alerts() {
    let mut evaluation = Evaluation {
        id: Uuid::now_v7(),
        name: "Fixture".into(),
        version: 1,
        window_start: OffsetDateTime::UNIX_EPOCH,
        mode: "shadow".into(),
        status: "hit".into(),
        hit_count: 1,
        acknowledged_at: None,
        evaluated_at: OffsetDateTime::UNIX_EPOCH,
    };
    assert!(!evaluation.is_alert());
    evaluation.mode = "active".into();
    assert!(evaluation.is_alert());
    evaluation.status = "no_data".into();
    evaluation.hit_count = 0;
    assert!(!evaluation.is_alert());
}

#[test]
fn adm2_integrity_alert_renders_case_form_for_the_active_hit() -> TestResult {
    let id = Uuid::now_v7();
    let mut view = Alerts {
        lang: "en",
        alerts: vec![Evaluation {
            id,
            name: "Fixture".into(),
            version: 1,
            window_start: OffsetDateTime::UNIX_EPOCH,
            mode: "active".into(),
            status: "hit".into(),
            hit_count: 1,
            acknowledged_at: None,
            evaluated_at: OffsetDateTime::UNIX_EPOCH,
        }],
        shadow: Vec::new(),
        observations: Vec::new(),
        can_write: true,
        can_open_case: true,
        csrf: "fixture".into(),
    };
    let html = view.render()?;
    assert!(html.contains(r#"method="post" action="/console/integrity""#));
    assert!(html.contains(&format!(r#"name="alert_id" value="{id}""#)));
    view.lang = "pl";
    assert!(view.render()?.contains("Otwórz sprawę"));
    view.can_open_case = false;
    assert!(!view.render()?.contains(r#"name="alert_id""#));
    let mut rules = Rules {
        lang: "pl",
        rules: Vec::new(),
        history: false,
        create_id: Uuid::now_v7(),
        can_write: true,
        csrf: "fixture".into(),
        kinds: kinds(false),
        flags: false,
        now: OffsetDateTime::UNIX_EPOCH,
    };
    let html = rules.render()?;
    assert!(html.contains("Utwórz regułę w trybie obserwacji"));
    assert!(!html.contains(r#"value="account_logins""#));
    assert!(!html.contains("/console/integrity/flags"));
    rules.kinds = kinds(true);
    rules.flags = true;
    for lang in ["pl", "en"] {
        rules.lang = lang;
        let html = rules.render()?;
        assert!(html.contains(r#"value="account_logins""#));
        assert!(html.contains(&format!("/console/integrity/flags?lang={lang}")));
    }
    Ok(())
}

#[tokio::test]
async fn adm2_integrity_off_routes_return_404() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let router = router(Integrity {
        pool,
        enabled: false,
        flags: false,
    });
    let id = Uuid::now_v7();
    for (method, path) in [
        ("GET", RULES.into()),
        ("POST", RULES.into()),
        ("GET", format!("{RULES}/{id}")),
        ("POST", format!("{RULES}/{id}")),
        ("POST", format!("{RULES}/{id}/promote")),
        ("POST", format!("{RULES}/{id}/archive")),
        ("POST", format!("{RULES}/{id}/demote")),
        ("GET", ALERTS.into()),
        ("POST", format!("{ALERTS}/{id}")),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    Ok(())
}

// Separate from the light test filter. Uses the same isolated migration and session
// middleware as other PostgreSQL console tests.
#[tokio::test]
async fn postgres_integrity_routes_audit_and_worker() -> TestResult {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("integrity_test_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    let outcome = exercise(&pool).await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    outcome
}

async fn staff(pool: &PgPool, token: &str, roles: &[&str]) -> TestResult<CheckContext> {
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES($1,'test-only','active',clock_timestamp(),'en') RETURNING id",
    )
    .bind(format!("{}@example.invalid", Uuid::now_v7()))
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=ANY($2)",
    )
    .bind(account)
    .bind(roles)
    .execute(pool)
    .await?;
    let session_hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
    let grant = format!("grant-{account}");
    let grant_hash: [u8; 32] = Sha256::digest(grant.as_bytes()).into();
    sqlx::query(
        "WITH m AS (INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true) RETURNING generation)
         INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
         SELECT $3,$1,generation,sha256(convert_to('test-only','UTF8')),'grant',clock_timestamp()+interval '1 hour' FROM m",
    ).bind(account).bind([0u8; 32].as_slice()).bind(grant_hash.as_slice()).execute(pool).await?;
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,data,authorization_generation)
         SELECT $2,id,'integrity-test',repeat('a',64),clock_timestamp()+interval '1 hour',clock_timestamp()+interval '1 hour',
         jsonb_build_object('mfa_grant',$3::text),native_security_generation FROM accounts WHERE id=$1",
    ).bind(account).bind(session_hash.as_slice()).bind(grant).execute(pool).await?;
    Ok(CheckContext {
        account,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(rbac::SessionProof {
            session_hash,
            grant_hash,
        }),
    })
}

async fn request(
    app: &Router,
    token: &str,
    path: &str,
    form: Option<&str>,
) -> TestResult<StatusCode> {
    let mut request = Request::builder()
        .uri(path)
        .header(header::COOKIE, format!("{}={token}", session::COOKIE_NAME));
    let body = if let Some(form) = form {
        request = request
            .method("POST")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        Body::from(format!("_csrf={}&{form}", "a".repeat(64)))
    } else {
        Body::empty()
    };
    Ok(app.clone().oneshot(request.body(body)?).await?.status())
}

fn app(pool: &PgPool, actor: CheckContext) -> Router {
    router(Integrity {
        pool: pool.clone(),
        enabled: true,
        flags: false,
    })
    .layer(Extension(actor))
    .layer(from_fn_with_state(
        SessionLayer::new(pool.clone()),
        session::middleware,
    ))
}

async fn exercise(pool: &PgPool) -> TestResult {
    oteryn_db::migrate(pool).await?;
    let token = "e".repeat(64);
    let actor = staff(pool, &token, &["platform_admin", "game_analyst"]).await?;
    let app = app(pool, actor);
    assert_eq!(request(&app, &token, RULES, None).await?, StatusCode::OK);
    let create = format!("{CONFIG}&create_id={}", Uuid::now_v7());
    assert_eq!(
        request(
            &app,
            &token,
            RULES,
            Some(&create.replace("threshold=1", "threshold=-1"))
        )
        .await?,
        StatusCode::BAD_REQUEST
    );
    for _ in 0..2 {
        assert_eq!(
            request(&app, &token, RULES, Some(&create)).await?,
            StatusCode::SEE_OTHER
        );
    }
    let rule: Uuid = sqlx::query_scalar(
        "SELECT rule_id FROM admin_integrity_rule_versions WHERE config->>'kind'='login_volume'",
    )
    .fetch_one(pool)
    .await?;
    let detail = format!("{RULES}/{rule}");
    let promote = format!("{detail}/promote");
    let archive = format!("{detail}/archive");
    assert_eq!(request(&app, &token, &detail, None).await?, StatusCode::OK);
    assert_eq!(
        request(&app, &token, &promote, Some("version=1")).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(
        request(&app, &token, &detail, Some(&format!("{CONFIG}&version=1"))).await?,
        StatusCode::CONFLICT
    );
    let edit = CONFIG.replace("threshold=1", "threshold=2");
    assert_eq!(
        request(&app, &token, &detail, Some(&format!("{edit}&version=1"))).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        request(&app, &token, &detail, Some(&format!("{edit}&version=1"))).await?,
        StatusCode::CONFLICT
    );
    sqlx::query("UPDATE admin_integrity_rule_versions SET created_at=clock_timestamp()-interval '8 days' WHERE rule_id=$1 AND version=2")
        .bind(rule).execute(pool).await?;
    sqlx::query("INSERT INTO security_events(account_id,kind) SELECT $1,'login_succeeded' FROM generate_series(1,3)")
        .bind(actor.account).execute(pool).await?;
    evaluator::evaluate(pool, false).await?;
    let shadow: Uuid = sqlx::query_scalar("SELECT id FROM admin_integrity_evaluations WHERE rule_id=$1 AND mode='shadow' AND status='hit'")
        .bind(rule).fetch_one(pool).await?;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM admin_integrity_evaluations WHERE mode='active' AND status='hit'",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(count, 0);
    let no_data: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_integrity_evaluations WHERE mode='shadow' AND status='no_data' AND hit_count=0")
        .fetch_one(pool).await?;
    let commands_issued: i64 =
        sqlx::query_scalar("SELECT count(*) FROM admin_control_requests WHERE kind='command'")
            .fetch_one(pool)
            .await?;
    assert_eq!(commands_issued, 0);
    assert_eq!(no_data, 3);
    assert_eq!(
        request(&app, &token, &format!("{ALERTS}/{shadow}"), Some("")).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(
        request(&app, &token, &promote, Some("version=2")).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        request(&app, &token, &promote, Some("version=2")).await?,
        StatusCode::CONFLICT
    );
    sqlx::query("INSERT INTO security_events(account_id,kind) SELECT $1,'login_succeeded' FROM generate_series(1,3)")
        .bind(actor.account).execute(pool).await?;
    evaluator::evaluate(pool, false).await?;
    evaluator::evaluate(pool, false).await?;
    let active: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM admin_integrity_evaluations WHERE rule_id=$1 AND mode='active' AND status='hit'")
        .bind(rule).fetch_all(pool).await?;
    assert_eq!(active.len(), 1);
    let ack = format!("{ALERTS}/{}", active[0]);
    assert_eq!(
        request(&app, &token, &ack, Some("")).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        request(&app, &token, &ack, Some("")).await?,
        StatusCode::CONFLICT
    );
    assert_eq!(request(&app, &token, ALERTS, None).await?, StatusCode::OK);
    assert_eq!(
        request(&app, &token, &archive, Some("version=2")).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        request(&app, &token, &archive, Some("version=2")).await?,
        StatusCode::CONFLICT
    );
    let actions: Vec<String> = sqlx::query_scalar("SELECT split_part(action,'.',3) FROM audit_log WHERE actor=$1 AND action LIKE 'console.integrity.%' ORDER BY action")
        .bind(actor.account).fetch_all(pool).await?;
    assert_eq!(
        actions,
        [
            "alert_acknowledged",
            "alerts_viewed",
            "rule_archived",
            "rule_created",
            "rule_edited",
            "rule_promoted",
            "rules_viewed",
            "rules_viewed",
        ]
    );
    let viewer_token = "f".repeat(64);
    let viewer = staff(pool, &viewer_token, &["game_viewer"]).await?;
    let viewer_app = router(Integrity {
        pool: pool.clone(),
        enabled: true,
        flags: false,
    })
    .layer(Extension(viewer))
    .layer(from_fn_with_state(
        SessionLayer::new(pool.clone()),
        session::middleware,
    ));
    assert_eq!(
        request(&viewer_app, &viewer_token, RULES, None).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&viewer_app, &viewer_token, RULES, Some(CONFIG)).await?,
        StatusCode::FORBIDDEN
    );
    postgres_command_list_views_are_audited(pool, actor).await?;
    Ok(())
}

async fn postgres_command_list_views_are_audited(pool: &PgPool, actor: CheckContext) -> TestResult {
    use crate::control::{self, commands::Commands};
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_operator'")
        .bind(actor.account).execute(pool).await?;
    let store = control::Store::new(pool.clone(), control::Config { enabled: true });
    let commands = Commands::new(pool.clone(), store, None, true);
    let app = Router::new()
        .route(
            "/console/commands/history",
            get(super::super::command_history::page),
        )
        .with_state(commands)
        .layer(Extension(actor));
    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(Request::get("/console/commands/history?lang=en").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='console.command.history_viewed'",
    )
    .bind(actor.account)
    .fetch_one(pool)
    .await?;
    assert_eq!(events, 2);
    Ok(())
}

const ACCOUNT_RULE: &str = "name=Account+logins&kind=account_logins&threshold=2&window_days=1&world=&vocation=&min_level=&max_level=&shadow_days=7";

/// Wallet audit adapter for the fixture's own funding adjustment.
struct FundingAudit;

impl oteryn_wallet::AuditHook for FundingAudit {
    async fn adjustment(
        &self,
        _: &mut sqlx::PgConnection,
        _: &oteryn_wallet::AdjustmentAudit,
    ) -> bool {
        true
    }
}

// Owner decision 2026-12-16: an active rule only flags the account.
#[tokio::test]
async fn postgres_integrity_active_rule_only_flags_account() -> TestResult {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("integrity_flags_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    let outcome = exercise_flags(&pool).await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    outcome
}

fn flag_app(pool: &PgPool, actor: CheckContext, flags: bool) -> Router {
    router(Integrity {
        pool: pool.clone(),
        enabled: true,
        flags,
    })
    .merge(super::super::integrity::flags_test_router(
        pool.clone(),
        flags,
    ))
    .layer(Extension(actor))
    .layer(from_fn_with_state(
        SessionLayer::new(pool.clone()),
        session::middleware,
    ))
}

async fn page_body(app: &Router, token: &str, path: &str) -> TestResult<(StatusCode, String)> {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header(header::COOKIE, format!("{}={token}", session::COOKIE_NAME))
                .body(Body::empty())?,
        )
        .await?;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    Ok((status, String::from_utf8(bytes.to_vec())?))
}

async fn post_status(
    app: &Router,
    token: &str,
    path: &str,
    form: &str,
) -> TestResult<(StatusCode, Option<String>)> {
    let response = app
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::COOKIE, format!("{}={token}", session::COOKIE_NAME))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={}&{form}", "a".repeat(64))))?,
        )
        .await?;
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    Ok((response.status(), location))
}

async fn login_events(pool: &PgPool, account: Uuid, count: i32) -> TestResult {
    sqlx::query("INSERT INTO security_events(account_id,kind) SELECT $1,'login_succeeded' FROM generate_series(1,$2)")
        .bind(account).bind(count).execute(pool).await?;
    Ok(())
}

async fn flag_count(pool: &PgPool) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM admin_integrity_account_flags")
            .fetch_one(pool)
            .await?,
    )
}

type AccountState = (String, i64, bool, Option<OffsetDateTime>, String);

async fn account_state(pool: &PgPool, account: Uuid) -> TestResult<(AccountState, i64)> {
    let state: AccountState = sqlx::query_as(
        "SELECT status,native_security_generation,login_mfa_required,email_verified_at,password_hash
         FROM accounts WHERE id=$1",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(account)
        .fetch_one(pool)
        .await?;
    Ok((state, sessions))
}

async fn exercise_flags(pool: &PgPool) -> TestResult {
    oteryn_db::migrate(pool).await?;
    let token = "c".repeat(64);
    let actor = staff(pool, &token, &["platform_admin", "game_analyst"]).await?;
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('integrity_flags_test') RETURNING id")
            .fetch_one(pool)
            .await?;
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,$2)")
        .bind(role)
        .bind(super::super::integrity::MANAGE.as_str())
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(actor.account)
        .bind(role)
        .execute(pool)
        .await?;
    let on = flag_app(pool, actor, true);
    let off = flag_app(pool, actor, false);

    // A player account with a real password and a live session.
    let email = format!("{}@example.invalid", Uuid::now_v7());
    let password = "correct horse battery staple";
    let hash = oteryn_identity::password::hash(password)?;
    let player: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES($1,$2,'active',clock_timestamp(),'en') RETURNING id",
    )
    .bind(&email)
    .bind(&hash)
    .fetch_one(pool)
    .await?;
    let player_session: [u8; 32] = Sha256::digest(b"integrity-flag-player").into();
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,data,authorization_generation)
         SELECT $2,id,'integrity-flag-player',repeat('d',64),clock_timestamp()+interval '1 hour',clock_timestamp()+interval '1 hour','{}'::jsonb,native_security_generation FROM accounts WHERE id=$1",
    ).bind(player).bind(player_session.as_slice()).execute(pool).await?;
    let before = account_state(pool, player).await?;
    assert_eq!(before.1, 1);

    // Flag off: the account kind, demotion and the flag pages are not offered.
    let create = format!("{ACCOUNT_RULE}&create_id={}", Uuid::now_v7());
    assert_eq!(
        request(&off, &token, RULES, Some(&create)).await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        request(&off, &token, "/console/integrity/flags", None).await?,
        StatusCode::NOT_FOUND
    );
    // Bad input with the flag on: a world scope is not valid for Platform logins.
    let create = format!("{ACCOUNT_RULE}&create_id={}", Uuid::now_v7());
    assert_eq!(
        request(
            &on,
            &token,
            RULES,
            Some(&create.replace("world=", "world=world-a"))
        )
        .await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        request(&on, &token, RULES, Some(&create)).await?,
        StatusCode::SEE_OTHER
    );
    let rule: Uuid = sqlx::query_scalar(
        "SELECT rule_id FROM admin_integrity_rule_versions WHERE config->>'kind'='account_logins'",
    )
    .fetch_one(pool)
    .await?;
    let detail = format!("{RULES}/{rule}");
    let promote = format!("{detail}/promote");
    let demote = format!("{detail}/demote");

    // Shadow mode never flags.
    login_events(pool, player, 3).await?;
    login_events(pool, actor.account, 1).await?;
    evaluator::evaluate(pool, true).await?;
    let shadow_hits: i32 = sqlx::query_scalar(
        "SELECT hit_count FROM admin_integrity_evaluations WHERE rule_id=$1 AND mode='shadow' AND status='hit'",
    )
    .bind(rule)
    .fetch_one(pool)
    .await?;
    assert_eq!(shadow_hits, 1);
    assert_eq!(flag_count(pool).await?, 0);
    assert_eq!(
        request(&on, &token, &demote, Some("version=1")).await?,
        StatusCode::CONFLICT
    );

    sqlx::query("UPDATE admin_integrity_rule_versions SET created_at=clock_timestamp()-interval '8 days' WHERE rule_id=$1")
        .bind(rule).execute(pool).await?;
    assert_eq!(
        request(&on, &token, &promote, Some("version=1")).await?,
        StatusCode::SEE_OTHER
    );
    login_events(pool, player, 3).await?;
    login_events(pool, actor.account, 1).await?;
    // Active rule with the flag off: the alert is recorded, no account is flagged.
    evaluator::evaluate(pool, false).await?;
    assert_eq!(flag_count(pool).await?, 0);
    // Flag on, evaluated twice: one flag for the player only.
    evaluator::evaluate(pool, true).await?;
    evaluator::evaluate(pool, true).await?;
    let flags: Vec<(Uuid, Uuid, i32, Uuid, OffsetDateTime)> = sqlx::query_as(
        "SELECT id,account_id,version,evaluation_id,window_start FROM admin_integrity_account_flags",
    )
    .fetch_all(pool)
    .await?;
    assert_eq!(flags.len(), 1);
    let (flag, flagged, version, evidence, window) = flags[0];
    assert_eq!((flagged, version), (player, 1));
    let (evaluation, evaluation_window): (Uuid, OffsetDateTime) = sqlx::query_as(
        "SELECT id,window_start FROM admin_integrity_evaluations WHERE rule_id=$1 AND mode='active' AND status='hit'",
    )
    .bind(rule)
    .fetch_one(pool)
    .await?;
    assert_eq!((evidence, window), (evaluation, evaluation_window));

    // The flag changes nothing: same account and session rows, login and purchase work.
    assert_eq!(account_state(pool, player).await?, before);
    let login = oteryn_identity::login::authenticate(
        pool,
        oteryn_identity::login::Credentials {
            email: email.clone(),
            password: password.into(),
        },
    )
    .await?;
    assert_eq!(login, Some(player));
    let wallet = oteryn_wallet::Ledger::new(
        pool.clone(),
        oteryn_wallet::WalletFlags { enabled: true },
        oteryn_wallet::wire::DatabasePolicy,
        oteryn_wallet::wire::DatabasePolicy,
        FundingAudit,
    );
    wallet
        .adjust(
            Uuid::now_v7(),
            player,
            10,
            actor.account,
            "Integrity flag fixture",
        )
        .await?;
    let purchase = Uuid::now_v7();
    wallet.reserve(purchase, player, 7).await?;
    wallet.capture(Uuid::now_v7(), player, purchase).await?;
    assert_eq!(wallet.balance(player).await?.available, 3);

    // Staff see the flag on the flags page and the account badge.
    let (status, html) = page_body(
        &on,
        &token,
        &format!("/console/integrity/flags?account={player}&lang=pl"),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(&flag.to_string()) && html.contains(&evaluation.to_string()));
    assert!(html.contains("Zdejmij oznaczenie"));
    assert_eq!(
        super::super::integrity::test_flag_badge(pool, actor, player, true).await,
        Ok(true)
    );
    assert_eq!(
        super::super::integrity::test_flag_badge(pool, actor, player, false).await,
        Err(StatusCode::NOT_FOUND)
    );

    // Clearing: refusal without the permission, bad input, success, replay, repeat.
    let clear = format!("/console/integrity/flags/{flag}?lang=en");
    let viewer_token = "9".repeat(64);
    let viewer = staff(pool, &viewer_token, &["game_viewer"]).await?;
    let viewer_app = flag_app(pool, viewer, true);
    let submission = Uuid::now_v7();
    let form = format!("submission={submission}&reason=Reviewed%2C+legitimate+play");
    assert_eq!(
        post_status(&viewer_app, &viewer_token, &clear, &form)
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_status(&viewer_app, &viewer_token, &demote, "version=1")
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    for invalid in [
        format!("submission={}&reason=+", Uuid::now_v7()),
        format!("submission={}&reason={}", Uuid::now_v7(), "x".repeat(2001)),
    ] {
        assert_eq!(
            post_status(&on, &token, &clear, &invalid).await?.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        post_status(
            &on,
            &token,
            &clear,
            &format!("submission={}", Uuid::now_v7())
        )
        .await?
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        post_status(
            &on,
            &token,
            &format!("/console/integrity/flags/{}", Uuid::now_v7()),
            &format!("submission={}&reason=Missing", Uuid::now_v7())
        )
        .await?
        .0,
        StatusCode::NOT_FOUND
    );
    let first = post_status(&on, &token, &clear, &form).await?;
    assert_eq!(first.0, StatusCode::SEE_OTHER);
    assert_eq!(first.1.as_deref(), Some("/console/integrity/flags?lang=en"));
    assert_eq!(post_status(&on, &token, &clear, &form).await?, first);
    assert_eq!(
        post_status(
            &on,
            &token,
            &clear,
            &format!("submission={}&reason=Again", Uuid::now_v7())
        )
        .await?
        .0,
        StatusCode::CONFLICT
    );
    let cleared: (Option<Uuid>, Option<String>) = sqlx::query_as(
        "SELECT cleared_by,cleared_reason FROM admin_integrity_account_flags WHERE id=$1",
    )
    .bind(flag)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        cleared,
        (
            Some(actor.account),
            Some("Reviewed, legitimate play".into())
        )
    );
    let audited: Vec<(String, Value)> = sqlx::query_as(
        "SELECT target,after FROM audit_log WHERE actor=$1 AND action='console.integrity.flag.cleared'",
    )
    .bind(actor.account)
    .fetch_all(pool)
    .await?;
    assert_eq!(
        audited,
        [(
            format!("account:{player}"),
            json!({"flag_id":flag,"reason":"Reviewed, legitimate play"})
        )]
    );
    assert_eq!(
        super::super::integrity::test_flag_badge(pool, actor, player, true).await,
        Ok(false)
    );
    // A later evaluation of the same window keeps the cleared flag cleared.
    evaluator::evaluate(pool, true).await?;
    assert_eq!(flag_count(pool).await?, 1);

    // Back to shadow and active again: audited, no duplicate flag for the window.
    assert_eq!(
        request(&off, &token, &demote, Some("version=1")).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        request(&on, &token, &demote, Some("version=1")).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        request(&on, &token, &demote, Some("version=1")).await?,
        StatusCode::CONFLICT
    );
    login_events(pool, player, 3).await?;
    evaluator::evaluate(pool, true).await?;
    assert_eq!(flag_count(pool).await?, 1);
    assert_eq!(
        request(&on, &token, &promote, Some("version=1")).await?,
        StatusCode::SEE_OTHER
    );
    login_events(pool, player, 3).await?;
    evaluator::evaluate(pool, true).await?;
    assert_eq!(flag_count(pool).await?, 1);
    let lifecycle: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_log WHERE actor=$1 AND target=$2 AND action IN
         ('console.integrity.rule_promoted','console.integrity.rule_demoted') ORDER BY id",
    )
    .bind(actor.account)
    .bind(rule.to_string())
    .fetch_all(pool)
    .await?;
    assert_eq!(
        lifecycle,
        [
            "console.integrity.rule_promoted",
            "console.integrity.rule_demoted",
            "console.integrity.rule_promoted",
        ]
    );
    assert_eq!(account_state(pool, player).await?, before);

    // More qualifying accounts than one evaluation names: later evaluations of
    // the same window flag the accounts the first batch left out.
    let crowd: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale)
         SELECT 'crowd-'||n||'-'||$1||'@example.invalid',$2,'active','en' FROM generate_series(1,150) n
         RETURNING id",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(&hash)
    .fetch_all(pool)
    .await?;
    for account in &crowd {
        login_events(pool, *account, 3).await?;
    }
    evaluator::evaluate(pool, true).await?;
    assert_eq!(flag_count(pool).await?, 101);
    evaluator::evaluate(pool, true).await?;
    assert_eq!(flag_count(pool).await?, 151);
    evaluator::evaluate(pool, true).await?;
    assert_eq!(flag_count(pool).await?, 151);
    let unflagged: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM unnest($1::uuid[]) account WHERE NOT EXISTS
         (SELECT 1 FROM admin_integrity_account_flags f WHERE f.account_id=account)",
    )
    .bind(&crowd)
    .fetch_one(pool)
    .await?;
    assert_eq!(unflagged, 0);
    Ok(())
}
