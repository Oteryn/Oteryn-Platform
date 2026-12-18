use super::*;
use axum::{
    Extension, Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use oteryn_web::csrf::CsrfConfig;
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const PUBLIC_ORIGIN: &str = "https://players.example.test";
const CONFIGURED_ORIGIN: &str = "https://players.example.test/";

#[test]
fn plain_text_limits_and_markup() {
    assert!(matches!(
        plain_reply("  Łódź & 2 < 3\nSecond line.  "),
        Ok("Łódź & 2 < 3\nSecond line.")
    ));
    assert!(plain_reply(&"ż".repeat(2000)).is_ok());
    for invalid in [
        "",
        "   ",
        "embedded\0control",
        "<strong>HTML</strong>",
        "[link](/en/)",
        "**emphasis**",
        "## Title",
        "~~~\ncode\n~~~",
        &"a".repeat(2001),
    ] {
        assert!(
            matches!(plain_reply(invalid), Err(Error::Invalid)),
            "{invalid}"
        );
    }
}

async fn account(pool: &PgPool, role: Option<&str>) -> TestResult<CheckContext> {
    let account = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
                 VALUES($1,$2,'test-only','active','en',now())",
    )
    .bind(account)
    .bind(format!("{account}@example.invalid"))
    .execute(pool)
    .await?;
    if let Some(role) = role {
        sqlx::query(
            "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
        )
        .bind(account)
        .bind(role)
        .execute(pool)
        .await?;
    }
    Ok(CheckContext {
        account,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(crate::test_staff::proof(pool, account).await?),
    })
}

#[tokio::test]
async fn postgres_article_discussion_lifecycle() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        return Ok(());
    };
    let root = PgPool::connect(&url).await?;
    let schema = format!("discussion_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let path = format!("SET search_path TO {schema}");
    let pool = PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query(AssertSqlSafe(path)).execute(conn).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    let result = lifecycle(&pool).await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    result
}

