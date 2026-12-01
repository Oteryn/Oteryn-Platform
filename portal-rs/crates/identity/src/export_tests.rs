use super::{
    http::{configured_router, link_available, session_cookie},
    *,
};
use axum::{
    extract::ConnectInfo,
    http::{HeaderMap, header},
};
use std::net::SocketAddr;
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
fn router(pool: PgPool, config: ExportConfig, password_confirmation: bool) -> axum::Router {
    http::router_with_options(pool, config, password_confirmation, false)
}

#[test]
fn ambiguous_cookies_deny() {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        axum::http::HeaderValue::from_static("__Host-oteryn_session=a; __Host-oteryn_session=b"),
    );
    assert_eq!(session_cookie(&headers), None);
}
#[tokio::test]
async fn disabled_and_bad_input() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    assert_eq!(
        stream_download(&pool, &ExportConfig::default(), "")
            .await
            .err(),
        Some(StatusCode::NOT_FOUND)
    );
    assert_eq!(
        stream_download(&pool, &ExportConfig { enabled: true }, "bad")
            .await
            .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    Ok(())
}
#[tokio::test]
async fn browser_export_mounting_is_independent_of_password_confirmation() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    for (enabled, password_confirmation, mounted) in [
        (false, false, false),
        (false, true, false),
        (true, false, true),
        (true, true, true),
    ] {
        assert_eq!(
            router(
                pool.clone(),
                ExportConfig { enabled },
                password_confirmation
            )
            .has_routes(),
            mounted
        );
    }
    Ok(())
}

#[tokio::test]
async fn configured_export_requires_mounted_password_confirmation() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    for enabled in [false, true] {
        for password_confirmation in [false, true] {
            assert_eq!(
                configured_router(
                    pool.clone(),
                    ExportConfig { enabled },
                    password_confirmation
                )
                .has_routes(),
                enabled && password_confirmation,
            );
        }
    }
    Ok(())
}

