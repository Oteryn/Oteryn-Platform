#[path = "../../../test-support/rate_clock.rs"]
mod rate_clock;
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{HeaderMap, HeaderValue, Request, StatusCode, header},
    routing::get,
};
use oteryn_web::ratelimit::*;
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::{net::SocketAddr, time::Duration};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    async fn open() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED rate limiter database test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes)?;
        // Identifiers contain only a fixed prefix and decimal digits, never input.
        let schema = format!("ratelimit_{}", u64::from_be_bytes(bytes));
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        sqlx::QueryBuilder::new("CREATE SCHEMA ")
            .push(&schema)
            .build()
            .execute(&admin)
            .await?;
        let search_path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(16)
            .after_connect(move |conn, _| {
                let sql = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1 || ',pg_catalog', false)")
                        .bind(sql)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        rate_clock::install(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
fn keys(ip: &str) -> Result<Keys, Box<dyn std::error::Error>> {
    Ok(Keys::source(ip.parse()?))
}
fn app(limiter: RateLimiter) -> Router {
    let routes = Router::new()
        .route(
            "/en/limited",
            get(|_: RateLimit<IdentityRegistration>| async { "ok" }),
        )
        .route(
            "/pl/limited",
            get(|_: RateLimit<IdentityRegistration>| async { "ok" }),
        )
        .route(
            "/api/limited",
            get(|_: RateLimit<IdentityRegistration>| async { "ok" }),
        )
        .layer(Extension(limiter.clone()));
    finish_routes(routes)
}
async fn response(
    app: Router,
    path: &str,
    peer: &str,
    forwarded: Option<&str>,
) -> Result<axum::response::Response, Box<dyn std::error::Error>> {
    let mut request = Request::get(path).body(Body::empty())?;
    request
        .extensions_mut()
        .insert(ConnectInfo(peer.parse::<SocketAddr>()?));
    if let Some(ip) = forwarded {
        request
            .headers_mut()
            .insert("x-forwarded-for", HeaderValue::from_str(ip)?);
    }
    Ok(app.oneshot(request).await?)
}

#[tokio::test]
async fn limit_returns_429_retry_after_and_localized_html_or_api_json() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    // Mount inside the shared policy, as production module routes are mounted.
    let limiter = RateLimiter::new(db.pool.clone());
    let routes = Router::new()
        .route(
            "/en/limited",
            get(|_: RateLimit<IdentityRegistration>| async { "ok" }),
        )
        .route(
            "/pl/limited",
            get(|_: RateLimit<IdentityRegistration>| async { "ok" }),
        )
        .route(
            "/api/limited",
            get(|_: RateLimit<IdentityRegistration>| async { "ok" }),
        )
        .layer(Extension(limiter.clone()));
    // A wrapper routes these requests through the production response policy.
    let app = finish_routes(routes);
    for _ in 0..5 {
        assert_eq!(
            response(app.clone(), "/en/limited", "192.0.2.1:80", None)
                .await?
                .status(),
            StatusCode::OK
        );
    }
    for (path, expected, json) in [
        ("/en/limited", "Too many requests", false),
        ("/pl/limited", "Zbyt wiele", false),
        ("/api/limited", "Too many requests", true),
    ] {
        let mut request = Request::get(path)
            .header(header::ACCEPT_LANGUAGE, "en")
            .body(Body::empty())?;
        request
            .extensions_mut()
            .insert(ConnectInfo("192.0.2.1:80".parse::<SocketAddr>()?));
        let response = app.clone().oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry: u64 = response.headers()[header::RETRY_AFTER].to_str()?.parse()?;
        assert!((1..=60).contains(&retry));
        let content = response.headers()[header::CONTENT_TYPE]
            .to_str()?
            .to_owned();
        let body = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(body.contains(expected), "{body}");
        if json {
            assert!(content.starts_with("application/json"));
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&body)?["status"],
                429
            );
        } else {
            assert!(body.contains("<main"));
            assert!(body.contains("tokens.css"));
            assert!(body.contains("components.css"));
            assert!(body.contains("class=\"op-theme op-shell\""));
        }
    }
    db.close().await
}
#[tokio::test]
async fn expired_window_rolls_over_and_keys_are_independent() -> TestResult {
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    // A distant bucket also detects an accidental bypass of the schema clock.
    sqlx::query("UPDATE audit_rate_clock SET instant=TIMESTAMPTZ '2100-01-01 00:00:59.999+00'")
        .execute(&db.pool)
        .await?;
    let limiter = RateLimiter::new(db.pool.clone());
    let a = keys("192.0.2.2")?;
    let b = keys("192.0.2.3")?;
    for _ in 0..5 {
        check(
            &limiter,
            NamedPolicy::IdentityRegistration,
            std::slice::from_ref(&a),
        )
        .await?;
    }
    assert!(matches!(
        limiter
            .check(NamedPolicy::IdentityRegistration, std::slice::from_ref(&a))
            .await,
        Err(Denial::Limited { .. })
    ));
    limiter
        .check(NamedPolicy::IdentityRegistration, &[b])
        .await?;
    // Start at 59.999 seconds: filling and denial cannot cross the boundary.
    let before: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM statement_timestamp()) / 60)::bigint")
            .fetch_one(&db.pool)
            .await?;
    sqlx::query("UPDATE audit_rate_clock SET instant=instant+interval '1 millisecond'")
        .execute(&db.pool)
        .await?;
    let after: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM statement_timestamp()) / 60)::bigint")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(after, before + 1);
    let windows: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT floor(extract(epoch FROM window_start) / 60)::bigint FROM web_rate_limits",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(
        windows,
        vec![before],
        "quota probes must use the frozen statement clock"
    );
    limiter
        .check(NamedPolicy::IdentityRegistration, &[a])
        .await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_rate_limits")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 3);
    db.close().await?;
    eprintln!(
        "PG expired_window_rolls_over_and_keys_are_independent duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn fifty_concurrent_increments_across_instances_never_exceed_budget() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..50 {
        let limiter = RateLimiter::new(db.pool.clone());
        let mut k = keys("192.0.2.4")?;
        k.account = Some("account-a".into());
        tasks.spawn(async move { limiter.check(NamedPolicy::IdentityEmailChange, &[k]).await });
    }
    let mut allowed = 0;
    while let Some(task) = tasks.join_next().await {
        match task? {
            Ok(()) => allowed += 1,
            Err(Denial::Limited { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    assert_eq!(allowed, 3);
    let count: i64 = sqlx::query_scalar("SELECT count FROM web_rate_limits")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 4);
    db.close().await
}

#[tokio::test]
async fn proxy_trust_controls_the_actual_database_key() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let mut limiter = RateLimiter::new(db.pool.clone());
    let untrusted = app(limiter.clone());
    for _ in 0..5 {
        assert_eq!(
            response(
                untrusted.clone(),
                "/en/limited",
                "192.0.2.5:80",
                Some("203.0.113.1")
            )
            .await?
            .status(),
            StatusCode::OK
        );
    }
    assert_eq!(
        response(
            untrusted,
            "/en/limited",
            "192.0.2.5:80",
            Some("203.0.113.2")
        )
        .await?
        .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    limiter.trusted_proxies = TrustedProxies::parse("192.0.2.5")?;
    let trusted = app(limiter);
    assert_eq!(
        response(
            trusted.clone(),
            "/en/limited",
            "192.0.2.5:80",
            Some("203.0.113.1")
        )
        .await?
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        response(
            trusted.clone(),
            "/en/limited",
            "192.0.2.5:80",
            Some("203.0.113.2")
        )
        .await?
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        response(trusted, "/en/limited", "192.0.2.5:80", Some("bad-ip"))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    db.close().await
}

#[tokio::test]
async fn unavailable_database_fails_closed_at_http_boundary() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let dead = PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(100))
        .connect_lazy("postgres://test@127.0.0.1:1/unreachable")?;
    let limiter = RateLimiter::new(dead.clone());
    assert_eq!(
        limiter
            .check(NamedPolicy::IdentityRegistration, &[keys("192.0.2.6")?])
            .await,
        Err(Denial::Unavailable)
    );
    let response = response(app(limiter), "/api/limited", "192.0.2.6:80", None).await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[header::RETRY_AFTER], "60");
    dead.close().await;
    db.close().await
}

