use super::{ProfileFixture, profile_fixture_with_schema, wait_for_profile_lock};
use crate::restore::operator::{Decision, Operator, Recorded};
use crate::restore::{Restore, Settings};
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use sha2::{Digest, Sha256};
use std::{future::Future, net::SocketAddr, process::Command, sync::Arc};
use tokio::sync::Notify;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const TEST: &str = "profile::tests::disposition::profile_routes_during_restore_disposition";
const RUN: &str = "OTERYN_TEST_PROFILE_DISPOSITION";
const ORIGIN: &str = "https://portal.example.test";
const OWNER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OPERATOR: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const CSRF: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

#[tokio::test]
async fn profile_routes_during_restore_disposition() -> TestResult {
    // Run the real router under both flag values without mutating process globals.
    let Ok(flag) = std::env::var(RUN) else {
        if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
            eprintln!("Skipping PostgreSQL profile test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(());
        }
        for enabled in ["false", "true"] {
            let child = Command::new(std::env::current_exe()?)
                .args(["--exact", TEST, "--nocapture"])
                .env(RUN, enabled)
                .env("OTERYN_CHARACTER_PROFILES_ENABLED", enabled)
                .env("OTERYN_ACCOUNT_OVERVIEW_ENABLED", "true")
                .env("OTERYN_LCFA_ENABLED", "true")
                .env(
                    "OTERYN_LCFA_SOURCE_AUTHORITY",
                    "oteryn:character-authority:primary",
                )
                .env("OTERYN_PUBLIC_ORIGIN", ORIGIN)
                .env("OTERYN_ENV", "testing")
                .status()?;
            assert!(child.success(), "profile flags enabled={enabled}: {child}");
        }
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let fixture = profile_fixture_with_schema(true)
        .await?
        .ok_or("missing database")?;
    let result = exercise(&fixture, flag == "true").await;
    fixture.pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA {} CASCADE",
        fixture.schema
    )))
    .execute(&fixture.admin)
    .await?;
    result
}