#[test]
fn export_link_respects_feature_flag() -> TestResult {
    const CHILD_FLAG: &str = "OTERYN_TEST_EXPORT_LINK_EXPECTED";
    if let Ok(expected) = std::env::var(CHILD_FLAG) {
        for locale in ["pl", "en"] {
            let actions = crate::navigation::overview_actions(locale, false, false);
            let export = format!("/{locale}/account/privacy/export?start=true");
            assert_eq!(
                actions.iter().any(|link| link.url == export),
                expected == "true"
            );
            assert!(
                actions
                    .iter()
                    .any(|link| link.section == "account-security")
            );
        }
        return Ok(());
    }
    for enabled in ["false", "true"] {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "export::tests::export_link_respects_feature_flag",
            ])
            .env(CHILD_FLAG, enabled)
            .env("OTERYN_ACCOUNT_EXPORT_ENABLED", enabled)
            .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{stderr}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn postgres_owner_export_and_refusals() -> TestResult {
    let started = std::time::Instant::now();
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED export PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let admin = oteryn_db::lazy_pool(&url)?;
    let schema = format!("export_test_{}", uuid::Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(PRODUCER_DEADLINE + std::time::Duration::from_secs(3))
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at,display_name) VALUES ('owner@example.invalid','private-password-hash','active','en',now(),'Żółty Lis') RETURNING id").fetch_one(&pool).await?;
    sqlx::query("INSERT INTO accounts(email,password_hash,status,locale) VALUES ('other@example.invalid','other-private-hash','active','pl')").execute(&pool).await?;
    let token = "a".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until,data) VALUES ($1,$2,$3,'test browser',now()+interval '1 hour',now()+interval '1 day',now()+interval '5 minutes','{\"secret\":\"private-session-state\"}')")
        .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(id).bind("c".repeat(64)).execute(&pool).await?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) SELECT $1,id,$2,'other-private-device',now()+interval '1 hour',now()+interval '1 day' FROM accounts WHERE email='other@example.invalid'")
        .bind(Sha256::digest("b".repeat(64).as_bytes()).to_vec()).bind("d".repeat(64)).execute(&pool).await?;
    sqlx::query("INSERT INTO account_consents(account_id,document_kind,document_version) VALUES ($1,'terms','v1')").bind(id).execute(&pool).await?;
    sqlx::query("INSERT INTO account_consents(account_id,document_kind,document_version) SELECT $1,'privacy','batch-' || n FROM generate_series(1,193) n").bind(id).execute(&pool).await?;
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES ($1,'owner-backup@example.invalid',now())")
        .bind(id).execute(&pool).await?;
    sqlx::query("INSERT INTO security_events(account_id,kind,device,ip) VALUES($1,'login_succeeded','owner security device','192.0.2.17')")
        .bind(id).execute(&pool).await?;
    let ticket: Uuid = sqlx::query_scalar("INSERT INTO tickets(account_id,request_key,category,subject) VALUES($1,uuidv7(),'account','my ticket') RETURNING id")
        .bind(id).fetch_one(&pool).await?;
    sqlx::query("INSERT INTO ticket_messages(ticket_id,author_account_id,author_kind,internal,body)
                 SELECT $1,a.id,'staff',v.internal,v.body FROM accounts a
                 CROSS JOIN (VALUES (false,'visible staff reply'),(true,'private staff evidence')) v(internal,body)
                 WHERE a.email='other@example.invalid'")
        .bind(ticket).execute(&pool).await?;
    sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES(uuidv7(),$1,'fixture','owner payment reference',123,'EUR','succeeded')")
        .bind(id).execute(&pool).await?;
    let config = ExportConfig { enabled: true };
    assert_eq!(confirmation_access(&pool, &config, &token).await, Ok(true));
    assert_eq!(
        confirmation_access(&pool, &config, &"b".repeat(64)).await,
        Err(StatusCode::FORBIDDEN)
    );
    let unread = stream_download(&pool, &config, &token)
        .await
        .map_err(|s| s.to_string())?;
    let released = tokio::time::timeout(
        PRODUCER_DEADLINE + std::time::Duration::from_secs(2),
        pool.acquire(),
    )
    .await;
    assert!(
        released.is_ok(),
        "unread export retained its transaction past deadline"
    );
    drop(released??);
    assert!(
        axum::body::to_bytes(unread, usize::MAX).await.is_err(),
        "deadline must produce a body error after queued data"
    );
    let cancelled = stream_download(&pool, &config, &token)
        .await
        .map_err(|s| s.to_string())?;
    drop(cancelled);
    drop(tokio::time::timeout(std::time::Duration::from_secs(2), pool.acquire()).await??);
    let body = stream_download(&pool, &config, &token)
        .await
        .map_err(|s| s.to_string())?;
    let data: Value = serde_json::from_slice(&axum::body::to_bytes(body, usize::MAX).await?)?;
    assert_eq!(data["account"]["id"], id.to_string());
    assert_eq!(data["account"]["display_name"], "Żółty Lis");
    assert_eq!(data["sessions"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        data["account_backup_emails"][0]["email"],
        "owner-backup@example.invalid"
    );
    assert_eq!(
        data["security_events"][0]["device"],
        "owner security device"
    );
    assert_eq!(data["tickets"][0]["subject"], "my ticket");
    assert_eq!(data["ticket_messages"].as_array().map(Vec::len), Some(1));
    assert_eq!(data["ticket_messages"][0]["body"], "visible staff reply");
    assert_eq!(data["payment_intents"][0]["amount"], 123);

    use tower::ServiceExt;
    for (locale, password_confirmation) in [("pl", true), ("en", false)] {
        let app = router(pool.clone(), config.clone(), password_confirmation);
        let target = format!("/{locale}/account/privacy/export");
        let request = |method| -> Result<_, Box<dyn std::error::Error>> {
            axum::http::Request::builder()
                .method(method)
                .uri(&target)
                .header(header::COOKIE, format!("__Host-oteryn_session={token}"))
                .extension(ConnectInfo("192.0.2.1:1000".parse::<SocketAddr>()?))
                .body(axum::body::Body::empty())
                .map_err(Into::into)
        };
        let count = || {
            sqlx::query_scalar::<_, i64>(
                "SELECT coalesce(sum(count),0)::bigint FROM web_rate_limits",
            )
            .fetch_one(&pool)
        };
        let before = count().await?;
        for method in [axum::http::Method::GET, axum::http::Method::HEAD] {
            let response = app.clone().oneshot(request(method)?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!response.headers().contains_key(header::CONTENT_DISPOSITION));
            assert!(
                response.headers()[header::CONTENT_SECURITY_POLICY]
                    .to_str()?
                    .split(';')
                    .any(|directive| directive.trim() == "frame-ancestors 'none'")
            );
            assert_eq!(count().await?, before);
        }
        let mut post = request(axum::http::Method::POST)?;
        let missing = app
            .clone()
            .oneshot(request(axum::http::Method::POST)?)
            .await?;
        assert_eq!(missing.status(), StatusCode::FORBIDDEN);
        assert_eq!(count().await?, before);

        post.headers_mut()
            .insert("x-csrf-token", "c".repeat(64).parse()?);
        let response = app.clone().oneshot(post).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-store, private"
        );
        assert_eq!(
            response.headers()[header::CONTENT_DISPOSITION],
            "attachment; filename=\"account-data.json\""
        );
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
        let exported: Value = serde_json::from_slice(&body)?;
        // The browser middleware refreshes the current session's last-seen time.
        let mut expected = data.clone();
        expected["sessions"][0]["last_seen_at"] =
            sqlx::query_scalar("SELECT to_jsonb(last_seen_at) FROM web_sessions WHERE id_hash=$1")
                .bind(Sha256::digest(token.as_bytes()).to_vec())
                .fetch_one(&pool)
                .await?;
        assert_eq!(exported, expected);
        assert_eq!(count().await?, before + 2);
    }
    assert_eq!(data["consents"].as_array().map(Vec::len), Some(194));
    assert!(include_str!("export.rs").contains("FETCH FORWARD 64"));
    let encoded = data.to_string();
    for forbidden in [
        "private staff evidence",
        "private-password-hash",
        "other@example.invalid",
        "private-session-state",
        "other-private-device",
        "csrf_token",
        "id_hash",
        &token,
    ] {
        assert!(!encoded.contains(forbidden));
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        format!("__Host-oteryn_session={token}").parse()?,
    );
    for (query, expected) in [
        ("UPDATE web_sessions SET sudo_until=NULL", Ok(None)),
        (
            "UPDATE web_sessions SET sudo_until=now()+interval '1 minute',idle_expires_at=now()-interval '1 second'",
            Err(StatusCode::FORBIDDEN),
        ),
        (
            "UPDATE web_sessions SET idle_expires_at=now()+interval '1 hour'; UPDATE accounts SET status='suspended'",
            Err(StatusCode::FORBIDDEN),
        ),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(query))
            .execute(&pool)
            .await?;
        assert_eq!(export_confirmation(&pool, &config, &token).await, expected);
        assert_eq!(
            confirmation_access(&pool, &config, &token).await,
            expected.map(|account| account.is_some())
        );
        assert_eq!(
            stream_download(&pool, &config, &token).await.err(),
            Some(StatusCode::FORBIDDEN)
        );
        assert!(!link_available(&pool, &headers, id, false).await);
        assert_eq!(
            link_available(&pool, &headers, id, true).await,
            query.ends_with("sudo_until=NULL")
        );
        for locale in ["en", "pl"] {
            let response = router(pool.clone(), config.clone(), true)
                .oneshot(
                    axum::http::Request::get(format!(
                        "/{locale}/account/privacy/export?start=true"
                    ))
                    .header(header::COOKIE, format!("__Host-oteryn_session={token}"))
                    .body(axum::body::Body::empty())?,
                )
                .await?;
            if query.ends_with("sudo_until=NULL") {
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                assert_eq!(
                    response.headers()[header::LOCATION],
                    format!("/{locale}/account/sudo?return_to=export")
                );
            } else {
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            }
            let without_confirmation = router(pool.clone(), config.clone(), false)
                .oneshot(
                    axum::http::Request::get(format!("/{locale}/account/privacy/export"))
                        .header(header::COOKIE, format!("__Host-oteryn_session={token}"))
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            assert_eq!(without_confirmation.status(), StatusCode::FORBIDDEN);
            assert!(
                without_confirmation
                    .headers()
                    .get(header::LOCATION)
                    .is_none()
            );
        }
    }
    eprintln!(
        "postgres_owner_export_and_refusals duration: {:?}",
        started.elapsed()
    );
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}