#[tokio::test]
async fn cleanup_removes_old_windows_and_preserves_active_limits() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let limiter = RateLimiter::new(db.pool.clone());
    limiter
        .check(NamedPolicy::IdentityRegistration, &[keys("192.0.2.7")?])
        .await?;
    sqlx::query("INSERT INTO web_rate_limits SELECT limiter_name, key_hash, window_start - interval '2 hours', count FROM web_rate_limits").execute(&db.pool).await?;
    let cleanup = RateLimitCleanup {
        pool: db.pool.clone(),
    };
    oteryn_db::outbox::Cleanup::clean(&cleanup).await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_rate_limits")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    assert_eq!(cleanup.clean().await?, 0);
    db.close().await
}

#[tokio::test]
async fn normalized_emails_share_budget_and_raw_keys_never_enter_table() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let limiter = RateLimiter::new(db.pool.clone());
    let mut a = keys("192.0.2.8")?;
    a.email = Some("  Person@Example.invalid ".into());
    for _ in 0..5 {
        limiter
            .check(NamedPolicy::IdentityLogin, std::slice::from_ref(&a))
            .await?;
    }
    a.email = Some("person@example.invalid".into());
    assert!(matches!(
        limiter.check(NamedPolicy::IdentityLogin, &[a]).await,
        Err(Denial::Limited { .. })
    ));
    let rows: Vec<(String, Vec<u8>)> =
        sqlx::query_as("SELECT limiter_name, key_hash FROM web_rate_limits ORDER BY limiter_name")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, "identity-login");
    assert_eq!(rows[1].0, "identity-login-identity");
    assert!(rows.iter().all(|(_, hash)| hash.len() == 32));
    let dump: String =
        sqlx::query_scalar("SELECT json_agg(web_rate_limits)::text FROM web_rate_limits")
            .fetch_one(&db.pool)
            .await?;
    assert!(!dump.contains("192.0.2.8"));
    assert!(!dump.contains("example.invalid"));
    db.close().await
}

