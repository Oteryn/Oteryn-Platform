use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const ROUTES: &[(&str, &str, &str)] = &[
    (
        "/admin/operations/statistics",
        "days=1",
        "Account registrations",
    ),
    ("/admin/operations/rate-limits", "", "identity-login"),
    (
        "/admin/operations/rate-limits.csv",
        "",
        "saturated_key_windows_last_hour",
    ),
    ("/admin/operations/flags", "", "OTERYN_ADMIN_PANEL"),
    ("/admin/operations/health", "", "Worker jobs due"),
];

async fn send(app: Router, path: &str, query: &str) -> TestResult<Response> {
    send_language(app, path, query, "en").await
}

async fn send_language(app: Router, path: &str, query: &str, lang: &str) -> TestResult<Response> {
    Ok(app
        .oneshot(
            Request::builder()
                .uri(format!("{path}?{query}"))
                .header(header::HOST, "staff.test")
                .header(header::ACCEPT_LANGUAGE, lang)
                .body(Body::empty())?,
        )
        .await?)
}

#[tokio::test]
async fn reads_success_and_bad_input() -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Set PORTAL_TEST_DATABASE_URL to run operations database tests");
        return Ok(());
    };
    let root = PgPool::connect(&url).await?;
    let name = format!("operations_test_{}", uuid::Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&root)
        .await?;
    let options: sqlx::postgres::PgConnectOptions = url.parse()?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_with(options.database(&name))
        .await?;
    oteryn_db::MIGRATOR.run_to(20261202101200, &pool).await?;
    sqlx::query(
        "WITH history AS (
           INSERT INTO accounts(email, password_hash, locale, created_at)
           SELECT $1 || n || '@statistics.example.test', 'non-loginable-fixture', 'en',
                  date_trunc('day', statement_timestamp(), 'UTC') - n * interval '1 day'
           FROM generate_series(0, 2048) AS n
           RETURNING id, created_at
         )
         INSERT INTO security_events(account_id, kind, created_at)
         SELECT id, 'login_succeeded', created_at FROM history",
    )
    .bind(uuid::Uuid::now_v7().to_string())
    .execute(&pool)
    .await?;
    // A failed concurrent build leaves an invalid index. A successful build
    // may also have completed just before its migration receipt was recorded.
    let failed = sqlx::query(
        "CREATE UNIQUE INDEX CONCURRENTLY accounts_operations_created_at
         ON accounts ((created_at IS NOT NULL))",
    )
    .execute(&pool)
    .await
    .err()
    .ok_or("duplicate values interrupt concurrent build")?;
    assert_eq!(
        failed
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("23505")
    );
    let invalid: bool = sqlx::query_scalar(
        "SELECT NOT indisvalid FROM pg_index WHERE indexrelid = 'accounts_operations_created_at'::regclass",
    )
    .fetch_one(&pool)
    .await
    ?;
    assert!(invalid);
    let refused = oteryn_db::migrate(&pool)
        .await
        .err()
        .ok_or("wrong index definition was accepted")?;
    assert!(
        refused
            .to_string()
            .contains("accounts_operations_created_at has a different definition")
    );
    let unchanged: bool = sqlx::query_scalar(
        "SELECT NOT indisvalid AND NOT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version=20261202101300)
         FROM pg_index WHERE indexrelid='accounts_operations_created_at'::regclass",
    ).fetch_one(&pool).await?;
    assert!(unchanged);
    sqlx::raw_sql(
        "DROP INDEX accounts_operations_created_at;
        CREATE INDEX accounts_operations_created_at ON accounts (created_at);",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "CREATE INDEX CONCURRENTLY security_events_operations_login_created_at
         ON security_events (created_at) WHERE kind = 'login_succeeded'",
    )
    .execute(&pool)
    .await?;
    let before_recovery: Vec<i64> = sqlx::query_scalar(
        "SELECT oid::bigint FROM pg_class WHERE relname IN ('accounts_operations_created_at', 'security_events_operations_login_created_at') ORDER BY relname",
    ).fetch_all(&pool).await?;
    tokio::time::timeout(Duration::from_secs(15), async {
        tokio::try_join!(oteryn_db::migrate(&pool), oteryn_db::migrate(&pool))
    })
    .await??;
    let recovered: Vec<i64> = sqlx::query_scalar(
        "SELECT oid::bigint FROM pg_class WHERE relname IN ('accounts_operations_created_at', 'security_events_operations_login_created_at') ORDER BY relname",
    ).fetch_all(&pool).await?;
    assert_eq!(before_recovery.len(), 2);
    assert_eq!(recovered, before_recovery);
    refresh_statistics(&pool).await?;
    sqlx::raw_sql("ANALYZE accounts; ANALYZE security_events")
        .execute(&pool)
        .await?;
    let mut tx = read_transaction(&pool, Instant::now() + READ_BUDGET).await?;
    let timeout: i32 = sqlx::query_scalar(
        "SELECT setting::integer FROM pg_settings WHERE name = 'statement_timeout'",
    )
    .fetch_one(&mut *tx)
    .await?;
    assert!((1..=2500).contains(&timeout));
    let plan =
        sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!("EXPLAIN {STATISTICS_SQL}")))
            .bind(1_i32)
            .fetch_all(&mut *tx)
            .await?;
    for index in [
        "accounts_operations_created_at",
        "security_events_operations_login_created_at",
    ] {
        let conditions = plan
            .iter()
            .skip_while(|line| !line.contains(index))
            .nth(1)
            .ok_or_else(|| format!("{index} missing from one-day plan: {plan:#?}"))?;
        assert!(
            conditions.contains("Index Cond:")
                && conditions.contains("created_at >=")
                && conditions.contains("created_at <="),
            "{index}: {conditions}"
        );
    }
    tx.commit().await?;
    let mut lock = pool.begin().await?;
    sqlx::query("LOCK TABLE accounts IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await?;
    // A shorter remaining budget models time already spent waiting for a pool
    // connection. PostgreSQL must cancel the blocked statement within that budget.
    let mut reader = read_transaction(&pool, Instant::now() + Duration::from_millis(500)).await?;
    let timeout: i32 = sqlx::query_scalar(
        "SELECT setting::integer FROM pg_settings WHERE name = 'statement_timeout'",
    )
    .fetch_one(&mut *reader)
    .await?;
    assert!((1..=500).contains(&timeout));
    let blocked = sqlx::query(STATISTICS_SQL)
        .bind(1_i32)
        .fetch_all(&mut *reader)
        .await
        .err()
        .ok_or("PostgreSQL cancels a blocked statistics statement")?;
    assert_eq!(
        blocked
            .as_database_error()
            .and_then(|e| e.code())
            .as_deref(),
        Some("57014")
    );
    reader.rollback().await?;
    let statistics_app = Router::new()
        .route(ROUTES[0].0, get(statistics))
        .with_state(pool.clone())
        .layer(Extension(StatisticsSlots::new()));
    let response = send(statistics_app, ROUTES[0].0, "days=30").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let content = to_bytes(response.into_body(), 256 * 1024).await?;
    let html = String::from_utf8_lossy(&content);
    assert_eq!(html.matches("<tr><th scope=\"row\"").count(), 30);
    assert_eq!(html.matches("<td>1</td><td>1</td>").count(), 30);
    assert!(html.contains("Last updated"));
    lock.rollback().await?;
    let account = uuid::Uuid::now_v7();
    let source = std::net::Ipv6Addr::from(account.as_u128());
    let mut keys = oteryn_web::ratelimit::Keys::source(source.into());
    keys.account = Some(account.to_string());
    let limiter = oteryn_web::ratelimit::RateLimiter::new(pool.clone());
    let policy = NamedPolicy::IdentityTermination;
    let saturated = |rows: Rows| {
        rows.into_iter()
            .find(|row| row[0] == policy.name())
            .and_then(|row| row[3].parse::<i64>().ok())
            .ok_or("numeric counter for the policy")
    };
    let before = saturated(
        rate_rows(&pool, false)
            .await
            .map_err(|status| status.to_string())?,
    )?;
    for _ in 0..policy.limit() + 2 {
        // Extra denied charges must still contribute only one saturated window.
        let _ = limiter.check(policy, std::slice::from_ref(&keys)).await;
    }
    let rate = rate_rows(&pool, false)
        .await
        .map_err(|status| status.to_string())?;
    assert_eq!(saturated(rate)?, before + 1);
    sqlx::query("UPDATE registration_abuse_policy SET attempt_limit=5,challenge_limit=3,rate_window_seconds=120 WHERE singleton")
        .execute(&pool).await?;
    sqlx::query("INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count,limit_threshold,denied) VALUES
        ('identity-registration-attempt',decode(repeat('01',32),'hex'),now()-interval '4 minutes',3,2,true),
        ('identity-registration-attempt',decode(repeat('02',32),'hex'),now()-interval '3 minutes',3,3,false),
        ('identity-registration-attempt',decode(repeat('03',32),'hex'),now()-interval '2 minutes',3,2,false)")
        .execute(&pool).await?;
    let registration_rows = rate_rows(&pool, false).await.map_err(|s| s.to_string())?;
    assert!(
        registration_rows.contains(
            &["identity-registration-attempt", "5", "120", "1"]
                .map(str::to_owned)
                .to_vec()
        )
    );
    assert!(
        registration_rows.contains(
            &["identity-registration-challenge", "3", "120", "0"]
                .map(str::to_owned)
                .to_vec()
        )
    );
    sqlx::query(
        "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
         SELECT name, sha256(uuid_send(uuidv7())),
                date_trunc('minute', statement_timestamp()) - interval '1 minute', count
         FROM (VALUES ('downloads-publish', 10), ('downloads-publish', 11),
                      ('audit-evidence-export', 5), ('audit-evidence-export', 6)) AS quota(name, count)",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO outbox(kind, payload, idempotency_key, state, attempts, max_attempts, last_error)
         VALUES ('fixture', '{}'::jsonb, $1, 'dead', 1, 5, 'private fixture failure detail')",
    )
    .bind(uuid::Uuid::now_v7().to_string())
    .execute(&pool)
    .await
    ?;
    let cleanup = "cleanup.rate-limits";
    sqlx::query(
        "WITH previous AS (SELECT floor(extract(epoch FROM statement_timestamp()) / 60)::bigint - 1 AS slot)
         INSERT INTO outbox (kind, payload, idempotency_key, schedule_slot)
         SELECT $1, '{}'::jsonb, 'schedule:' || slot::text, slot FROM previous",
    )
    .bind(cleanup)
    .execute(&pool)
    .await
    ?;
    let jobs = oteryn_db::outbox::claim(&pool, 1, 60).await?;
    assert_eq!(jobs.len(), 1);
    assert!(oteryn_db::outbox::finish(&pool, &jobs[0], None, false).await?);
    oteryn_db::outbox::schedule(&pool, cleanup, 60).await?;
    let states = sqlx::query_scalar::<_, String>("SELECT state FROM outbox WHERE kind = $1")
        .bind(cleanup)
        .fetch_all(&pool)
        .await?;
    assert_eq!(states, ["pending"]);
    let app = Router::new()
        .route(ROUTES[0].0, get(statistics))
        .route(ROUTES[1].0, get(rate_limits))
        .route(ROUTES[2].0, get(rate_export))
        .route(ROUTES[3].0, get(effective_flags))
        .route(ROUTES[4].0, get(system_health))
        .with_state(pool.clone())
        .layer(Extension(IngestAvailability(false)))
        .layer(Extension(PlayersQuotas(false)))
        .layer(Extension(StatisticsSlots::new()));
    for &(path, query, expected) in ROUTES {
        let response = send(app.clone(), path, query).await?;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = to_bytes(response.into_body(), 256 * 1024).await?;
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains(expected), "{path}");
        if path == "/admin/operations/rate-limits" {
            assert!(html.contains("<th scope=\"row\">identity-registration-attempt</th><td>5</td><td>120</td><td>1</td>"));
            assert!(html.contains(
                "<th scope=\"row\">downloads-publish</th><td>10</td><td>60</td><td>1</td>"
            ));
            assert!(html.contains(
                "<th scope=\"row\">audit-evidence-export</th><td>5</td><td>60</td><td>1</td>"
            ));
        }
        if path == "/admin/operations/rate-limits.csv" {
            assert!(html.contains("identity-registration-attempt,5,120,1"));
            assert!(html.lines().any(|line| line == "downloads-publish,10,60,1"));
            assert!(
                html.lines()
                    .any(|line| line == "audit-evidence-export,5,60,1")
            );
        }
        if path == "/admin/operations/health" {
            assert!(html.contains("Scheduled cleanup completed in the last 5 minutes"));
            assert!(html.contains("Worker job failed permanently"));
            assert!(!html.contains("private fixture failure detail"));
        }
        assert_eq!(
            send(app.clone(), path, "account=another").await?.status(),
            StatusCode::BAD_REQUEST,
            "{path}"
        );
    }
    for (path, query, english, polish) in [
        (
            ROUTES[0].0,
            "days=1",
            "Platform statistics",
            "Statystyki platformy",
        ),
        (ROUTES[1].0, "", "Rate limits", "Limity żądań"),
        (
            ROUTES[3].0,
            "",
            "Effective feature flags",
            "Aktywne ustawienia funkcji",
        ),
        (ROUTES[4].0, "", "System health", "Stan systemu"),
    ] {
        for (lang, title) in [("en", english), ("pl", polish)] {
            let response = send_language(app.clone(), path, query, lang).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = to_bytes(response.into_body(), 256 * 1024).await?;
            let html = String::from_utf8_lossy(&bytes);
            assert!(
                html.contains(&format!("<h1>{title}</h1>")),
                "{lang}: {title}"
            );
        }
    }
    drop(app);
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
        .execute(&root)
        .await?;
    Ok(())
}

