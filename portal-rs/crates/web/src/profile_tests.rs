use super::*;
use axum::{
    Extension,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::Request,
    routing::post,
};
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, time::Duration};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const CSRF: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const SOURCE: &str = "oteryn:character-authority:primary";

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    token: &str,
    form: &str,
) -> Result<Response, Box<dyn std::error::Error>> {
    Ok(app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .extension(ConnectInfo("192.0.2.64:443".parse::<SocketAddr>()?))
                .header(header::COOKIE, format!("__Host-oteryn_session={token}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form.to_owned()))?,
        )
        .await?)
}

async fn wait_for_blocker(pool: &PgPool, pid: i32, query: &str) -> TestResult {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                  WHERE $1=ANY(pg_blocking_pids(pid)) AND query LIKE $2)",
            )
            .bind(pid)
            .bind(query)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn postgres_profile_save_requires_live_browser_session() -> TestResult {
    const CHILD: &str = "OTERYN_TEST_PROFILE_SESSION_CHILD";
    let Ok(enabled) = std::env::var(CHILD) else {
        for flag in ["false", "true"] {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "profile_tests::postgres_profile_save_requires_live_browser_session",
                    "--nocapture",
                ])
                .env(CHILD, flag)
                .env("OTERYN_CHARACTER_PROFILES_ENABLED", flag)
                .env("OTERYN_ACCOUNT_OVERVIEW_ENABLED", "true")
                .env("OTERYN_LCFA_ENABLED", "true")
                .env("OTERYN_ENV", "testing")
                .env("OTERYN_LCFA_SOURCE_AUTHORITY", SOURCE)
                .output()?;
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed;"),
                "profiles enabled={flag}\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
        return Ok(());
    };
    exercise_profile_session(enabled == "true").await
}

