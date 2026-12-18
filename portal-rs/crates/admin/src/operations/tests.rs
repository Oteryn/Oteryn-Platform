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
    // Three charges were accepted under the registration limits of five.
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true WHERE singleton")
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count) VALUES
         ('identity-registration-attempt',decode(repeat('04',32),'hex'),now()-interval '5 minutes',3),
         ('identity-registration-challenge',decode(repeat('05',32),'hex'),now()-interval '5 minutes',3),
         ('identity-termination',decode(repeat('06',32),'hex'),now()-interval '5 minutes',4)",
    )
    .execute(&pool)
    .await?;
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
    let response = send(statistics_app.clone(), ROUTES[0].0, "days=30").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let content = to_bytes(response.into_body(), 256 * 1024).await?;
    let html = String::from_utf8_lossy(&content);
    assert_eq!(html.matches("<tr><th scope=\"row\"").count(), 30);
    assert_eq!(html.matches("<td>1</td><td>1</td>").count(), 30);
    assert!(html.contains("Last updated"));

    // Model the first request after UTC midnight, before the worker refreshes.
    let today: String = sqlx::query_scalar(
        "DELETE FROM operations_daily_statistics
         WHERE day = (statement_timestamp() AT TIME ZONE 'UTC')::date
         RETURNING to_char(day, 'YYYY-MM-DD')",
    )
    .fetch_one(&pool)
    .await?;
    let response = send(statistics_app.clone(), ROUTES[0].0, "days=7").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let content = to_bytes(response.into_body(), 256 * 1024).await?;
    let html = String::from_utf8_lossy(&content);
    assert_eq!(html.matches("<tr><th scope=\"row\"").count(), 7);
    assert!(html.contains(&format!(
        "<th scope=\"row\">{today}</th><td>Unavailable</td><td>Unavailable</td>"
    )));
    assert_eq!(html.matches("<td>1</td><td>1</td>").count(), 6);
    assert!(html.contains("Last updated"));

    lock.rollback().await?;
    refresh_statistics(&pool).await?;
    let response = send(statistics_app, ROUTES[0].0, "days=7").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let content = to_bytes(response.into_body(), 256 * 1024).await?;
    let html = String::from_utf8_lossy(&content);
    assert_eq!(html.matches("<td>1</td><td>1</td>").count(), 7);
    assert!(!html.contains("Unavailable"));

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
        rate_rows(&pool, true)
            .await
            .map_err(|status| status.to_string())?,
    )?;
    assert_eq!(before, 1, "legacy denial for a fixed limit still counts");
    for _ in 0..policy.limit() + 2 {
        // Extra denied charges must still contribute only one saturated window.
        let _ = limiter.check(policy, std::slice::from_ref(&keys)).await;
    }
    let rate = rate_rows(&pool, true)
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
    let registration_rows = rate_rows(&pool, true).await.map_err(|s| s.to_string())?;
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
    // Legacy counters carry no threshold. The policy never allowed more than
    // five charges, so a sixth one proves a denial whatever the current limit.
    sqlx::query("INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count) VALUES
        ('identity-registration-challenge',decode(repeat('06',32),'hex'),now()-interval '2 minutes',6),
        ('identity-registration-challenge',decode(repeat('07',32),'hex'),now()-interval '2 minutes',5)")
        .execute(&pool).await?;
    let registration_rows = rate_rows(&pool, true).await.map_err(|s| s.to_string())?;
    assert!(
        registration_rows.contains(
            &["identity-registration-challenge", "3", "120", "1"]
                .map(str::to_owned)
                .to_vec()
        )
    );
    sqlx::query("DELETE FROM web_rate_limits WHERE limiter_name='identity-registration-challenge' AND count>3")
        .execute(&pool).await?;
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
    // Every staff minute quota reports a key that its handler charge denied.
    let staff_actor = uuid::Uuid::now_v7();
    let staff_quotas = [
        crate::staff_quotas::INCIDENT_READ,
        crate::staff_quotas::INCIDENT_CHANGE,
        crate::staff_quotas::STATUS_PUBLICATION,
        crate::staff_quotas::CHARACTER_CASE_WRITE,
        crate::staff_quotas::MAIL_OUTBOX_READ,
        crate::staff_quotas::MAIL_OUTBOX_CHANGE,
        crate::staff_quotas::MAIL_OUTBOX_BATCH,
        crate::staff_quotas::OPERATIONAL_MAIL_PREVIEW,
        crate::staff_quotas::OPERATIONAL_MAIL_REVIEW,
    ];
    for policy in staff_quotas {
        for _ in 0..policy.1 {
            assert_eq!(
                crate::web::charge_staff_quota(&pool, staff_actor, policy).await?,
                None
            );
        }
        assert!(
            crate::web::charge_staff_quota(&pool, staff_actor, policy)
                .await?
                .is_some()
        );
    }
    sqlx::query(
        "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
         VALUES('world-incident-change',sha256(uuid_send($1)),date_trunc('minute',statement_timestamp()),31)",
    )
    .bind(staff_actor)
    .execute(&pool)
    .await?;
    let inventory = rate_rows(&pool, true).await.map_err(|s| s.to_string())?;
    for (name, limit) in staff_quotas
        .into_iter()
        .chain([("world-incident-change", 30)])
    {
        let row = [name.to_owned(), limit.to_string(), "60".into(), "1".into()];
        assert!(inventory.contains(&row.to_vec()), "{name}");
    }
    // Rolling staff limiters report their own windows and denials.
    sqlx::query(
        "INSERT INTO admin_control_step_up_attempts(account_id,window_start,attempts)
         VALUES($1,floor(extract(epoch FROM clock_timestamp()))::bigint,6),
               ($2,floor(extract(epoch FROM clock_timestamp()))::bigint,5)",
    )
    .bind(staff_actor)
    .bind(uuid::Uuid::now_v7())
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count,limit_threshold,denied)
         VALUES('staff-invitation-issuance',sha256(uuid_send($1)),
                date_trunc('hour',statement_timestamp(),'UTC'),51,50,true)",
    )
    .bind(staff_actor)
    .execute(&pool)
    .await?;
    // Player browser quotas saturate their shared counters at limit + 1.
    for (name, limit) in [
        ("collection-pvp-action", 60),
        ("journal-weekly-note-save", 30),
        ("journal-weekly-note-export", 10),
        ("atlas-hunting-places-read", 30),
        ("atlas-hunting-places-participation", 10),
    ] {
        sqlx::query(
            "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
             VALUES($1,sha256(uuid_send(uuidv7())),date_trunc('minute',statement_timestamp()),$2)",
        )
        .bind(name)
        .bind(limit + 1_i64)
        .execute(&pool)
        .await?;
    }
    // Rolling staff player searches record their denial once per saturated window.
    for _ in 0..30 {
        assert!(
            oteryn_db::ingest_budget::admit(
                &pool,
                staff_actor.as_bytes(),
                "staff.players.search",
                30
            )
            .await?
        );
    }
    let mut budget = pool.begin().await?;
    let denied = oteryn_db::ingest_budget::admit_in(
        &mut budget,
        staff_actor.as_bytes(),
        "staff.players.search",
        30,
    )
    .await?;
    budget.commit().await?;
    let denied = denied.ok_or("the 31st search is denied")?;
    sqlx::query(
        "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count,limit_threshold,denied)
         VALUES('staff.players.search',sha256(uuid_send($1)),to_timestamp($2),31,30,true)",
    )
    .bind(staff_actor)
    .bind(denied)
    .execute(&pool)
    .await?;
    let without_players = rate_rows(&pool, false).await.map_err(|s| s.to_string())?;
    assert!(
        !without_players
            .iter()
            .any(|row| row[0].starts_with("staff.players."))
    );
    sqlx::query(
        "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count,limit_threshold,denied)
         VALUES('editorial-media-upload',sha256(uuid_send(uuidv7())),
                date_trunc('minute',statement_timestamp()),11,10,true)",
    )
    .execute(&pool)
    .await?;
    let inventory = rate_rows(&pool, true).await.map_err(|s| s.to_string())?;
    for row in [
        ["staff-totp-step-up", "5", "60", "1"],
        ["staff-invitation-issuance", "50", "86400", "1"],
        ["collection-pvp-action", "60", "60", "1"],
        ["journal-weekly-note-save", "30", "60", "1"],
        ["journal-weekly-note-export", "10", "60", "1"],
        ["atlas-hunting-places-read", "30", "60", "1"],
        ["atlas-hunting-places-participation", "10", "60", "1"],
        ["editorial-media-upload", "10", "60", "1"],
        ["staff.players.search", "30", "60", "1"],
        ["staff.players.contact", "6", "60", "0"],
    ] {
        assert!(
            inventory.contains(&row.map(str::to_owned).to_vec()),
            "{row:?}"
        );
    }
    let app = Router::new()
        .route(ROUTES[0].0, get(statistics))
        .route(ROUTES[1].0, get(rate_limits))
        .route(ROUTES[2].0, get(rate_export))
        .route(ROUTES[3].0, get(effective_flags))
        .route(ROUTES[4].0, get(system_health))
        .with_state(pool.clone())
        .layer(Extension(IngestAvailability(false)))
        .layer(Extension(PlayersQuotas(true)))
        .layer(Extension(StatisticsSlots::new()));
    for &(path, query, expected) in ROUTES {
        let response = send(app.clone(), path, query).await?;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = to_bytes(response.into_body(), 256 * 1024).await?;
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains(expected), "{path}");
        if path == "/admin/operations/rate-limits" {
            assert!(html.contains("<th scope=\"row\"><code translate=\"no\">identity-registration-attempt</code></th><td>5</td><td>120</td><td>1</td>"));
            assert!(html.contains(
                "<th scope=\"row\"><code translate=\"no\">downloads-publish</code></th><td>10</td><td>60</td><td>1</td>"
            ));
            assert!(html.contains(
                "<th scope=\"row\"><code translate=\"no\">audit-evidence-export</code></th><td>5</td><td>60</td><td>1</td>"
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
    let mut connection = pool.acquire().await?;
    let mut policy = oteryn_identity::abuse::policy::read(&mut *connection)
        .await?
        .values;
    policy.attempt_limit = 2;
    policy.challenge_limit = 2;
    oteryn_identity::abuse::policy::update(&mut connection, &policy).await?;
    drop(connection);
    for (path, attempt, challenge) in [
        (
            ROUTES[1].0,
            "<th scope=\"row\"><code translate=\"no\">identity-registration-attempt</code></th><td>2</td><td>120</td><td>1</td>",
            "<th scope=\"row\"><code translate=\"no\">identity-registration-challenge</code></th><td>2</td><td>120</td><td>0</td>",
        ),
        (
            ROUTES[2].0,
            "identity-registration-attempt,2,120,1\r\n",
            "identity-registration-challenge,2,120,0\r\n",
        ),
    ] {
        let response = send(app.clone(), path, "").await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 256 * 1024).await?;
        let report = String::from_utf8_lossy(&body);
        assert!(report.contains(attempt), "{path}: {report}");
        assert!(report.contains(challenge), "{path}: {report}");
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
    for (configured, listener, routing, enabled) in [
        (true, None, Some(true), false),
        (true, Some(false), Some(true), false),
        (false, Some(true), Some(true), false),
        (true, Some(true), Some(true), true),
        (true, Some(true), Some(false), false),
        (true, Some(true), None, false),
    ] {
        let mut app = Router::new()
            .route(ROUTES[3].0, get(effective_flags))
            .layer(Extension(IngestAvailability(configured)));
        if let Some(running) = listener {
            app = app.layer(Extension(InternalListenerRunning(running)));
        }
        if let Some(accepted) = routing {
            app = app.layer(Extension(InternalRoutingAccepted(accepted)));
        }
        let response = send(app.clone(), ROUTES[3].0, "").await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 256 * 1024).await?;
        let expected = format!("OTERYN_ADMIN_ANALYTICS_INGEST</th><td>{enabled}</td>");
        assert!(
            String::from_utf8_lossy(&body).contains(&expected),
            "configured={configured}, listener={listener:?}, routing={routing:?}, expected {expected}"
        );
        assert_eq!(
            send(app, ROUTES[3].0, "unexpected=true").await?.status(),
            StatusCode::BAD_REQUEST
        );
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