async fn exercise(fixture: &ProfileFixture, enabled: bool) -> TestResult {
    let ProfileFixture {
        account,
        other: actor,
        one: character,
        ..
    } = *fixture;
    let pool = &fixture.pool;
    for (id, token) in [(account, OWNER), (actor, OPERATOR)] {
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
             VALUES ($1,$2,$3,'test',now()+interval '30 minutes',now()+interval '1 day')",
        )
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(id)
        .bind(CSRF)
        .execute(pool)
        .await?;
    }
    let role: Uuid = sqlx::query_scalar(
        "INSERT INTO roles (key) VALUES ('profile_restore_operator') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query("INSERT INTO role_permissions (role_id,permission) VALUES ($1,'admin.access'),($1,'game.player.manage')")
        .bind(role).execute(pool).await?;
    sqlx::query("INSERT INTO account_roles (account_id,role_id) VALUES ($1,$2)")
        .bind(actor)
        .bind(role)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE account_character_feed SET complete_through=floor(extract(epoch FROM now())), observed_at=floor(extract(epoch FROM now())) WHERE id=1")
        .execute(pool).await?;
    sqlx::query("INSERT INTO character_profiles(account_id,character_id,comment) VALUES ($1,$2,'Previous comment')")
        .bind(account).bind(character).execute(pool).await?;
    if enabled {
        // Force one retry after the contended save acquires its fences. The
        // sequence records attempts even when the first transaction rolls back.
        sqlx::raw_sql(
            "CREATE SEQUENCE profile_retry_attempts;
             CREATE FUNCTION profile_retry_once() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF nextval('profile_retry_attempts') = 1 THEN
                     RAISE EXCEPTION 'test serialization failure' USING ERRCODE='40001';
                 END IF;
                 RETURN NEW;
             END;
             $$;
             CREATE TRIGGER profile_retry_once BEFORE UPDATE ON character_profiles FOR EACH ROW
             WHEN (NEW.comment = 'Saved-en-PUT') EXECUTE FUNCTION profile_retry_once();",
        )
        .execute(pool)
        .await?;
    }
    let app = oteryn_web::router(oteryn_web::AppState { db: pool.clone() }, "static");
    let mut comment = "Previous comment".to_owned();
    let mut saves = 0;
    for lang in ["en", "pl"] {
        let path = format!("/{lang}/account/characters/Aldric/profile");
        let mut overview_request = request(Method::GET, "/account", OWNER, "")?;
        overview_request.headers_mut().insert(
            header::ACCEPT_LANGUAGE,
            header::HeaderValue::from_static(lang),
        );
        let overview = app.clone().oneshot(overview_request).await?;
        assert_eq!(overview.status(), StatusCode::OK);
        let html = to_bytes(overview.into_body(), 65_536).await?;
        let html = std::str::from_utf8(&html)?;
        assert!(
            html.contains("Aldric"),
            "roster must remain available in {lang}"
        );
        assert_eq!(html.contains(&path), enabled);
        if !enabled {
            for method in [Method::GET, Method::POST, Method::PUT] {
                let response = app
                    .clone()
                    .oneshot(request(
                        method,
                        &path,
                        OWNER,
                        &format!("_csrf={CSRF}&comment=Disabled"),
                    )?)
                    .await?;
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            }
            continue;
        }

        // POST waits during preflight. PUT is paused after preflight, at rate
        // admission, so it reaches the save transaction while restore is held.
        for (method, decision) in [
            (Method::GET, Decision::Retain),
            (Method::POST, Decision::Retain),
            (Method::PUT, Decision::Resolve),
        ] {
            let saved = format!("Saved-{lang}-{method}");
            let response = overlap_disposition(
                fixture,
                decision,
                method == Method::PUT,
                app.clone().oneshot(request(
                    method.clone(),
                    &path,
                    OWNER,
                    &format!("_csrf={CSRF}&comment={saved}"),
                )?),
            )
            .await?;
            if method == Method::GET {
                assert_editor(response, lang, &comment).await?;
            } else {
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                assert_eq!(response.headers()[header::LOCATION], path);
                comment = saved;
                saves += 1;
            }
        }
        for (token, body, status) in [
            (OWNER, "comment=Missing+token".into(), StatusCode::FORBIDDEN),
            (
                OPERATOR,
                format!("_csrf={CSRF}&comment=Foreign"),
                StatusCode::NOT_FOUND,
            ),
            (
                OWNER,
                format!("_csrf={CSRF}&hidden=invalid"),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            let response = app
                .clone()
                .oneshot(request(Method::POST, &path, token, &body)?)
                .await?;
            assert_eq!(response.status(), status);
        }
        assert_editor(
            app.clone()
                .oneshot(request(Method::GET, &path, OWNER, "")?)
                .await?,
            lang,
            &comment,
        )
        .await?;
    }
    let durable: (String, i64, i64) = sqlx::query_as(
        "SELECT p.comment, a.privacy_revision,
                (SELECT count(*) FROM character_profile_events e WHERE e.account_id=a.id
                   AND e.event_type='character.profile_preferences_updated')
         FROM character_profiles p JOIN accounts a ON p.account_id=a.id WHERE p.character_id=$1",
    )
    .bind(character)
    .fetch_one(pool)
    .await?;
    assert_eq!(durable, (comment, saves, saves));
    if enabled {
        let attempts: i64 = sqlx::query_scalar("SELECT last_value FROM profile_retry_attempts")
            .fetch_one(pool)
            .await?;
        assert_eq!(attempts, 2);
    }
    Ok(())
}

fn request(method: Method, path: &str, token: &str, body: &str) -> TestResult<Request<Body>> {
    Ok(Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, format!("__Host-oteryn_session={token}"))
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .extension(ConnectInfo("192.0.2.10:50000".parse::<SocketAddr>()?))
        .body(Body::from(body.to_owned()))?)
}

async fn assert_editor(response: Response, lang: &str, comment: &str) -> TestResult {
    assert_eq!(response.status(), StatusCode::OK);
    let html = to_bytes(response.into_body(), 65_536).await?;
    let html = std::str::from_utf8(&html)?;
    assert!(html.contains(&format!("lang=\"{lang}\"")));
    assert!(html.contains(CSRF));
    assert!(html.contains(comment));
    Ok(())
}