async fn lifecycle(pool: &PgPool) -> TestResult {
    oteryn_db::migrate(pool).await?;
    let author = account(pool, None).await?;
    let editor = account(pool, Some("content_editor")).await?;
    let author_hash = author.session_proof.ok_or("author session")?.session_hash;
    let editor_hash = editor.session_proof.ok_or("editor session")?.session_hash;
    let slug = "published-article";
    sqlx::query(
        "INSERT INTO news(slug,title,body,published_at,title_pl,body_pl,
                      translation_published_at,translation_source_updated_at)
                 VALUES($1,'Publication','Body',now(),'Publikacja','Treść',now(),now()),
                       ('draft','Draft','Body',NULL,NULL,NULL,NULL,NULL)",
    )
    .bind(slug)
    .execute(pool)
    .await?;
    let auth =
        MutationAuthorization::new(std::sync::Arc::new(oteryn_admin::rbac::Authorizer::new(
            pool.clone(),
            oteryn_admin::web::PortalIdentity::configured(pool.clone()),
        )));
    let article_reply = Write::Reply("A reply with 2 < 3");
    assert!(matches!(
        write(
            pool,
            "en",
            "draft",
            author.account,
            &author_hash,
            Write::Reply("Draft reply")
        )
        .await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        write(
            pool,
            "en",
            slug,
            author.account,
            &author_hash,
            Write::Reply("**markup**")
        )
        .await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        write(
            pool,
            "en",
            slug,
            author.account,
            &[],
            Write::Reply("Stale session")
        )
        .await,
        Err(Error::Forbidden)
    ));
    write(
        pool,
        "en",
        slug,
        author.account,
        &author_hash,
        article_reply,
    )
    .await?;
    let id: Uuid = sqlx::query_scalar("SELECT id FROM news_discussion_replies")
        .fetch_one(pool)
        .await?;

    let app = super::super::configured_router_from(pool.clone(), &|key| match key {
        "OTERYN_PUBLIC_ORIGIN" => Some(CONFIGURED_ORIGIN.into()),
        "OTERYN_ADMIN_PANEL" => Some("true".into()),
        "OTERYN_ADMIN_HOST" => Some("staff.example.test".into()),
        "OTERYN_MFA_KEY" => Some("11".repeat(32)),
        _ => None,
    })?
    // The portal applies register::configured after merging the news router.
    .layer(Extension(CsrfConfig {
        trusted_origins: vec![CONFIGURED_ORIGIN.into()],
        ..Default::default()
    }));
    let staff_path = format!("/admin/news/discussions/{id}?lang=pl");
    let visit_review = async |host, cookie: &str| {
        let response = app
            .clone()
            .oneshot(
                Request::get(&staff_path)
                    .header(header::HOST, host)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?;
        Ok::<_, Box<dyn std::error::Error>>(response)
    };
    let anonymous = visit_review("staff.example.test", "").await?;
    assert_eq!(anonymous.status(), StatusCode::SEE_OTHER);

    let bearer = hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()));
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token)
         VALUES($1,now()+interval '1 hour',now()+interval '1 day','discussion-review',$2)",
    )
    .bind(Sha256::digest(bearer.as_bytes()).to_vec())
    .bind("a".repeat(64))
    .execute(pool)
    .await?;
    let cookie = format!("{}={bearer}", oteryn_web::session::COOKIE_NAME);
    crate::test_staff::browser(pool, editor.account, &cookie).await?;
    let wrong_host = visit_review("players.example.test", &cookie).await?;
    assert_eq!(wrong_host.status(), StatusCode::NOT_FOUND);
    let review = visit_review("staff.example.test", &cookie).await?;
    assert_eq!(review.status(), StatusCode::OK);
    let html = axum::body::to_bytes(review.into_body(), 64 * 1024).await?;
    let href = format!("https://players.example.test/en/news/{slug}/discussion");
    assert!(String::from_utf8_lossy(&html).contains(&format!("href=\"{href}\"")));
    let linked = app
        .clone()
        .oneshot(Request::get(&href).body(Body::empty())?)
        .await?;
    assert_eq!(linked.status(), StatusCode::OK);

    let without_panel = super::super::configured_router_from(pool.clone(), &|key| match key {
        "OTERYN_PUBLIC_ORIGIN" => Some(CONFIGURED_ORIGIN.into()),
        "OTERYN_ADMIN_HOST" => Some("staff.example.test".into()),
        _ => None,
    })?;
    for path in [
        "/admin/news",
        "/admin/news/discussions",
        staff_path.as_str(),
    ] {
        let disabled = without_panel
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::HOST, "staff.example.test")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(disabled.status(), StatusCode::NOT_FOUND, "{path}");
    }

    let encoded = "A reply with 2 &#60; 3";
    for lang in ["en", "pl"] {
        let response = app
            .clone()
            .oneshot(Request::get(format!("/{lang}/news/{slug}/discussion")).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = axum::body::to_bytes(response.into_body(), 64 * 1024).await?;
        assert!(!String::from_utf8_lossy(&html).contains("A reply with"));
    }
    let public_without_panel = without_panel
        .oneshot(Request::get(&href).body(Body::empty())?)
        .await?;
    assert_eq!(public_without_panel.status(), StatusCode::OK);
    browser_replies_with_trailing_slash(pool, &app, slug, &cookie).await?;

    let malformed = app
        .clone()
        .oneshot(Request::get("/en/news/not_a_slug/discussion").body(Body::empty())?)
        .await?;
    assert_eq!(malformed.status(), StatusCode::NOT_FOUND);
    let edit = Edit {
        body: "A corrected reply".into(),
        revision: 1,
    };
    assert!(matches!(
        write(
            pool,
            "en",
            slug,
            editor.account,
            &editor_hash,
            Write::Edit(id, &edit)
        )
        .await,
        Err(Error::NotFound)
    ));
    let publish = Review {
        decision: Decision::Publish,
        revision: 1,
        reason: "Meets article rules".into(),
    };
    assert!(matches!(
        moderate(pool, &auth, author, id, &publish).await,
        Err(Error::Forbidden)
    ));
    moderate(pool, &auth, editor, id, &publish).await?;
    let response = app
        .clone()
        .oneshot(Request::get(format!("/pl/news/{slug}/discussion")).body(Body::empty())?)
        .await?;
    let html = axum::body::to_bytes(response.into_body(), 64 * 1024).await?;
    assert!(String::from_utf8_lossy(&html).contains(encoded));
    assert!(matches!(
        moderate(pool, &auth, editor, id, &publish).await,
        Err(Error::Conflict)
    ));

    let edit = Edit {
        revision: 2,
        ..edit
    };
    write(
        pool,
        "pl",
        slug,
        author.account,
        &author_hash,
        Write::Edit(id, &edit),
    )
    .await?;
    moderate(
        pool,
        &auth,
        editor,
        id,
        &Review {
            revision: 3,
            ..publish
        },
    )
    .await?;
    moderate(
        pool,
        &auth,
        editor,
        id,
        &Review {
            decision: Decision::Hide,
            revision: 4,
            reason: "Removed after review".into(),
        },
    )
    .await?;
    let edit = Edit {
        revision: 5,
        ..edit
    };
    assert!(matches!(
        write(
            pool,
            "en",
            slug,
            author.account,
            &author_hash,
            Write::Edit(id, &edit)
        )
        .await,
        Err(Error::Conflict)
    ));
    for _ in 1..HOURLY_LIMIT {
        write(
            pool,
            "en",
            slug,
            author.account,
            &author_hash,
            Write::Reply("Another reply"),
        )
        .await?;
    }
    assert!(matches!(
        write(
            pool,
            "en",
            slug,
            author.account,
            &author_hash,
            Write::Reply("Over quota")
        )
        .await,
        Err(Error::Limit)
    ));
    sqlx::query(
        "UPDATE news SET published_at=now()-interval '2 days',
                         translation_published_at=now()-interval '2 days',
                         expires_at=now()-interval '1 day'
         WHERE slug=$1",
    )
    .bind(slug)
    .execute(pool)
    .await?;
    let review = visit_review("staff.example.test", &cookie).await?;
    assert_eq!(review.status(), StatusCode::OK);
    let html = axum::body::to_bytes(review.into_body(), 64 * 1024).await?;
    assert!(!String::from_utf8_lossy(&html).contains(&href));

    let expired = app
        .clone()
        .oneshot(Request::get(format!("/en/news/{slug}/discussion")).body(Body::empty())?)
        .await?;
    assert_eq!(expired.status(), StatusCode::NOT_FOUND);
    assert!(matches!(
        write(
            pool,
            "en",
            slug,
            author.account,
            &author_hash,
            Write::Reply("Expired reply")
        )
        .await,
        Err(Error::NotFound)
    ));
    let pending: Uuid = sqlx::query_scalar(
        "SELECT id FROM news_discussion_replies WHERE status='pending' ORDER BY id LIMIT 1",
    )
    .fetch_one(pool)
    .await?;
    assert!(matches!(
        moderate(
            pool,
            &auth,
            editor,
            pending,
            &Review {
                decision: Decision::Publish,
                revision: 1,
                reason: "Expired article".into(),
            }
        )
        .await,
        Err(Error::Conflict)
    ));
    sqlx::query("UPDATE news SET expires_at=NULL WHERE slug=$1")
        .bind(slug)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,created_by)
                 VALUES($1,'suspension','active','Fixture suspension',now(),now()+interval '1 day',$2)")
        .bind(author.account).bind(editor.account).execute(pool).await?;
    assert!(matches!(
        write(
            pool,
            "en",
            slug,
            author.account,
            &author_hash,
            Write::Reply("Suspended reply")
        )
        .await,
        Err(Error::Forbidden)
    ));
    sqlx::query("DELETE FROM news WHERE slug=$1")
        .bind(slug)
        .execute(pool)
        .await?;
    let response = app
        .oneshot(Request::get(format!("/en/news/{slug}/discussion")).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let history: Vec<String> = sqlx::query_scalar(
        "SELECT after->>'status' FROM audit_log
        WHERE target=$1 AND action='news.discussion.moderated' ORDER BY id",
    )
    .bind(id.to_string())
    .fetch_all(pool)
    .await?;
    assert_eq!(history, ["published", "published", "hidden"]);
    Ok(())
}