use crate::privacy::test_support as deadline_database;

#[tokio::test]
async fn postgres_export_denial_keeps_its_connection_under_contention() -> TestResult {
    use oteryn_web::ratelimit::{NamedPolicy, RateLimiter};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio::sync::Notify;
    use tower::ServiceExt;

    #[derive(Default)]
    struct CheckoutGate {
        armed: AtomicBool,
        checked_out: Notify,
        waiter_queued: Notify,
    }

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (pool, admin, schema) = deadline_database::database(&url).await?;
    crate::rate_clock::install(&pool).await?;
    let now: i64 = sqlx::query_scalar(
        "SELECT floor(extract(epoch FROM instant))::bigint FROM audit_rate_clock",
    )
    .fetch_one(&pool)
    .await?;
    let (owner, token) = journal_owner(&pool, "throttled", 'a').await?;
    let request = |locale, csrf| -> TestResult<_> {
        let mut request = journal_post(&token, None, csrf)?;
        *request.uri_mut() = format!("/{locale}/account/privacy/export").parse()?;
        Ok(request)
    };

    let path = schema.clone();
    let gate = Arc::new(CheckoutGate::default());
    let limiter_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(1))
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1 || ',pg_catalog',false)")
                    .bind(path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .before_acquire({
            let gate = gate.clone();
            move |_, _| {
                let gate = gate.clone();
                Box::pin(async move {
                    if gate.armed.swap(false, Ordering::AcqRel) {
                        gate.checked_out.notify_one();
                        gate.waiter_queued.notified().await;
                    }
                    Ok(true)
                })
            }
        })
        .connect(&url)
        .await?;
    let app = configured_router(pool.clone(), ExportConfig { enabled: true }, true)
        .layer(axum::Extension(RateLimiter::new(limiter_pool.clone())));
    let disabled = configured_router(pool.clone(), ExportConfig::default(), true);
    let budgets = || {
        sqlx::query_as::<_, (String, i64, bool, Option<i64>, i64)>(
            "SELECT limiter_name, count, denied, limit_threshold, extract(epoch FROM window_start)::bigint
             FROM web_rate_limits ORDER BY limiter_name, window_start",
        )
        .fetch_all(&pool)
    };
    for (locale, exhausted) in [
        ("pl", NamedPolicy::IdentityDataExport),
        ("en", NamedPolicy::IdentityDataExportSource),
    ] {
        sqlx::query("DELETE FROM web_rate_limits")
            .execute(&pool)
            .await?;
        let response = disabled.clone().oneshot(request(locale, true)?).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = app.clone().oneshot(request(locale, false)?).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(budgets().await?.is_empty());

        let response = app.clone().oneshot(request(locale, true)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let document: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1024 * 1024).await?,
        )?;
        assert_eq!(document["account"]["id"], owner.to_string());
        let window: i64 = sqlx::query_scalar(
            "UPDATE web_rate_limits SET count = $2 WHERE limiter_name = $1
             RETURNING extract(epoch FROM window_start)::bigint",
        )
        .bind(exhausted.name())
        .bind(exhausted.limit())
        .fetch_one(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO web_rate_limits (limiter_name, key_hash, window_start, count)
             SELECT limiter_name, key_hash, window_start - make_interval(secs => $2), count
             FROM web_rate_limits WHERE limiter_name = $1",
        )
        .bind(exhausted.name())
        .bind(exhausted.window_seconds() as f64)
        .execute(&pool)
        .await?;
        let mut expected = budgets().await?;
        for row in &mut expected {
            if row.0 == exhausted.name() && row.4 == window {
                row.2 = true;
            }
        }

        gate.armed.store(true, Ordering::Release);
        let waiter = async {
            gate.checked_out.notified().await;
            let mut checkout = std::pin::pin!(limiter_pool.acquire());
            // Queue another checkout before the limiter runs, and hold its
            // connection until the POST completes. Pool FIFO makes a second
            // checkout by the POST time out.
            assert!(futures_util::poll!(&mut checkout).is_pending());
            gate.waiter_queued.notify_one();
            checkout.await
        };
        let post = app.clone().oneshot(request(locale, true)?);
        let (response, waiting_connection) =
            tokio::time::timeout(Duration::from_secs(4), async { tokio::join!(post, waiter) })
                .await?;
        let waiting_connection = waiting_connection?;
        let response = response?;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{locale}");
        assert_eq!(response.headers()[header::CONTENT_LANGUAGE], locale);
        let retry_after: i64 = response.headers()[header::RETRY_AFTER].to_str()?.parse()?;
        assert_eq!(retry_after, window + exhausted.window_seconds() - now);
        assert_eq!(budgets().await?, expected);
        drop(waiting_connection);

        let replay = configured_router(pool.clone(), ExportConfig { enabled: true }, true)
            .layer(axum::Extension(RateLimiter::new(limiter_pool.clone())))
            .oneshot(request(locale, true)?)
            .await?;
        assert_eq!(replay.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(budgets().await?, expected);
    }
    drop(app);
    limiter_pool.close().await;
    deadline_database::close(pool, admin, schema).await?;
    Ok(())
}