#[tokio::test]
async fn verified_password_releases_only_its_email_source_charge() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let limiter = RateLimiter::new(db.pool.clone());
    let mut same_source = keys("192.0.2.8")?;
    same_source.email = Some("person@example.invalid".into());

    // A refused password stays charged through several successful sign-ins.
    let _refused = limiter.reserve_login(&same_source).await?;
    for _ in 0..5 {
        let charge = limiter.reserve_login(&same_source).await?;
        limiter.accept_login_password(charge).await?;
    }
    let counts: Vec<(String, i64)> =
        sqlx::query_as("SELECT limiter_name, count FROM web_rate_limits ORDER BY limiter_name")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(
        counts,
        [
            ("identity-login".into(), 1),
            ("identity-login-identity".into(), 6)
        ]
    );

    let mut other_source = keys("192.0.2.9")?;
    other_source.email = same_source.email;
    for _ in 0..4 {
        let _refused = limiter.reserve_login(&other_source).await?;
    }
    assert!(matches!(
        limiter.reserve_login(&other_source).await,
        Err(Denial::Limited { retry_after: 1.. })
    ));
    db.close().await
}

#[tokio::test]
async fn password_work_budget_is_shared_across_sources() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let limiter = RateLimiter::new(db.pool.clone());
    for source in 1..=10 {
        let mut attempt = keys(&format!("192.0.2.{source}"))?;
        attempt.email = Some(" Person@Example.invalid ".into());
        limiter
            .check(NamedPolicy::IdentityLogin, &[attempt])
            .await?;
    }

    let mut attempt = keys("192.0.2.11")?;
    attempt.email = Some("person@example.invalid".into());
    assert!(matches!(
        limiter
            .check(NamedPolicy::IdentityLogin, std::slice::from_ref(&attempt))
            .await,
        Err(Denial::Limited { retry_after: 1.. })
    ));

    attempt.email = Some("other@example.invalid".into());
    limiter
        .check(NamedPolicy::IdentityLogin, &[attempt])
        .await?;
    db.close().await
}