#[tokio::test]
async fn discussion_reply_and_edit_reject_session_revoked_during_write_wait()
-> crate::last_wait_tests::TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = crate::last_wait_tests::TestDb::open().await?;
    let pool = &db.pool;
    let author: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('discussion-player@example.invalid','test-only','active','en',now()) RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    let news: Uuid = sqlx::query_scalar(
        "INSERT INTO news(slug,title,body,published_at)
         VALUES('session-wait','Publication','Body',now()) RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    let origin = "https://players.example.test";
    let app = super::web::public_routes(pool.clone(), &crate::news::PublicOrigin::new(Some(origin)));
    let path = "/en/news/session-wait/discussion";
    for (edit, revoke) in [(false, true), (false, false), (true, true), (true, false)] {
        let (proof, cookie) = crate::test_staff::proof_with_cookie(pool, author).await?;
        let csrf: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(proof.session_hash.as_slice())
                .fetch_one(pool)
                .await?;
        let mut blocker = pool.begin().await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await?;
        let request = if edit {
            let reply: Uuid = sqlx::query_scalar(
                "SELECT id FROM news_discussion_replies WHERE news_id=$1 FOR UPDATE",
            )
            .bind(news)
            .fetch_one(&mut *blocker)
            .await?;
            Request::post(format!("{path}/{reply}/edit"))
        } else {
            sqlx::query("SELECT id FROM news WHERE id=$1 FOR UPDATE")
                .bind(news)
                .execute(&mut *blocker)
                .await?;
            Request::post(path)
        };
        let body = if edit { "Edited" } else { "Original" };
        let request = request
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, origin)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("body={body}&revision=1&_csrf={csrf}")))?;
        let pending = tokio::spawn(app.clone().oneshot(request));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(pool)
            .await?
            {
                tokio::task::yield_now().await;
            }
            Ok::<_, sqlx::Error>(())
        })
        .await??;
        if revoke {
            sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
                .bind(proof.session_hash.as_slice())
                .execute(pool)
                .await?;
        }
        blocker.rollback().await?;
        let response = pending.await??;
        assert_eq!(
            response.status(),
            if revoke {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::SEE_OTHER
            }
        );
        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT body,revision FROM news_discussion_replies WHERE news_id=$1")
                .bind(news)
                .fetch_all(pool)
                .await?;
        match (edit, revoke) {
            (false, true) => assert!(rows.is_empty()),
            (true, false) => assert_eq!(rows, [("Edited".into(), 2)]),
            _ => assert_eq!(rows, [("Original".into(), 1)]),
        }
    }
    db.close().await
}