#[tokio::test]
async fn audit3_unread_export_delivers_terminal_error() -> TestResult {
    let started = std::time::Instant::now();
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (pool, admin, schema) = deadline_database::database(&url).await?;
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('deadline@example.test',$1,'active','en',now()) RETURNING id")
        .bind(crate::password::hash("deadline test password")?).fetch_one(&pool).await?;
    let raw = "e".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until) VALUES($1,$2,$3,'deadline test',now()+interval '1 hour',now()+interval '1 day',now()+interval '5 minutes')")
        .bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind("f".repeat(64)).execute(&pool).await?;
    // Exercise the real producer with a bounded test deadline; the owner-export
    // regression above also exercises the production 30-second deadline.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
    let body = prepare_download(&pool, &ExportConfig { enabled: true }, &raw, deadline)
        .await
        .map_err(|s| s.to_string())?;
    tokio::time::sleep_until(deadline + std::time::Duration::from_millis(50)).await;
    assert!(
        axum::body::to_bytes(body, usize::MAX).await.is_err(),
        "unread export ended successfully after producer timeout"
    );
    deadline_database::close(pool, admin, schema).await?;
    eprintln!(
        "PG audit3_unread_export_delivers_terminal_error: {:?}",
        started.elapsed()
    );
    Ok(())
}