#[tokio::test]
async fn bad_key_sets_are_refused_without_charging() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let limiter = RateLimiter::new(db.pool.clone());
    assert_eq!(
        limiter.check(NamedPolicy::IdentityLogin, &[]).await,
        Err(Denial::BadInput)
    );
    assert_eq!(
        limiter
            .check(NamedPolicy::IdentityLogin, &[keys("192.0.2.9")?])
            .await,
        Err(Denial::BadInput)
    );
    let mut good = keys("192.0.2.9")?;
    good.email = Some("a@example.invalid".into());
    assert_eq!(
        limiter
            .check(
                NamedPolicy::IdentityLogin,
                &[good.clone(), keys("192.0.2.10")?]
            )
            .await,
        Err(Denial::BadInput)
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_rate_limits")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    good.email = Some(" ".into());
    assert_eq!(
        limiter.check(NamedPolicy::IdentityLogin, &[good]).await,
        Err(Denial::BadInput)
    );
    db.close().await
}

#[test]
fn proxy_chain_stops_at_first_untrusted_hop_and_rejects_invalid_input() -> TestResult {
    let trust = TrustedProxies::parse("192.0.2.1, 192.0.2.2")?;
    let peer = "192.0.2.1:80".parse()?;
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-forwarded-for",
        HeaderValue::from_static("203.0.113.99, 203.0.113.1, 192.0.2.2"),
    );
    assert_eq!(
        trust.client_ip(peer, &headers)?,
        "203.0.113.1".parse::<std::net::IpAddr>()?
    );
    headers.insert("x-forwarded-for", HeaderValue::from_static("invalid"));
    assert_eq!(trust.client_ip(peer, &headers), Err(Denial::BadInput));
    assert_eq!(
        TrustedProxies::default().client_ip(peer, &headers)?,
        peer.ip()
    );
    Ok(())
}

#[tokio::test]
async fn multiple_keys_charge_independently_and_refusal_is_retained() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let limiter = RateLimiter::new(db.pool.clone());
    let a = keys("192.0.2.20")?;
    let b = keys("192.0.2.21")?;
    for _ in 0..5 {
        limiter
            .check(NamedPolicy::IdentityRegistration, std::slice::from_ref(&a))
            .await?;
    }
    assert!(matches!(
        check(&limiter, NamedPolicy::IdentityRegistration, &[a, b.clone()]).await,
        Err(Denial::Limited { .. })
    ));
    for _ in 0..4 {
        limiter
            .check(NamedPolicy::IdentityRegistration, std::slice::from_ref(&b))
            .await?;
    }
    assert!(matches!(
        limiter.check(NamedPolicy::IdentityRegistration, &[b]).await,
        Err(Denial::Limited { .. })
    ));
    db.close().await
}