async fn overlap_disposition(
    fixture: &ProfileFixture,
    decision: Decision,
    pause_save: bool,
    request: impl Future<Output = Result<Response, std::convert::Infallible>> + Send + 'static,
) -> TestResult<Response> {
    let pool = &fixture.pool;
    let actor = fixture.other;
    let event = Uuid::now_v7();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO character_restore_queue(restore_event_id,reason)
         VALUES($1,'character_authority.restore_notice_exchange_unavailable') RETURNING id",
    )
    .bind(event)
    .fetch_one(pool)
    .await?;
    if decision == Decision::Resolve {
        let generation: i64 = sqlx::query_scalar(
            "SELECT coalesce(max(new_recovery_generation)::bigint,3)+1 FROM character_restore_notices",
        ).fetch_one(pool).await?;
        let notice = include_str!("../../restore/fixtures/notice.json")
            .replace("018f2a10-0000-7000-8000-000000000001", &event.to_string())
            .replace("\"4\"", &format!("\"{generation}\""));
        Restore::new(
            pool.clone(),
            Settings {
                enabled: true,
                source_authority: "oteryn-game-eu1".into(),
                exchange_available: true,
                ..Settings::default()
            },
        )
        .notice(notice.as_bytes())
        .await?;
    }
    let version = Operator::new(pool.clone(), true)
        .inspect(actor, id - 1, 1)
        .await?
        .pop()
        .ok_or("missing review")?
        .version;

    let mut limiter_gate = pool.begin().await?;
    if pause_save {
        sqlx::query("LOCK TABLE web_rate_limits IN SHARE MODE")
            .execute(&mut *limiter_gate)
            .await?;
    }
    let start_request = Arc::new(Notify::new());
    let task = tokio::spawn({
        let start_request = start_request.clone();
        async move {
            start_request.notified().await;
            request.await
        }
    });
    if pause_save {
        start_request.notify_one();
        let gate_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *limiter_gate)
            .await?;
        wait_for_profile_lock(&fixture.admin, gate_pid).await?;
    }

    // Pause the real disposition after restore is held, just before issuance.
    // The operator and player use different accounts, so only the test holds up
    // the operator's account and the player's account remains available.
    let mut actor_gate = pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(actor)
        .execute(&mut *actor_gate)
        .await?;
    let gate_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *actor_gate)
        .await?;
    let disposition = tokio::spawn({
        let operator = Operator::new(pool.clone(), true);
        let version = version.clone();
        async move { operator.record(actor, id, &version, decision).await }
    });
    wait_for_profile_lock(&fixture.admin, gate_pid).await?;
    let operator_pid: i32 =
        sqlx::query_scalar("SELECT pid FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid))")
            .bind(gate_pid)
            .fetch_one(&fixture.admin)
            .await?;

    limiter_gate.commit().await?;
    if !pause_save {
        start_request.notify_one();
    }
    wait_for_profile_lock(&fixture.admin, operator_pid).await?;
    let account_free: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT id FROM accounts WHERE id=$1 FOR UPDATE SKIP LOCKED)",
    )
    .bind(fixture.account)
    .fetch_one(pool)
    .await?;
    actor_gate.commit().await?;
    let recorded = disposition.await?;
    let response = task.await??;
    assert!(
        account_free,
        "profile locked the player account before restore ({decision:?}, HTTP {}, disposition {recorded:?})",
        response.status()
    );
    assert_eq!(recorded?, Recorded::Applied);

    // A new operator instance sees the committed disposition and replays it once.
    assert_eq!(
        Operator::new(pool.clone(), true)
            .record(actor, id, &version, decision)
            .await?,
        Recorded::Replay
    );
    let (held, count): (bool, i64) = sqlx::query_as(
        "SELECT q.resolved_at IS NULL, count(a.id) FROM character_restore_queue q
         JOIN character_restore_dispositions d ON d.queue_id=q.id
         JOIN audit_log a ON a.id=d.audit_id AND a.actor=$2
             AND a.action='character.restore_queue.disposition'
         WHERE q.id=$1 GROUP BY q.id",
    )
    .bind(id)
    .bind(actor)
    .fetch_one(pool)
    .await?;
    assert_eq!((held, count), (decision == Decision::Retain, 1));
    Ok(response)
}