async fn ordinary_browser_export(pool: &PgPool, token: &str) -> TestResult<Value> {
    use tower::ServiceExt;

    let response = router(pool.clone(), ExportConfig { enabled: true }, true)
        .oneshot(journal_post(token, None, true)?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[tokio::test]
async fn postgres_export_keeps_wallet_confirmation_mail_metadata_only() -> TestResult {
    use oteryn_wallet::op_auth::{Binding, Challenge, Effect, prepare_in};

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (pool, admin, schema) = deadline_database::database(&url).await?;
    let (sender, token) = journal_owner(&pool, "sender", 'a').await?;
    let (recipient, _) = journal_owner(&pool, "recipient", 'b').await?;
    let operation = Uuid::now_v7();
    let binding = Binding {
        operation,
        effect: Effect::BrowserTransfer,
        sender,
        recipient,
        amount: 1,
        context: "",
    };
    let mut tx = pool.begin().await?;
    let challenge = prepare_in(&mut tx, &binding, &Sha256::digest(token.as_bytes())).await?;
    assert_eq!(challenge, Challenge::Email);
    tx.commit().await?;
    let (mail, code_written): (Uuid, bool) = sqlx::query_as(
        "SELECT e.id, a.email_digest=sha256(convert_to(split_part(e.text_body,'Code: ',2),'UTF8'))
         FROM email_outbox e JOIN wallet_op_authorizations a ON a.sender_id=e.account_id
         WHERE a.operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&pool)
    .await?;
    assert!(code_written);

    let document = ordinary_browser_export(&pool, &token).await?;
    let messages = document["email_outbox"]
        .as_array()
        .ok_or("missing mail metadata")?;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["id"], mail.to_string());
    assert_eq!(messages[0]["category"], "security");
    assert_eq!(messages[0]["recipient"], "sender@example.invalid");
    assert!(
        ["subject", "text_body", "html_body", "unsubscribe_url"]
            .iter()
            .all(|column| messages[0].get(column).is_none()),
        "export included mail content"
    );
    deadline_database::close(pool, admin, schema).await?;
    Ok(())
}

#[tokio::test]
async fn postgres_export_requires_account_attribution_for_invitations() -> TestResult {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (pool, admin, schema) = deadline_database::database(&url).await?;
    let (previous, _) = journal_owner(&pool, "reused", 'b').await?;
    let (inviter, _) = journal_owner(&pool, "inviter", 'd').await?;
    let historical: Uuid = sqlx::query_scalar(
        "INSERT INTO referral_email_invitations(inviter_id,recipient,kind)
         VALUES($1,'reused@example.invalid','new') RETURNING id",
    )
    .bind(inviter)
    .fetch_one(&pool)
    .await?;
    sqlx::query("INSERT INTO referral_email_attempts(invitation_id,inviter_id,delivered_at) VALUES($1,$2,now())")
        .bind(historical).bind(inviter).execute(&pool).await?;
    let old_staff: Uuid = sqlx::query_scalar(
        "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,expires_at,accepted_at)
         SELECT $1,'reused@example.invalid',id,'en',sha256(uuidv7()::text::bytea),
                clock_timestamp()+interval '1 day',clock_timestamp()
         FROM roles WHERE key='support' RETURNING id",
    )
    .bind(inviter)
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 VALUES($1,'rbac.invitation.accepted',$2::uuid::text,'{}','{}',uuidv7())",
    )
    .bind(previous)
    .bind(old_staff)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE accounts SET email='former-owner@example.invalid',email_verified_at=clock_timestamp() WHERE id=$1")
        .bind(previous).execute(&pool).await?;
    let (current, token) = journal_owner(&pool, "reused", 'a').await?;
    let own: Uuid = sqlx::query_scalar(
        "INSERT INTO referral_email_invitations(inviter_id,recipient,kind)
         VALUES($1,'third-party@example.invalid','new') RETURNING id",
    )
    .bind(current)
    .fetch_one(&pool)
    .await?;
    sqlx::query("INSERT INTO referral_email_attempts(invitation_id,inviter_id) VALUES($1,$2)")
        .bind(own)
        .bind(current)
        .execute(&pool)
        .await?;

    let accepted_here: Uuid = sqlx::query_scalar(
        "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,expires_at,accepted_at)
         SELECT $1,'reused@example.invalid',id,'en',sha256(uuidv7()::text::bytea),
                clock_timestamp()+interval '1 day',clock_timestamp()
         FROM roles WHERE key='support' RETURNING id",
    )
    .bind(inviter)
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 VALUES($1,'rbac.invitation.accepted',$2::uuid::text,'{}','{}',uuidv7())",
    )
    .bind(current)
    .bind(accepted_here)
    .execute(&pool)
    .await?;

    let mut panel_ids = Vec::new();
    for (sender, acceptor) in [
        (current, None),
        (inviter, Some(current)),
        (inviter, Some(previous)),
    ] {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO staff_invites(id,email,role_ids,invited_by,token_hash,locale,
                                       created_at,expires_at,accepted_by,accepted_at)
             SELECT $1,'reused@example.invalid',ARRAY[id],$2,sha256($1::uuid::text::bytea),'en',
                    now(),now()+interval '1 day',$3::uuid,CASE WHEN $3::uuid IS NOT NULL THEN now() END
             FROM roles WHERE key='support'",
        ).bind(id).bind(sender).bind(acceptor).execute(&pool).await?;
        panel_ids.push(id.to_string());
    }

    let document = ordinary_browser_export(&pool, &token).await?;
    let records = |key: &str| {
        document[key]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
    };
    let referral_ids = records("referral_email_invitations")
        .iter()
        .map(|row| row["id"].clone())
        .collect::<Vec<_>>();
    let attempt_ids = records("referral_email_attempts")
        .iter()
        .map(|row| row["invitation_id"].clone())
        .collect::<Vec<_>>();
    let staff_ids = records("staff_invitations")
        .iter()
        .map(|row| row["id"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        (referral_ids, attempt_ids, staff_ids),
        (
            vec![Value::from(own.to_string())],
            vec![Value::from(own.to_string())],
            vec![Value::from(accepted_here.to_string())],
        ),
    );
    assert!(!document.to_string().contains("third-party@example.invalid"));
    let panel = records("staff_invites");
    assert_eq!(panel.len(), 2);
    for expected in &panel_ids[..2] {
        assert!(panel.iter().any(|row| row["id"] == *expected));
    }
    assert!(
        panel
            .iter()
            .all(|row| row.get("email").is_none() && row.get("token_hash").is_none())
    );
    deadline_database::close(pool, admin, schema).await?;
    Ok(())
}