/// Budgets of the earlier portal's named limiters: `(name, limit, window seconds)`,
/// extracted from the `RateLimiter::for(...)` definitions in
/// `legacy/app/Providers/AppServiceProvider.php` at commit 2d45732c (the last
/// commit containing it; the legacy tree was removed on owner decision
/// 2026-11-11). Each entry is the first `Limit::perMinute` / `Limit::perHour`
/// of its limiter, as the earlier parser of that file read it.
const LEGACY_PORTAL_LIMITS: &[(&str, i64, i64)] = &[
    ("public-game-data", 120, 60),
    ("identity-registration", 5, 60),
    ("identity-login", 5, 60),
    ("identity-login-source", 20, 60),
    ("identity-password-recovery", 3, 60),
    ("identity-password-recovery-source", 10, 60),
    ("identity-password-reset", 5, 60),
    ("identity-password-change", 5, 60),
    ("identity-email-change", 3, 3600),
    ("identity-email-token", 10, 60),
    ("identity-session-revoke", 10, 60),
    ("identity-security-mutation", 10, 60),
    ("identity-recovery-key-manage", 5, 3600),
    ("identity-recovery-key-use", 5, 3600),
    ("identity-termination", 3, 3600),
    ("identity-mfa-challenge", 5, 60),
    ("identity-mfa-challenge-identity", 10, 60),
    ("identity-mfa-challenge-source", 20, 60),
    ("identity-mfa-enrollment", 5, 60),
    ("identity-mfa-disable", 5, 60),
    ("character-create", 5, 60),
    ("character-create-status", 60, 60),
    ("marketplace-listing", 3, 60),
    ("marketplace-bid", 20, 60),
    ("marketplace-watch", 30, 60),
    ("support-ticket-create", 6, 60),
    ("support-ticket-reply", 12, 60),
    ("support-ticket-status", 12, 60),
    ("support-report-submit", 3, 60),
    ("support-enforcement-acknowledge", 12, 60),
    ("support-enforcement-appeal", 3, 60),
    ("game-auth-ticket-issue", 5, 60),
    ("game-auth-native-characters", 10, 60),
    ("wiki-search", 30, 60),
    ("identity-anonymous-source", 10, 60),
    ("identity-verification-source", 10, 60),
    ("identity-verification-password", 10, 60),
];

#[test]
fn named_policies_match_the_existing_portal_limits() -> TestResult {
    let mut found = 0;
    for (name, limit, period) in LEGACY_PORTAL_LIMITS {
        let policy = NamedPolicy::ALL
            .iter()
            .find(|p| p.name() == *name)
            .ok_or("missing policy")?;
        assert_eq!(policy.limit(), *limit, "{name}");
        assert_eq!(policy.window_seconds(), *period, "{name}");
        found += 1;
    }
    // Gift-code redemption is a new account budget, not a historical portal limit.
    let codes = NamedPolicy::StoreCodeRedeem;
    assert_eq!(codes.name(), "store-code-redeem");
    assert_eq!(codes.limit(), 5);
    assert_eq!(codes.window_seconds(), 60);
    // OTERYN_NATIVE_LOGIN_CHALLENGE_V1: a hard cap above the challenge threshold.
    let challenge = NamedPolicy::OAuthChallengeSource;
    assert_eq!(challenge.name(), "oauth-challenge-source");
    assert_eq!(challenge.limit(), 40);
    assert_eq!(challenge.window_seconds(), 60);
    for (policy, name, limit, period) in [
        (
            NamedPolicy::StaffInviteManageAccount,
            "staff-invite-manage-account",
            12,
            60,
        ),
        (
            NamedPolicy::StaffInviteAcceptAccount,
            "staff-invite-accept-account",
            12,
            60,
        ),
        (
            NamedPolicy::StaffInviteManage,
            "staff-invite-manage",
            12,
            60,
        ),
        (NamedPolicy::StaffInviteLink, "staff-invite-link", 60, 60),
        (
            NamedPolicy::StaffInviteAccept,
            "staff-invite-accept",
            12,
            60,
        ),
        (
            NamedPolicy::IdentityLoginIdentity,
            "identity-login-identity",
            10,
            60,
        ),
        (
            NamedPolicy::IdentityDataExport,
            "identity-data-export",
            3,
            900,
        ),
        (
            NamedPolicy::IdentityDataExportSource,
            "identity-data-export-source",
            12,
            900,
        ),
        (
            NamedPolicy::CharacterProfileUpdate,
            "character-profile-update",
            10,
            60,
        ),
        (
            NamedPolicy::CharacterProfileUpdateSource,
            "character-profile-update-source",
            30,
            60,
        ),
    ] {
        assert_eq!(policy.name(), name);
        assert_eq!(policy.limit(), limit);
        assert_eq!(policy.window_seconds(), period);
        found += 1;
    }
    assert_eq!(found + 2, NamedPolicy::ALL.len());
    Ok(())
}