async fn exercise_profile_session(enabled: bool) -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = auth_test_database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let account = oteryn_identity::AccountId::now_v7();
    let other = oteryn_identity::AccountId::now_v7();
    let character = oteryn_identity::AccountId::now_v7();
    let pool = &db.pool;
    for actor in [account, other] {
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
                     VALUES($1,$1::text||'@example.invalid','test','active','en',now())",
        )
        .bind(actor)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,
                     projection_revision,source_observed_at,content_digest)
                     VALUES($1,$2,'1','1',extract(epoch FROM now())::bigint,$3)",
        )
        .bind(actor)
        .bind(SOURCE)
        .bind(vec![0u8; 32])
        .execute(pool)
        .await?;
    }
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority=$1,
                 complete_through=extract(epoch FROM now())::bigint,observed_at=extract(epoch FROM now())::bigint WHERE id=1")
        .bind(SOURCE).execute(pool).await?;
    sqlx::query(
        "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
                 VALUES($1,$2,$3,'Aldric','AVAILABLE')",
    )
    .bind(account)
    .bind(character)
    .bind(oteryn_identity::AccountId::now_v7())
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO character_profiles(account_id,character_id,comment) VALUES($1,$2,'Existing')",
    )
    .bind(account)
    .bind(character)
    .execute(pool)
    .await?;

    let app = router_with_portal_entry_points(AppState { db: pool.clone() }, "static");
    // Run the same CSRF and durable revocation as the login adapter in a separate request.
    let logout = Router::new()
        .route(
            "/logout",
            post(
                |Extension(session): Extension<session::BrowserSession>| async move {
                    match session::rotate(&session, session::PrivilegeChange::LogoutUnlessRotated)
                        .await
                    {
                        Ok(()) => StatusCode::NO_CONTENT,
                        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
                    }
                },
            ),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            session::SessionLayer::new(pool.clone()),
            session::middleware,
        ));

    let snapshot = || {
        sqlx::query_as::<_, (String, bool, i64, i64)>(
            "SELECT p.comment, a.character_profiles_hidden, a.privacy_revision,
                (SELECT count(*) FROM character_profile_events e WHERE e.account_id=a.id)
             FROM accounts a JOIN character_profiles p ON p.account_id=a.id WHERE p.character_id=$1",
        ).bind(character).fetch_one(pool)
    };
    let original = snapshot().await?;
    let form = format!(
        "_csrf={CSRF}&comment=Updated&is_main_character=1&rendered_hide_all_characters=0&hide_all_characters=1"
    );
    let owner_token = "1".repeat(64);
    let other_token = "2".repeat(64);
    for (token, actor) in [(&owner_token, account), (&other_token, other)] {
        insert_session(pool, token, actor).await?;
    }
    for lang in ["pl", "en"] {
        let path = format!("/{lang}/account/characters/Aldric/profile");
        let page = request(&app, "GET", &path, &owner_token, "").await?;
        assert_eq!(
            page.status(),
            if enabled {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            }
        );
        let overview = app
            .clone()
            .oneshot(
                Request::get("/account")
                    .header(header::ACCEPT_LANGUAGE, lang)
                    .header(
                        header::COOKIE,
                        format!("__Host-oteryn_session={owner_token}"),
                    )
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(overview.status(), StatusCode::OK);
        let html = String::from_utf8(
            to_bytes(overview.into_body(), MAX_BODY_BYTES)
                .await?
                .to_vec(),
        )?;
        assert_eq!(html.contains(&path), enabled);
        if !enabled {
            assert_eq!(
                request(&app, "POST", &path, &owner_token, &form)
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
        }
    }

    if enabled {
        let pl = "/pl/account/characters/Aldric/profile";
        let en = "/en/account/characters/Aldric/profile";
        assert_eq!(
            request(&app, "POST", en, &owner_token, "comment=NoToken")
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(&app, "POST", pl, &other_token, &form)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            request(
                &app,
                "PUT",
                en,
                &owner_token,
                &format!("_csrf={CSRF}&hidden=invalid")
            )
            .await?
            .status(),
            StatusCode::UNPROCESSABLE_ENTITY,
        );

        for (i, (method, path)) in [
            ("POST", pl),
            ("PUT", en),
            ("POST", "/account/characters/Aldric/profile"),
        ]
        .into_iter()
        .enumerate()
        {
            let token = format!("{:064x}", i + 100);
            insert_session(pool, &token, account).await?;
            let mut blocker = pool.begin().await?;
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *blocker)
                .await?;
            // Admission's FOR SHARE succeeds. Only the write transaction waits.
            sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
                .bind(account)
                .execute(&mut *blocker)
                .await?;
            let revoke = async {
                wait_for_blocker(pool, pid, "SELECT status FROM accounts%FOR UPDATE").await?;
                if i == 0 {
                    assert_eq!(
                        request(&logout, "POST", "/logout", &token, &format!("_csrf={CSRF}"))
                            .await?
                            .status(),
                        StatusCode::NO_CONTENT
                    );
                } else {
                    let hash = Sha256::digest(token.as_bytes()).to_vec();
                    let sql = if i == 1 {
                        "UPDATE web_sessions SET idle_expires_at=clock_timestamp()-interval '1 second' WHERE id_hash=$1"
                    } else {
                        "UPDATE web_sessions SET absolute_expires_at=clock_timestamp()-interval '1 second' WHERE id_hash=$1"
                    };
                    assert_eq!(
                        sqlx::query(sql)
                            .bind(hash)
                            .execute(pool)
                            .await?
                            .rows_affected(),
                        1
                    );
                }
                blocker.commit().await?;
                Ok(())
            };
            let (response, ()) =
                tokio::try_join!(request(&app, method, path, &token, &form), revoke)?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
            assert_eq!(snapshot().await?, original);
            assert_eq!(
                request(&app, method, path, &token, &form).await?.status(),
                StatusCode::FORBIDDEN
            );
        }

        // The live owner can retry with an older form that has no account privacy baseline.
        let mut blocker = pool.begin().await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await?;
        sqlx::query("SELECT id FROM character_profiles WHERE character_id=$1 FOR UPDATE")
            .bind(character)
            .execute(&mut *blocker)
            .await?;
        let prove_session_locked = async {
            wait_for_blocker(pool, pid, "INSERT INTO character_profiles%").await?;
            let probe =
                sqlx::query("SELECT id_hash FROM web_sessions WHERE id_hash=$1 FOR UPDATE NOWAIT")
                    .bind(Sha256::digest(owner_token.as_bytes()).to_vec())
                    .fetch_one(pool)
                    .await;
            assert_eq!(
                probe
                    .err()
                    .and_then(|e| e.as_database_error()?.code().map(|v| v.into_owned()))
                    .as_deref(),
                Some("55P03")
            );
            blocker.commit().await?;
            Ok(())
        };
        let old_form = format!("_csrf={CSRF}&comment=Updated");
        let (success, ()) = tokio::try_join!(
            request(&app, "PUT", en, &owner_token, &old_form),
            prove_session_locked
        )?;
        assert_eq!(success.status(), StatusCode::SEE_OTHER);
        assert_eq!(success.headers()[header::LOCATION], en);
        assert_eq!(
            snapshot().await?,
            ("Updated".into(), original.1, original.2 + 1, original.3 + 1)
        );
        let reopened = router_with_portal_entry_points(AppState { db: pool.clone() }, "static");
        let page = request(&reopened, "GET", pl, &owner_token, "").await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(page.into_body(), MAX_BODY_BYTES).await?.to_vec())?;
        assert!(html.contains("Updated"));
    } else {
        assert_eq!(snapshot().await?, original);
    }
    db.close().await
}

async fn insert_session(
    pool: &PgPool,
    token: &str,
    account: oteryn_identity::AccountId,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
         VALUES($1,$2,$3,'test',now()+interval '30 minutes',now()+interval '1 day')",
    ).bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account).bind(CSRF).execute(pool).await?;
    Ok(())
}