#[tokio::test]
async fn staff_quota_denials_appear_in_both_inventory_routes() -> TestResult {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let name = format!("staff_quota_test_{}", uuid::Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&root)
        .await?;
    let options: sqlx::postgres::PgConnectOptions = url.parse()?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_with(options.database(&name))
        .await?;
    oteryn_db::migrate(&pool).await?;
    let actor: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('staff@quota.test','unused','active','en',now()) RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key='platform_admin'",
    )
    .bind(actor)
    .execute(&pool)
    .await?;
    let (_, cookie) = crate::test_staff::proof_with_cookie(&pool, actor).await?;
    let compose = |enabled: bool| -> TestResult<Router> {
        let lookup = |key: &str| match key {
            "OTERYN_ADMIN_PANEL" => Some(enabled.to_string()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            "OTERYN_MFA_KEY" => Some("19".repeat(32)),
            _ => None,
        };
        let identity = web::PortalIdentity::configured_from(pool.clone(), &lookup);
        let panel = web::router(
            pool.clone(),
            web::config_from(&lookup)?,
            identity.clone(),
            identity,
        );
        Ok(panel.merge(operations_router(
            pool.clone(),
            IngestAvailability(false),
            &lookup,
        )?))
    };
    let request = |path: &str, lang: &str| {
        Request::get(path)
            .header(header::HOST, "staff.test")
            .header(header::COOKIE, &cookie)
            .header(header::ACCEPT_LANGUAGE, lang)
            .body(Body::empty())
    };
    let html_path = ROUTES[1].0;
    let csv_path = ROUTES[2].0;
    for path in ["/admin", "/admin/incidents", html_path, csv_path] {
        assert_eq!(
            compose(false)?
                .oneshot(request(path, "en")?)
                .await?
                .status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }

    let panel = compose(true)?;
    let incidents = "/admin/incidents";
    assert_eq!(
        panel
            .clone()
            .oneshot(request(incidents, "en")?)
            .await?
            .status(),
        StatusCode::OK
    );
    // Leave the current and next window at the limit so the denial is stable
    // across a minute boundary. Only the real handler can saturate either row.
    sqlx::query(
        "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
         SELECT 'incident-read',sha256(uuid_send($1)),window_start,60
         FROM generate_series(date_trunc('minute',statement_timestamp()),
             date_trunc('minute',statement_timestamp()) + interval '1 minute',
             interval '1 minute') AS window_start
         ON CONFLICT(limiter_name,key_hash,window_start) DO UPDATE SET count=excluded.count",
    )
    .bind(actor)
    .execute(&pool)
    .await?;
    let denied = panel.oneshot(request(incidents, "en")?).await?;
    assert_eq!(denied.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        (1..=60).contains(
            &denied.headers()[header::RETRY_AFTER]
                .to_str()?
                .parse::<u64>()?
        )
    );
    let durable: (i64, Option<i64>, bool) = sqlx::query_as(
        "SELECT count,limit_threshold,denied FROM web_rate_limits
         WHERE limiter_name='incident-read' AND key_hash=sha256(uuid_send($1))
         ORDER BY count DESC LIMIT 1",
    )
    .bind(actor)
    .fetch_one(&pool)
    .await?;
    assert_eq!(durable, (61, None, false));

    // Existing rows can have no observed threshold. Only saturated windows
    // within the last hour contribute to the reported total.
    let sibling_policies = [
        ("incident-change", 30_i64),
        ("staff-character-case-write", 30),
        ("mail-outbox-read", 60),
        ("mail-outbox-change", 30),
        ("mail-outbox-batch", 5),
        ("operational-mail-preview", 5),
        ("operational-mail-review", 15),
        ("world-incident-change", 30),
    ];
    for (policy, limit) in sibling_policies {
        sqlx::query(
            "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
             SELECT $1,sha256(uuid_send($2)),date_trunc('minute',statement_timestamp()) + age,$3 + excess
             FROM (VALUES (interval '-2 hours', 1), (interval '-2 minutes', 1),
                          (interval '-1 minute', 0), (interval '2 minutes', 1)) AS sample(age,excess)",
        )
        .bind(policy)
        .bind(actor)
        .bind(limit)
        .execute(&pool)
        .await?;
    }

    // Build a new router after the charge to read the persisted state.
    let app = compose(true)?;
    for (lang, title) in [("en", "Rate limits"), ("pl", "Limity żądań")] {
        let home = app.clone().oneshot(request("/admin", lang)?).await?;
        assert_eq!(home.status(), StatusCode::OK);
        let home = to_bytes(home.into_body(), 256 * 1024).await?;
        assert!(String::from_utf8_lossy(&home).contains(&format!("href=\"{html_path}\"")));
        let html = app.clone().oneshot(request(html_path, lang)?).await?;
        let csv = app.clone().oneshot(request(csv_path, lang)?).await?;
        for response in [&html, &csv] {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
        let html = to_bytes(html.into_body(), 256 * 1024).await?;
        let html = String::from_utf8_lossy(&html);
        let csv = to_bytes(csv.into_body(), 16 * 1024).await?;
        let csv = String::from_utf8_lossy(&csv);
        assert!(html.contains(&format!("<h1>{title}</h1>")));
        assert!(html.contains(&format!("href=\"{csv_path}\"")));
        for (policy, limit) in [("incident-read", 60)].into_iter().chain(sibling_policies) {
            let row =
                format!("<th scope=\"row\">{policy}</th><td>{limit}</td><td>60</td><td>1</td>");
            assert!(html.contains(&row), "{lang}: missing {row}");
            let row = format!("{policy},{limit},60,1");
            assert_eq!(csv.lines().filter(|line| *line == row).count(), 1, "{row}");
        }
    }
    for path in [html_path, csv_path] {
        let invalid = format!("{path}?account=another");
        assert_eq!(
            app.clone()
                .oneshot(request(&invalid, "en")?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    sqlx::query(
        "DELETE FROM role_permissions
         WHERE permission='admin.rate_limits.view'
         AND role_id=(SELECT id FROM roles WHERE key='platform_admin')",
    )
    .execute(&pool)
    .await?;
    for path in [html_path, csv_path] {
        assert_eq!(
            app.clone().oneshot(request(path, "pl")?).await?.status(),
            StatusCode::FORBIDDEN
        );
    }
    drop(app);
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
        .execute(&root)
        .await?;
    Ok(())
}

#[tokio::test]
async fn every_read_refuses_anonymous_sessions() -> TestResult {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")?;
    let app = operations_router(pool, IngestAvailability(false), &|key| match key {
        "OTERYN_ADMIN_PANEL" => Some("true".into()),
        "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
        _ => None,
    })?;
    for &(path, query, _) in ROUTES {
        assert_eq!(
            send(app.clone(), path, query).await?.status(),
            StatusCode::SEE_OTHER,
            "{path}"
        );
    }
    Ok(())
}

#[test]
fn range_and_flag_allowlist() {
    assert_eq!(range(None), Ok(7));
    assert_eq!(range(Some("days=30")), Ok(30));
    for invalid in [
        "days=0",
        "days=31",
        "days=1&days=1",
        "days=-1",
        "days=garbage",
    ] {
        assert_eq!(range(Some(invalid)), Err(StatusCode::BAD_REQUEST));
    }
    let flags = flag_rows(|key| key == "OTERYN_ADMIN_PANEL");
    assert_eq!(flags.iter().filter(|row| row[1] == "true").count(), 1);
    assert!(
        flags
            .iter()
            .all(|row| row[0].starts_with("OTERYN_") && !row[0].contains("URL"))
    );
}

#[tokio::test]
async fn analytics_ingestion_flag_requires_a_running_internal_listener() -> TestResult {
    for (configured, listener, enabled) in [
        (true, None, false),
        (true, Some(false), false),
        (false, Some(true), false),
        (true, Some(true), true),
    ] {
        let mut app = Router::new()
            .route(ROUTES[3].0, get(effective_flags))
            .layer(Extension(IngestAvailability(configured)));
        if let Some(running) = listener {
            app = app.layer(Extension(InternalListenerRunning(running)));
        }
        let body = to_bytes(send(app, ROUTES[3].0, "").await?.into_body(), 256 * 1024).await?;
        let expected = format!("OTERYN_ADMIN_ANALYTICS_INGEST</th><td>{enabled}</td>");
        assert!(String::from_utf8_lossy(&body).contains(&expected));
    }
    Ok(())
}

#[tokio::test]
async fn statistics_rejects_overload_before_checkout() -> TestResult {
    let pool = PgPool::connect_lazy("postgres://unused@127.0.0.1:1/unused")?;
    let slots = StatisticsSlots::new();
    let _busy = slots.0.try_acquire_many(2)?;
    let app = Router::new()
        .route(ROUTES[0].0, get(statistics))
        .with_state(pool)
        .layer(Extension(slots.clone()));
    assert_eq!(
        send(app.clone(), ROUTES[0].0, "days=0").await?.status(),
        StatusCode::BAD_REQUEST,
    );
    let response = tokio::time::timeout(
        Duration::from_millis(500),
        send(app, ROUTES[0].0, "days=30"),
    )
    .await??;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    Ok(())
}

#[tokio::test]
async fn account_export_flag_requires_both_composed_routes() -> TestResult {
    for export in [None, Some(false), Some(true)] {
        let mut app = Router::new()
            .route(ROUTES[3].0, get(effective_flags))
            .layer(Extension(IngestAvailability(false)));
        if let Some(enabled) = export {
            app = app.layer(Extension(AccountExportReachable(enabled)));
        }
        let body = to_bytes(send(app, ROUTES[3].0, "").await?.into_body(), 256 * 1024).await?;
        let expected = format!(
            "OTERYN_ACCOUNT_EXPORT_ENABLED</th><td>{}</td>",
            export == Some(true)
        );
        assert!(String::from_utf8_lossy(&body).contains(&expected));
    }
    Ok(())
}

#[tokio::test]
async fn postgres_player_rolling_quota_denials_in_html_and_csv() -> TestResult {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let name = format!("player_quota_test_{}", uuid::Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&root)
        .await?;
    let options = url
        .parse::<sqlx::postgres::PgConnectOptions>()?
        .database(&name);
    let pool = PgPool::connect_with(options.clone()).await?;
    oteryn_db::migrate(&pool).await?;
    let actor: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('staff@quota.test','unused','active','en',now()) RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    let player: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('player@quota.test','unused','active','en',now()) RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key='platform_admin'",
    )
    .bind(actor)
    .execute(&pool)
    .await?;
    let (proof, cookie) = crate::test_staff::proof_with_cookie(&pool, actor).await?;
    let csrf: String = sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
        .bind(proof.session_hash.as_slice())
        .fetch_one(&pool)
        .await?;
    let compose = |pool: &PgPool, players: bool| -> TestResult<Router> {
        let lookup = |key: &str| match key {
            "OTERYN_ADMIN_PLAYERS" => Some(players.to_string()),
            "OTERYN_ADMIN_PANEL" => Some("true".into()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            "OTERYN_MFA_KEY" => Some("19".repeat(32)),
            _ => None,
        };
        let identity = web::PortalIdentity::configured_from(pool.clone(), &lookup);
        Ok(web::panel_router_with_confirmation(
            pool.clone(),
            web::config_from(&lookup)?,
            identity.clone(),
            identity,
            players,
            false,
        )
        .merge(crate::players::http::configured_router_from(
            pool.clone(),
            &lookup,
        )?)
        .merge(operations_router(
            pool.clone(),
            IngestAvailability(false),
            &lookup,
        )?))
    };
    let get = |path: &str, lang: &str| {
        Request::get(path)
            .header(header::HOST, "staff.test")
            .header(header::COOKIE, &cookie)
            .header(header::ACCEPT_LANGUAGE, lang)
            .body(Body::empty())
    };
    let detail = format!("/admin/players/{player}");
    let search = format!("/admin/players?field=account-id&q={player}");
    let post = |action: &str, value: &str, token: &str| {
        Request::post(&detail)
            .header(header::HOST, "staff.test")
            .header(header::ORIGIN, "https://staff.test")
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={token}&action={action}&value={value}&reason=Support"
            )))
    };
    let html_path = ROUTES[1].0;
    let csv_path = ROUTES[2].0;
    let off = compose(&pool, false)?;
    for path in [&search, &detail] {
        assert_eq!(
            off.clone().oneshot(get(path, "en")?).await?.status(),
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        off.clone()
            .oneshot(post("edit-locale", "pl", &csrf)?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let home = off.clone().oneshot(get("/admin", "en")?).await?;
    assert_eq!(home.status(), StatusCode::OK);
    let home = to_bytes(home.into_body(), 256 * 1024).await?;
    assert!(!String::from_utf8_lossy(&home).contains("href=\"/admin/players\""));

    let app = compose(&pool, true)?;
    let home = app.clone().oneshot(get("/admin", "pl")?).await?;
    let home = to_bytes(home.into_body(), 256 * 1024).await?;
    assert!(String::from_utf8_lossy(&home).contains("href=\"/admin/players\""));
    assert_eq!(
        app.clone().oneshot(get(&detail, "en")?).await?.status(),
        StatusCode::OK
    );
    for (request, status) in [
        (
            get("/admin/players?field=account-id&q=bad", "pl")?,
            StatusCode::BAD_REQUEST,
        ),
        (post("edit-locale", "bad", &csrf)?, StatusCode::BAD_REQUEST),
        (post("edit-locale", "pl", "wrong")?, StatusCode::FORBIDDEN),
    ] {
        assert_eq!(app.clone().oneshot(request).await?.status(), status);
    }

    // Pre-existing rolling rows may contain admissions that have already expired.
    sqlx::query(
        "INSERT INTO community_ingest_budgets(publisher,route,admitted_at)
         SELECT $1,route,ARRAY[extract(epoch FROM clock_timestamp())::double precision - 61]
         FROM (VALUES ('staff.players.search'), ('staff.players.contact')) AS policies(route)",
    )
    .bind(actor.as_bytes().as_slice())
    .execute(&pool)
    .await?;
    for _ in 0..30 {
        let result = app.clone().oneshot(get(&search, "en")?).await?;
        assert_eq!(result.status(), StatusCode::OK);
        let body = to_bytes(result.into_body(), 256 * 1024).await?;
        assert!(String::from_utf8_lossy(&body).contains(&detail));
    }
    for (action, value) in [
        ("edit-email", "corrected%40quota.test"),
        ("edit-locale", "pl"),
        ("edit-locale", "en"),
        ("edit-locale", "pl"),
        ("edit-locale", "en"),
        ("edit-locale", "pl"),
    ] {
        let result = app.clone().oneshot(post(action, value, &csrf)?).await?;
        assert_eq!(result.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            result.headers()[header::LOCATION],
            format!("{detail}?edited=true")
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM web_rate_limits WHERE limiter_name IN
               ('staff.players.search', 'staff.players.contact')",
        )
        .fetch_one(&pool)
        .await?,
        0,
        "reaching capacity alone does not prove a denial"
    );
    for request in [
        get(&search, "pl")?,
        get(&search, "en")?,
        post("edit-locale", "en", &csrf)?,
        post("edit-email", "refused%40quota.test", &csrf)?,
    ] {
        let result = app.clone().oneshot(request).await?;
        assert_eq!(result.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(result.headers()[header::RETRY_AFTER], "60");
    }
    let state: (String, String, i64) = sqlx::query_as(
        "SELECT email,locale,(SELECT count(*) FROM audit_log
           WHERE action='players.account.edited' AND target=$1::uuid::text)
         FROM accounts WHERE id=$1",
    )
    .bind(player)
    .fetch_one(&pool)
    .await?;
    assert_eq!(state, ("corrected@quota.test".into(), "pl".into(), 6));

    // A new router with its own connections sees the committed evidence.
    drop(app);
    drop(off);
    pool.close().await;
    let pool = PgPool::connect_with(options.clone()).await?;
    let app = compose(&pool, true)?;
    let off = compose(&pool, false)?;
    for (lang, title) in [("en", "Rate limits"), ("pl", "Limity żądań")] {
        let html = app.clone().oneshot(get(html_path, lang)?).await?;
        let csv = app.clone().oneshot(get(csv_path, lang)?).await?;
        assert_eq!(html.status(), StatusCode::OK);
        assert_eq!(csv.status(), StatusCode::OK);
        let html = to_bytes(html.into_body(), 256 * 1024).await?;
        let html = String::from_utf8_lossy(&html);
        let csv = to_bytes(csv.into_body(), 16 * 1024).await?;
        let csv = String::from_utf8_lossy(&csv);
        assert!(html.contains(&format!("<h1>{title}</h1>")));
        assert!(html.contains(&format!("href=\"{csv_path}\"")));
        for (policy, limit) in [("staff.players.search", 30), ("staff.players.contact", 6)] {
            let row =
                format!("<th scope=\"row\">{policy}</th><td>{limit}</td><td>60</td><td>1</td>");
            assert!(html.contains(&row), "{lang}: missing {row}");
            let row = format!("{policy},{limit},60,1");
            assert_eq!(csv.lines().filter(|line| *line == row).count(), 1, "{row}");
        }
        for path in [html_path, csv_path] {
            let response = off.clone().oneshot(get(path, lang)?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let content = to_bytes(response.into_body(), 256 * 1024).await?;
            let content = String::from_utf8_lossy(&content);
            assert!(content.contains("identity-login"));
            assert!(!content.contains("staff.players."));
        }
    }
    let recorded: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM web_rate_limits r
         JOIN community_ingest_budgets b ON b.route=r.limiter_name
           AND r.key_hash=sha256(b.publisher)
           AND r.window_start=to_timestamp(b.admitted_at[1])
         WHERE b.publisher=$1 AND r.denied AND r.count=r.limit_threshold+1",
    )
    .bind(actor.as_bytes().as_slice())
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        recorded, 2,
        "evidence is keyed to the oldest live admission"
    );

    // The rolling window ages independently of the calendar minute.
    sqlx::query(
        "UPDATE community_ingest_budgets
         SET admitted_at=ARRAY[extract(epoch FROM clock_timestamp())::double precision - 61]
         WHERE publisher=$1",
    )
    .bind(actor.as_bytes().as_slice())
    .execute(&pool)
    .await?;
    for (request, status) in [
        (get(&search, "pl")?, StatusCode::OK),
        (post("edit-locale", "en", &csrf)?, StatusCode::SEE_OTHER),
    ] {
        assert_eq!(app.clone().oneshot(request).await?.status(), status);
    }
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT locale FROM accounts WHERE id=$1")
            .bind(player)
            .fetch_one(&pool)
            .await?,
        "en"
    );

    // The worker's regular cleanup expires older evidence and retains both recent windows.
    sqlx::query(
        "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count,limit_threshold,denied)
         SELECT limiter_name,key_hash,window_start - interval '2 hours',count,limit_threshold,denied
         FROM web_rate_limits WHERE limiter_name IN ('staff.players.search', 'staff.players.contact')",
    )
    .execute(&pool)
    .await?;
    let worker = oteryn_web::ratelimit::RateLimitCleanup {
        pool: PgPool::connect_with(options).await?,
    };
    assert_eq!(worker.clean().await?, 2);
    assert_eq!(worker.clean().await?, 0);
    let csv = app.clone().oneshot(get(csv_path, "en")?).await?;
    assert_eq!(csv.status(), StatusCode::OK);
    let csv = to_bytes(csv.into_body(), 16 * 1024).await?;
    let csv = String::from_utf8_lossy(&csv);
    assert!(
        csv.lines()
            .any(|line| line == "staff.players.search,30,60,1")
    );
    assert!(
        csv.lines()
            .any(|line| line == "staff.players.contact,6,60,1")
    );
    worker.pool.close().await;

    drop(app);
    drop(off);
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
        .execute(&root)
        .await?;
    Ok(())
}