#[tokio::test]
async fn export_and_profile_budgets_are_independent_by_account_and_source() -> TestResult {
    let db = Database::open()
        .await?
        .ok_or("PostgreSQL is required for paired rate limits")?;
    let limiter = RateLimiter::new(db.pool.clone());
    for (policy, source) in [
        (
            NamedPolicy::IdentityDataExport,
            NamedPolicy::IdentityDataExportSource,
        ),
        (
            NamedPolicy::CharacterProfileUpdate,
            NamedPolicy::CharacterProfileUpdateSource,
        ),
    ] {
        let counters = || {
            sqlx::query_as::<_, (String, Vec<u8>, String, i64)>(
                "SELECT limiter_name, key_hash, window_start::text, count FROM web_rate_limits
                 WHERE limiter_name IN ($1, $2) ORDER BY limiter_name, key_hash, window_start",
            )
            .bind(policy.name())
            .bind(source.name())
            .fetch_all(&db.pool)
        };
        let denied_windows = || {
            sqlx::query_scalar::<_, String>(
                "SELECT limiter_name FROM web_rate_limits
                 WHERE limiter_name IN ($1, $2) AND denied ORDER BY limiter_name",
            )
            .bind(policy.name())
            .bind(source.name())
            .fetch_all(&db.pool)
        };
        let mut first = keys("192.0.2.1")?;
        assert_eq!(
            limiter.check(policy, &[first.clone()]).await,
            Err(Denial::BadInput)
        );
        let charged: i64 =
            sqlx::query_scalar("SELECT count(*) FROM web_rate_limits WHERE limiter_name = $1")
                .bind(source.name())
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(charged, 0);

        first.account = Some("first-account".into());
        for _ in 0..policy.limit() {
            limiter.check(policy, &[first.clone()]).await?;
        }
        assert!(denied_windows().await?.is_empty());
        let mut rotated = keys("192.0.2.2")?;
        rotated.account.clone_from(&first.account);
        let before = counters().await?;
        assert!(matches!(
            limiter.check(policy, &[rotated]).await,
            Err(Denial::Limited { .. })
        ));
        assert_eq!(counters().await?, before);
        assert_eq!(denied_windows().await?, [policy.name()]);

        for index in 0..source.limit() - policy.limit() {
            first.account = Some(format!("source-account-{index}"));
            limiter.check(policy, &[first.clone()]).await?;
        }
        first.account = Some("last-slot-account".into());
        let exhausted_source = first.clone();
        first.source = "192.0.2.3".parse()?;
        for _ in 1..policy.limit() {
            limiter.check(policy, &[first.clone()]).await?;
        }
        let before = counters().await?;
        let result = limiter.check(policy, &[exhausted_source]).await;
        assert!(
            matches!(result, Err(Denial::Limited { retry_after }) if (1..=source.window_seconds()).contains(&retry_after))
        );
        assert_eq!(counters().await?, before);
        assert_eq!(denied_windows().await?, [policy.name(), source.name()]);
        limiter.check(policy, &[first.clone()]).await?;
        let before = counters().await?;
        assert!(matches!(
            limiter.check(policy, &[first]).await,
            Err(Denial::Limited { .. })
        ));
        assert_eq!(counters().await?, before);
        assert_eq!(
            denied_windows().await?,
            [policy.name(), policy.name(), source.name()]
        );
    }
    db.close().await
}