#[tokio::test]
async fn journal_opt_in_is_off_by_default() -> TestResult {
    use tower::ServiceExt;

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (pool, admin, schema) = deadline_database::database(&url).await?;
    let (id, token) = journal_owner(&pool, "off", 'a').await?;
    let app = router(pool.clone(), ExportConfig { enabled: true }, true);
    let response = app
        .clone()
        .oneshot(journal_post(&token, Some("include_journal=true"), true)?)
        .await?;
    let opted_in_status = response.status();
    drop(response);

    let ordinary = app.oneshot(journal_post(&token, None, true)?).await?;
    assert_eq!(ordinary.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(ordinary.into_body(), 1024 * 1024).await?;
    let document: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(document["account"]["id"], id.to_string());
    assert!(document.get("journal").is_none());
    deadline_database::close(pool, admin, schema).await?;
    assert_eq!(opted_in_status, StatusCode::NOT_FOUND);
    Ok(())
}

async fn journal_owner(
    pool: &PgPool,
    name: &str,
    cookie: char,
) -> Result<(Uuid, String), sqlx::Error> {
    let id = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES($1,'test-hash','active','en',now()) RETURNING id",
    )
    .bind(format!("{name}@example.invalid"))
    .fetch_one(pool)
    .await?;
    let token = cookie.to_string().repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until)
         VALUES($1,$2,$3,'journal export test',now()+interval '1 hour',now()+interval '1 day',now()+interval '5 minutes')",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(id)
    .bind("c".repeat(64))
    .execute(pool)
    .await?;
    Ok((id, token))
}

fn journal_post(
    token: &str,
    query: Option<&str>,
    csrf: bool,
) -> Result<axum::http::Request<axum::body::Body>, Box<dyn std::error::Error>> {
    let path = "/en/account/privacy/export";
    let mut request = axum::http::Request::builder()
        .method("POST")
        .uri(query.map_or_else(|| path.to_owned(), |query| format!("{path}?{query}")))
        .header(header::COOKIE, format!("__Host-oteryn_session={token}"))
        .extension(ConnectInfo("192.0.2.1:1000".parse::<SocketAddr>()?));
    if csrf {
        request = request.header("x-csrf-token", "c".repeat(64));
    }
    Ok(request.body(axum::body::Body::empty())?)
}

#[derive(Default)]
struct TestJournalSource(std::sync::atomic::AtomicUsize);

impl JournalSource for TestJournalSource {
    fn snapshot(
        &self,
        owner: Uuid,
    ) -> futures_util::future::BoxFuture<'_, Result<JournalSnapshot, JournalSourceError>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Box::pin(async move {
            Ok(JournalSnapshot {
                g9: serde_json::json!({"owner": owner, "sessions": ["private-journal-marker"]}),
                g10: serde_json::json!({"status": "unavailable"}),
                g11: serde_json::json!({"status": "gap"}),
            })
        })
    }
}