async fn browser_replies_with_trailing_slash(
    pool: &PgPool,
    app: &Router,
    slug: &str,
    staff_cookie: &str,
) -> TestResult {
    let player = account(pool, None).await?.account;
    let bearer = format!("{:x}", Sha256::digest(Uuid::now_v7().as_bytes()));
    let token = "a".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                                  user_agent_summary,csrf_token,authorization_generation)
         SELECT $1,id,now()+interval '1 hour',now()+interval '1 day',
                'discussion-player',$2,native_security_generation
         FROM accounts WHERE id=$3",
    )
    .bind(Sha256::digest(bearer.as_bytes()).to_vec())
    .bind(&token)
    .bind(player)
    .execute(pool)
    .await?;
    let cookie = format!("{}={bearer}", oteryn_web::session::COOKIE_NAME);
    let get = async |url: &str, host: &str, cookie: &str| -> TestResult<String> {
        let response = app
            .clone()
            .oneshot(
                Request::get(url)
                    .header(header::HOST, host)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = axum::body::to_bytes(response.into_body(), 64 * 1024).await?;
        Ok(String::from_utf8(html.to_vec())?)
    };
    let post =
        async |app: &Router, url: &str, origin: &str, token: &str, fields: &str| -> TestResult<_> {
            Ok(app
                .clone()
                .oneshot(
                    Request::post(url)
                        .header(header::ORIGIN, origin)
                        .header(header::COOKIE, &cookie)
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(format!("_csrf={token}&{fields}")))?,
                )
                .await?
                .status())
        };
    let replies = async || -> TestResult<Vec<(Uuid, String, String, i64)>> {
        Ok(sqlx::query_as(
            "SELECT id,body,status,revision FROM news_discussion_replies
             WHERE author_id=$1 ORDER BY id",
        )
        .bind(player)
        .fetch_all(pool)
        .await?)
    };

    let mut expected = Vec::new();
    let unconfigured = super::super::configured_router_from(pool.clone(), &|_| None)?
        .layer(Extension(CsrfConfig::default()));
    assert_eq!(
        post(
            &unconfigured,
            &format!("/en/news/{slug}/discussion"),
            "http://localhost:3000",
            &token,
            "body=Refused"
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    for lang in ["en", "pl"] {
        let path = format!("/{lang}/news/{slug}/discussion");
        let url = format!("{PUBLIC_ORIGIN}{path}");
        let html = get(&url, "players.example.test", &cookie).await?;
        assert!(html.contains(&format!("action=\"{path}\"")));
        assert!(html.contains(&format!("name=\"_csrf\" value=\"{token}\"")));
        for (origin, token) in [
            ("https://staff.example.test", token.as_str()),
            (PUBLIC_ORIGIN, "invalid"),
        ] {
            assert_eq!(
                post(app, &url, origin, token, "body=Refused").await?,
                StatusCode::FORBIDDEN,
                "{lang} submit"
            );
        }
        assert_eq!(replies().await?, expected);
        assert_eq!(
            post(
                app,
                &url,
                PUBLIC_ORIGIN,
                &token,
                &format!("body=Reply+{lang}")
            )
            .await?,
            StatusCode::SEE_OTHER,
            "{lang} submit from the browser's serialized origin"
        );
        let rows = replies().await?;
        assert_eq!(rows.len(), expected.len() + 1);
        let id = rows[expected.len()].0;
        expected.push((id, format!("Reply {lang}"), "pending".into(), 1));
        assert_eq!(rows, expected);

        let edit_path = format!("{path}/{id}/edit?page=1");
        let html = get(&url, "players.example.test", &cookie).await?;
        assert!(html.contains(&format!("action=\"{edit_path}\"")));
        assert!(html.contains(&format!("Reply {lang}")));
        let edit_url = format!("{PUBLIC_ORIGIN}{edit_path}");
        let fields = format!("body=Edited+{lang}&revision=1");
        for (origin, token) in [
            ("https://staff.example.test", token.as_str()),
            (PUBLIC_ORIGIN, "invalid"),
        ] {
            assert_eq!(
                post(app, &edit_url, origin, token, &fields).await?,
                StatusCode::FORBIDDEN,
                "{lang} edit"
            );
        }
        assert_eq!(replies().await?, expected);
        assert_eq!(
            post(app, &edit_url, PUBLIC_ORIGIN, &token, &fields).await?,
            StatusCode::SEE_OTHER,
            "{lang} edit from the browser's serialized origin"
        );
        assert_eq!(
            post(app, &edit_url, PUBLIC_ORIGIN, &token, &fields).await?,
            StatusCode::CONFLICT,
            "{lang} replay of the old revision"
        );
        *expected.last_mut().ok_or("created reply missing")? =
            (id, format!("Edited {lang}"), "pending".into(), 2);
        assert_eq!(replies().await?, expected);
        let html = get(&url, "players.example.test", &cookie).await?;
        assert!(html.contains(&format!("Edited {lang}")));

        let queue = get(
            "/admin/news/discussions",
            "staff.example.test",
            staff_cookie,
        )
        .await?;
        let review_path = format!("/admin/news/discussions/{id}?lang={lang}");
        assert!(queue.contains(&format!("/admin/news/discussions/{id}?lang=")));
        let review = get(&review_path, "staff.example.test", staff_cookie).await?;
        assert!(review.contains(&format!("Edited {lang}")));
    }
    Ok(())
}