#[tokio::test]
async fn anonymous_source_budget_survives_rotating_identifiers() -> TestResult {
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let limiter = RateLimiter::new(db.pool.clone());
    for policy in [
        NamedPolicy::IdentityEmailToken,
        NamedPolicy::IdentityRecoveryKeyUse,
    ] {
        let ip = if policy == NamedPolicy::IdentityEmailToken {
            "192.0.2.221"
        } else {
            "192.0.2.222"
        };
        for index in 0..10 {
            let mut key = keys(ip)?;
            key.email = Some(format!("unknown{index}@example.test"));
            key.token = Some(format!("token-{index}"));
            limiter.check(policy, &[key]).await?;
        }
        let mut key = keys(ip)?;
        key.email = Some("another@example.test".into());
        key.token = Some("another-token".into());
        assert!(limiter.check(policy, &[key]).await.is_err());
    }
    for _ in 0..10 {
        limiter
            .check(
                NamedPolicy::IdentityVerificationSource,
                &[keys("192.0.2.223")?],
            )
            .await?;
    }
    assert!(
        limiter
            .check(
                NamedPolicy::IdentityVerificationSource,
                &[keys("192.0.2.223")?]
            )
            .await
            .is_err()
    );
    db.close().await?;
    eprintln!(
        "anonymous_source_budget_survives_rotating_identifiers duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn error_renderer_preserves_all_cookie_deletions() -> TestResult {
    let app = finish_routes(Router::new().route(
        "/en/failure",
        get(|| async {
            let mut response = axum::response::Response::new(Body::empty());
            *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
            response.headers_mut().append(
                header::SET_COOKIE,
                HeaderValue::from_static("session=; Path=/; Max-Age=0; HttpOnly"),
            );
            response.headers_mut().append(
                header::SET_COOKIE,
                HeaderValue::from_static("other=; Path=/; Max-Age=0"),
            );
            response
        }),
    ));
    let response = app
        .oneshot(Request::get("/en/failure").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .count(),
        2
    );
    assert!(
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .all(|v| v.to_str().is_ok_and(|s| s.contains("Max-Age=0")))
    );
    Ok(())
}

#[test]
fn explicit_proxy_configuration_rejects_invalid_addresses() -> TestResult {
    let parsed = TrustedProxies::parse("172.18.0.10, 172.18.0.5, ::1")?;
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.7"));
    for peer in ["172.18.0.10:80", "172.18.0.5:80", "[::1]:80"] {
        assert_eq!(
            parsed.client_ip(peer.parse()?, &headers)?,
            "203.0.113.7".parse::<std::net::IpAddr>()?
        );
    }
    for invalid in ["*", "0.0.0.0/0", "127.0.0.1,", "not-an-ip"] {
        assert!(TrustedProxies::parse(invalid).is_err());
    }
    Ok(())
}

#[tokio::test]
async fn invitation_account_budgets_span_source_addresses() -> TestResult {
    let db = Database::open()
        .await?
        .ok_or("PostgreSQL is required for invitation quotas")?;
    let limiter = RateLimiter::new(db.pool.clone());
    for (source_policy, account_policy) in [
        (
            NamedPolicy::StaffInviteManage,
            NamedPolicy::StaffInviteManageAccount,
        ),
        (
            NamedPolicy::StaffInviteAccept,
            NamedPolicy::StaffInviteAcceptAccount,
        ),
    ] {
        for host in 1..=13 {
            let mut key = keys(&format!("192.0.2.{host}"))?;
            key.account = Some("invitation-account".into());
            limiter
                .check(source_policy, std::slice::from_ref(&key))
                .await?;
            let account = limiter.check(account_policy, &[key.clone()]).await;
            if host == 13 {
                assert!(matches!(account, Err(Denial::Limited { .. })));
                key.account = Some("other-account".into());
                limiter.check(account_policy, &[key]).await?;
            } else {
                account?;
            }
        }
    }
    db.close().await
}

#[tokio::test]
async fn paired_login_budgets_stay_exact_and_share_one_window() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let limiter = RateLimiter::new(db.pool.clone());
    let counts = || {
        sqlx::query_as::<_, (String, i64, i64, bool)>(
            "SELECT limiter_name, count(*), sum(count)::bigint, bool_or(denied)
             FROM web_rate_limits
             WHERE window_start = date_trunc('minute', statement_timestamp())
             GROUP BY limiter_name ORDER BY limiter_name",
        )
        .fetch_all(&db.pool)
    };
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..30 {
        let limiter = limiter.clone();
        let mut attempt = keys("192.0.2.40")?;
        attempt.email = Some("parallel@example.invalid".into());
        tasks.spawn(async move { limiter.reserve_login(&attempt).await.map(|_| ()) });
    }
    let mut allowed = 0;
    while let Some(task) = tasks.join_next().await {
        match task? {
            Ok(()) => allowed += 1,
            Err(Denial::Limited { retry_after: 1.. }) => {}
            Err(error) => return Err(error.into()),
        }
    }
    // Five of thirty enter; the refused ones do not charge the email budget.
    assert_eq!(allowed, 5);
    assert_eq!(
        counts().await?,
        [
            ("identity-login".into(), 1, 6, true),
            ("identity-login-identity".into(), 1, 5, false)
        ]
    );

    // A full email budget rolls the source charge back and marks only itself.
    sqlx::query("DELETE FROM web_rate_limits")
        .execute(&db.pool)
        .await?;
    for source in 1..=11 {
        let mut attempt = keys(&format!("192.0.2.{source}"))?;
        attempt.email = Some("parallel@example.invalid".into());
        assert_eq!(limiter.reserve_login(&attempt).await.is_ok(), source <= 10);
    }
    assert_eq!(
        counts().await?,
        [
            ("identity-login".into(), 10, 10, false),
            ("identity-login-identity".into(), 1, 10, true)
        ]
    );
    db.close().await
}