#[tokio::test]
async fn journal_export_is_owner_only_audited_and_serialized_per_account() -> TestResult {
    use axum::Extension;
    use std::sync::{Arc, atomic::Ordering};
    use tower::ServiceExt;

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (pool, admin, schema) = deadline_database::database(&url).await?;
    let (id, token) = journal_owner(&pool, "journal-owner", 'a').await?;
    let (_, other_session) = journal_owner(&pool, "other", 'b').await?;
    sqlx::query("UPDATE web_sessions SET account_id=$1, sudo_until=NULL WHERE id_hash=$2")
        .bind(id)
        .bind(Sha256::digest(other_session.as_bytes()).to_vec())
        .execute(&pool)
        .await?;
    let source = Arc::new(TestJournalSource::default());
    let app = http::router_with_options(
        pool.clone(),
        ExportConfig { enabled: true },
        crate::navigation::sudo_enabled(),
        true,
    );
    let query = Some("include_journal=true");
    let opted_in = |session, csrf| journal_post(session, query, csrf);
    let unavailable = app.clone().oneshot(opted_in(&token, true)?).await?;
    assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    let app = app.layer(Extension(JournalExportSource(source.clone())));
    let invalid = app
        .clone()
        .oneshot(journal_post(&token, Some("include_journal=maybe"), true)?)
        .await?;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    for (session, csrf) in [(&token, false), (&other_session, true)] {
        let response = app.clone().oneshot(opted_in(session, csrf)?).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    let mut foreign = opted_in(&token, true)?;
    foreign
        .headers_mut()
        .insert(header::ORIGIN, "https://foreign.example.invalid".parse()?);
    assert_eq!(
        app.clone().oneshot(foreign).await?.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(source.0.load(Ordering::Relaxed), 0);

    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '5 minutes'")
        .execute(&pool)
        .await?;
    let (first, second) = tokio::join!(
        app.clone().oneshot(opted_in(&token, true)?),
        app.clone().oneshot(opted_in(&other_session, true)?),
    );
    let (first, second) = (first?, second?);
    let (success, refusal) = if first.status() == StatusCode::OK {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(success.status(), StatusCode::OK);
    assert_eq!(refusal.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        success.headers()[header::CACHE_CONTROL],
        "no-store, private"
    );
    assert_eq!(success.headers()[header::CONTENT_TYPE], "application/json");
    assert_eq!(
        success.headers()[header::CONTENT_DISPOSITION],
        "attachment; filename=\"account-data.json\""
    );
    let bytes = axum::body::to_bytes(success.into_body(), 1024 * 1024).await?;
    let document: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(document["account"]["id"], id.to_string());
    assert_eq!(document["journal"]["g9"]["owner"], id.to_string());
    assert_eq!(
        document["journal"]["g9"]["sessions"][0],
        "private-journal-marker"
    );
    assert_eq!(document["journal"]["g10"]["status"], "unavailable");
    assert_eq!(document["journal"]["g11"]["status"], "gap");
    assert_eq!(source.0.load(Ordering::Relaxed), 1);

    sqlx::query("UPDATE journal_export_requests SET limited_from=clock_timestamp()-interval '23 hours 59 minutes'")
        .execute(&pool)
        .await?;
    let still_limited = app.clone().oneshot(opted_in(&token, true)?).await?;
    assert_eq!(still_limited.status(), StatusCode::TOO_MANY_REQUESTS);
    sqlx::raw_sql(
        "UPDATE journal_export_requests SET limited_from=clock_timestamp()-interval '24 hours';
                   DELETE FROM web_rate_limits",
    )
    .execute(&pool)
    .await?;
    let renewed = app.clone().oneshot(opted_in(&token, true)?).await?;
    assert_eq!(renewed.status(), StatusCode::OK);
    let renewed_bytes = axum::body::to_bytes(renewed.into_body(), 1024 * 1024).await?;
    assert_eq!(source.0.load(Ordering::Relaxed), 2);

    let events: Vec<(String, Value)> = sqlx::query_as(
        "SELECT action, after FROM audit_log WHERE actor=$1 AND action LIKE 'playerdata.journal.export.%'
         ORDER BY created_at,id",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    let count = |event| events.iter().filter(|(action, _)| action == event).count();
    assert_eq!(count("playerdata.journal.export.requested"), 9);
    assert_eq!(count("playerdata.journal.export.refused"), 7);
    assert_eq!(count("playerdata.journal.export.delivered"), 2);
    let mut delivered_sizes = Vec::new();
    for (action, data) in &events {
        assert_eq!(data["families"], serde_json::json!(["g9", "g10", "g11"]));
        assert!(!data.to_string().contains("private-journal-marker"));
        if action == "playerdata.journal.export.delivered" {
            delivered_sizes.push(data["size"].as_u64());
        }
    }
    assert_eq!(
        delivered_sizes,
        [Some(bytes.len() as u64), Some(renewed_bytes.len() as u64)]
    );
    let (other_owner, other_token) = journal_owner(&pool, "revoked", 'd').await?;
    let revoked_source = Arc::new(TestJournalSource::default());
    let revoked = http::router_with_options(
        pool.clone(),
        ExportConfig { enabled: true },
        crate::navigation::sudo_enabled(),
        true,
    )
    .layer(Extension(JournalExportSource(revoked_source.clone())))
    .oneshot(opted_in(&other_token, true)?)
    .await?;
    assert_eq!(revoked.status(), StatusCode::OK);
    sqlx::query("UPDATE web_sessions SET sudo_until=NULL WHERE account_id=$1")
        .bind(other_owner)
        .execute(&pool)
        .await?;
    assert!(
        axum::body::to_bytes(revoked.into_body(), 1024 * 1024)
            .await
            .is_err()
    );
    assert_eq!(source.0.load(Ordering::Relaxed), 2);
    assert_eq!(revoked_source.0.load(Ordering::Relaxed), 1);
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM journal_export_requests WHERE account_id=$1)",
        )
        .bind(other_owner)
        .fetch_one(&pool)
        .await?
    );
    let refusal: i32 = sqlx::query_scalar(
        "SELECT (after->>'status')::integer FROM audit_log
         WHERE actor=$1 AND action='playerdata.journal.export.refused'",
    )
    .bind(other_owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(refusal, 403);
    deadline_database::close(pool, admin, schema).await?;
    Ok(())
}

#[tokio::test]
async fn journal_refusal_audit_has_source_admission() -> TestResult {
    use tower::ServiceExt;

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (pool, admin, schema) = deadline_database::database(&url).await?;
    let app = http::router_with_options(
        pool.clone(),
        ExportConfig { enabled: true },
        crate::navigation::sudo_enabled(),
        true,
    );
    let query = Some("include_journal=true");
    for _ in 0..12 {
        assert_eq!(
            app.clone()
                .oneshot(journal_post(&"f".repeat(64), query, false)?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    let limited = app
        .oneshot(journal_post(&"f".repeat(64), query, false)?)
        .await?;
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(limited.headers().contains_key(header::RETRY_AFTER));
    let events: Vec<(String, i64)> = sqlx::query_as(
        "SELECT action,count(*) FROM audit_log WHERE action LIKE 'playerdata.journal.export.%'
         GROUP BY action ORDER BY action",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        events,
        [
            ("playerdata.journal.export.refused".into(), 12),
            ("playerdata.journal.export.requested".into(), 12),
        ]
    );
    deadline_database::close(pool, admin, schema).await?;
    Ok(())
}

struct JournalFailure(bool);

impl JournalSource for JournalFailure {
    fn snapshot(
        &self,
        _: Uuid,
    ) -> futures_util::future::BoxFuture<'_, Result<JournalSnapshot, JournalSourceError>> {
        Box::pin(async move {
            if self.0 {
                Ok(JournalSnapshot {
                    g9: Value::String("j".repeat(MAX_JOURNAL_EXPORT_BYTES)),
                    g10: Value::Null,
                    g11: Value::Null,
                })
            } else {
                Err(JournalSourceError)
            }
        })
    }
}

#[tokio::test]
async fn journal_preparation_failures_return_http_error_and_allow_retry() -> TestResult {
    use axum::Extension;
    use std::sync::Arc;
    use tower::ServiceExt;

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (pool, admin, schema) = deadline_database::database(&url).await?;
    let (owner, token) = journal_owner(&pool, "journal-retry", 'a').await?;
    let app = http::router_with_options(
        pool.clone(),
        ExportConfig { enabled: true },
        crate::navigation::sudo_enabled(),
        true,
    );
    let post = || journal_post(&token, Some("include_journal=true"), true);
    for oversized in [false, true] {
        let failed = app
            .clone()
            .layer(Extension(JournalExportSource(Arc::new(JournalFailure(
                oversized,
            )))))
            .oneshot(post()?)
            .await?;
        assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!failed.headers().contains_key(header::CONTENT_DISPOSITION));
    }
    let app = app.layer(Extension(JournalExportSource(Arc::new(
        TestJournalSource::default(),
    ))));
    sqlx::query("ALTER TABLE account_backup_emails RENAME TO fixture_unavailable")
        .execute(&pool)
        .await?;
    let failed = app.clone().oneshot(post()?).await?;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!failed.headers().contains_key(header::CONTENT_DISPOSITION));
    sqlx::query("ALTER TABLE fixture_unavailable RENAME TO account_backup_emails")
        .execute(&pool)
        .await?;
    // Advance the HTTP account budget independently of the daily cooldown.
    sqlx::query("DELETE FROM web_rate_limits")
        .execute(&pool)
        .await?;
    // Two legal maximum-size attachments exceed 16 MiB once encoded as JSON.
    sqlx::query(
        "WITH ticket AS (
             INSERT INTO tickets(account_id,request_key,category,subject)
             VALUES($1,uuidv7(),'account','Large export') RETURNING id
         )
         INSERT INTO ticket_screenshots(ticket_id,uploader_id,request_key,mime_type,content)
         SELECT ticket.id,$1,uuidv7(),'image/png',decode(repeat('ff',8388608),'hex')
         FROM ticket CROSS JOIN generate_series(1,2)",
    )
    .bind(owner)
    .execute(&pool)
    .await?;
    let ready = app.oneshot(post()?).await?;
    assert_eq!(ready.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(ready.into_body(), 40 * 1024 * 1024).await?;
    assert!(bytes.len() > MAX_JOURNAL_EXPORT_BYTES);
    let document: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        document["ticket_screenshots"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(document["journal"]["g9"]["owner"], owner.to_string());
    deadline_database::close(pool, admin, schema).await?;
    Ok(())
}
