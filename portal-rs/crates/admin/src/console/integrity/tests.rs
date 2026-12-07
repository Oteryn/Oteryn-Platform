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
    let rules = Rules {
        lang: "pl",
        rules: Vec::new(),
        history: false,
        create_id: Uuid::now_v7(),
        can_write: true,
        csrf: "fixture".into(),
        kinds: KINDS,
        now: OffsetDateTime::UNIX_EPOCH,
    };
    assert!(
        rules
            .render()?
            .contains("Utwórz regułę w trybie obserwacji")
    );
    Ok(())
}

#[tokio::test]
async fn adm2_integrity_off_routes_return_404() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let router = router(Integrity {
        pool,
        enabled: false,
    });
    let id = Uuid::now_v7();
    for (method, path) in [
        ("GET", RULES.into()),
        ("POST", RULES.into()),
        ("GET", format!("{RULES}/{id}")),
        ("POST", format!("{RULES}/{id}")),
        ("POST", format!("{RULES}/{id}/promote")),
        ("POST", format!("{RULES}/{id}/archive")),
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
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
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
    evaluator::evaluate(pool).await?;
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
    evaluator::evaluate(pool).await?;
    evaluator::evaluate(pool).await?;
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