/// Only the returned slot of a verified password skips the durable commit;
/// every charge keeps it, and so does the pooled connection afterwards.
#[tokio::test]
async fn verified_password_release_alone_skips_the_durable_commit() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    // Deferred, so it reads the setting that the commit itself uses.
    sqlx::raw_sql(
        "CREATE TABLE commit_settings(operation text NOT NULL, setting text NOT NULL);
         CREATE FUNCTION record_commit_setting() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO commit_settings VALUES (TG_OP,current_setting('synchronous_commit'));
             RETURN NULL;
         END $$;
         CREATE CONSTRAINT TRIGGER record_commit_setting
         AFTER INSERT OR UPDATE OR DELETE ON web_rate_limits
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
         EXECUTE FUNCTION record_commit_setting()",
    )
    .execute(&db.pool)
    .await?;
    let pool = db
        .pool
        .options()
        .clone()
        .max_connections(1)
        .connect_with(
            (*db.pool.connect_options())
                .clone()
                .options([("synchronous_commit", "on")]),
        )
        .await?;
    let limiter = RateLimiter::new(pool.clone());
    let mut keys = keys("192.0.2.8")?;
    keys.email = Some("person@example.invalid".into());
    let first = limiter.reserve_login(&keys).await?;
    let second = limiter.reserve_login(&keys).await?;
    limiter.accept_login_password(first).await?;
    limiter.accept_login_password(second).await?;
    let after: String = sqlx::query_scalar("SHOW synchronous_commit")
        .fetch_one(&pool)
        .await?;
    assert_eq!(after, "on");
    let settings: Vec<(String, String)> =
        sqlx::query_as("SELECT DISTINCT operation,setting FROM commit_settings ORDER BY 1,2")
            .fetch_all(&pool)
            .await?;
    let expected = [
        ("DELETE", "off"),
        ("INSERT", "on"),
        ("UPDATE", "off"),
        ("UPDATE", "on"),
    ];
    assert_eq!(
        settings,
        expected.map(|(operation, setting)| (operation.to_owned(), setting.to_owned()))
    );
    pool.close().await;
    db.close().await
}
