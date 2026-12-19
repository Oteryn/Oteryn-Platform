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

fn new_reply(body: &str) -> Write<'_> {
    Write::Reply {
        body,
        submission_id: Some(Uuid::now_v7()),
    }
}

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
    with_discussion_db(lifecycle).await
}

#[tokio::test]
async fn postgres_review_link_refuses_reused_article_slug() -> TestResult {
    with_discussion_db(review_link_lifecycle).await
}

async fn with_discussion_db(test: impl AsyncFnOnce(&PgPool) -> TestResult) -> TestResult {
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
    let result = async {
        oteryn_db::migrate(&pool).await?;
        test(&pool).await
    }
    .await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    result
}

async fn lifecycle(pool: &PgPool) -> TestResult {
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
    let article_reply = new_reply("A reply with 2 < 3");
    assert!(matches!(
        write(
            pool,
            "en",
            "draft",
            author.account,
            &author_hash,
            new_reply("Draft reply")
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
            new_reply("**markup**")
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
            new_reply("Stale session")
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
    let (id, article): (Uuid, Uuid) =
        sqlx::query_as("SELECT id,news_id FROM news_discussion_replies")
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

    let cookie = browser_cookie(pool, editor.account).await?;
    let wrong_host = visit_review("players.example.test", &cookie).await?;
    assert_eq!(wrong_host.status(), StatusCode::NOT_FOUND);
    let review = visit_review("staff.example.test", &cookie).await?;
    assert_eq!(review.status(), StatusCode::OK);
    let html = axum::body::to_bytes(review.into_body(), 64 * 1024).await?;
    let href = format!("{PLAYER_ORIGIN}/en/news/{slug}/discussion?article_id={article}");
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
            new_reply("Another reply"),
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
            new_reply("Over quota")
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
    assert!(
        !String::from_utf8_lossy(&html)
            .contains(&format!("{PLAYER_ORIGIN}/en/news/{slug}/discussion"))
    );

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
            new_reply("Expired reply")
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
            new_reply("Suspended reply")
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
    let app =
        super::web::public_routes(pool.clone(), &crate::news::PublicOrigin::new(Some(origin)));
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
            .body(Body::from(format!(
                "body={body}&revision=1&submission_id={}&_csrf={csrf}",
                Uuid::now_v7()
            )))?;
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
    let bearer = hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()));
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
        assert!(html.contains("name=\"submission_id\""));
        let submission = Uuid::now_v7();
        let fields = format!("submission_id={submission}&body=Reply+{lang}");
        assert_eq!(
            post(
                app,
                &url,
                PUBLIC_ORIGIN,
                &token,
                &format!("body=Reply+{lang}")
            )
            .await?,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{lang} submit without a submission key"
        );
        // A form rendered before submission keys asks for a reload and keeps the text.
        let stale = app
            .clone()
            .oneshot(
                Request::post(&url)
                    .header(header::ORIGIN, PUBLIC_ORIGIN)
                    .header(header::COOKIE, &cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={token}&body=Typed+%3Cb%3Ereply%3C%2Fb%3E+{lang}"
                    )))?,
            )
            .await?;
        assert_eq!(stale.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let stale = String::from_utf8(
            axum::body::to_bytes(stale.into_body(), 64 * 1024)
                .await?
                .to_vec(),
        )?;
        assert!(
            stale.contains(if lang == "en" {
                "This form is out of date."
            } else {
                "Ten formularz jest nieaktualny."
            }),
            "{lang} stale form message"
        );
        assert!(
            stale.contains(&format!(
                "readonly>Typed &lt;b&gt;reply&lt;/b&gt; {lang}</textarea>"
            )),
            "{lang} typed reply kept"
        );
        assert!(
            stale.contains(&format!("href=\"{path}\"")),
            "{lang} reload link"
        );
        assert_eq!(replies().await?, expected);
        assert_eq!(
            post(app, &url, PUBLIC_ORIGIN, &token, &fields).await?,
            StatusCode::SEE_OTHER,
            "{lang} submit from the browser's serialized origin"
        );
        let rows = replies().await?;
        assert_eq!(rows.len(), expected.len() + 1);
        // A retried submission is acknowledged without creating another reply.
        assert_eq!(
            post(app, &url, PUBLIC_ORIGIN, &token, &fields).await?,
            StatusCode::SEE_OTHER,
            "{lang} retried submit"
        );
        assert_eq!(replies().await?, rows);
        assert_eq!(
            post(
                app,
                &url,
                PUBLIC_ORIGIN,
                &token,
                &format!("submission_id={submission}&body=Changed+{lang}")
            )
            .await?,
            StatusCode::CONFLICT,
            "{lang} reused submission key"
        );
        assert_eq!(replies().await?, rows);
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
const CSRF: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PLAYER_ORIGIN: &str = "https://players.example.test";
const STAFF_HOST: &str = "staff.example.test";

async fn browser_cookie(pool: &PgPool, actor: Uuid) -> TestResult<String> {
    let bearer = hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()));
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token)
         VALUES($1,now()+interval '1 hour',now()+interval '1 day','discussion-review',$2)",
    )
    .bind(Sha256::digest(bearer.as_bytes()).to_vec())
    .bind(CSRF)
    .execute(pool)
    .await?;
    let cookie = format!("{}={bearer}", oteryn_web::session::COOKIE_NAME);
    crate::test_staff::browser(pool, actor, &cookie).await?;
    Ok(cookie)
}

fn review_router(pool: &PgPool, staff_enabled: bool) -> TestResult<Router> {
    super::super::configured_router_from(pool.clone(), &|key| match key {
        "OTERYN_PUBLIC_ORIGIN" => Some(format!("{PLAYER_ORIGIN}/")),
        "OTERYN_ADMIN_PANEL" => Some(staff_enabled.to_string()),
        "OTERYN_ADMIN_HOST" => Some(STAFF_HOST.into()),
        "OTERYN_MFA_KEY" => Some("11".repeat(32)),
        _ => None,
    })
}

async fn get(app: &Router, url: &str, staff: Option<&str>) -> TestResult<(StatusCode, String)> {
    let mut request = Request::get(url);
    if let Some(cookie) = staff {
        request = request
            .header(header::HOST, STAFF_HOST)
            .header(header::COOKIE, cookie);
    }
    let response = app.clone().oneshot(request.body(Body::empty())?).await?;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 128 * 1024).await?;
    Ok((status, String::from_utf8(body.to_vec())?))
}

async fn post_staff(
    app: &Router,
    path: &str,
    cookie: &str,
    csrf: &str,
    data: &str,
) -> TestResult<StatusCode> {
    let response = app
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::HOST, STAFF_HOST)
                .header(header::ORIGIN, format!("https://{STAFF_HOST}"))
                .header(header::COOKIE, cookie)
                .header("x-csrf-token", csrf)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(data.to_owned()))?,
        )
        .await?;
    Ok(response.status())
}

async fn review_link_lifecycle(pool: &PgPool) -> TestResult {
    let reviewer = account(pool, Some("content_editor")).await?;
    let editor = account(pool, Some("content_editor")).await?;
    let author = account(pool, None).await?;
    let reviewer_cookie = browser_cookie(pool, reviewer.account).await?;
    let editor_cookie = browser_cookie(pool, editor.account).await?;
    let enabled = review_router(pool, true)?;
    let other_worker = review_router(pool, true)?;
    let disabled = review_router(pool, false)?;

    // Use the current row shape before any review link exists.
    let original: Uuid = sqlx::query_scalar(
        "INSERT INTO news(slug,title,body,published_at,title_pl,body_pl,
                          translation_published_at,translation_source_updated_at)
         VALUES('shared-slug','Original article','Body',now(),'Pierwszy artykuł','Treść',now(),now())
         RETURNING id",
    ).fetch_one(pool).await?;
    sqlx::query(
        "INSERT INTO news_discussion_replies(news_id,author_id,body,status)
         SELECT $1,$2,'Earlier reply','published' FROM generate_series(1,20)",
    )
    .bind(original)
    .bind(author.account)
    .execute(pool)
    .await?;
    let reply: Uuid = sqlx::query_scalar(
        "INSERT INTO news_discussion_replies(news_id,author_id,body)
         VALUES($1,$2,'Original reply') RETURNING id",
    )
    .bind(original)
    .bind(author.account)
    .fetch_one(pool)
    .await?;

    let mut opened = Vec::new();
    for lang in ["en", "pl"] {
        let queue = format!("/admin/news/discussions?lang={lang}");
        let detail = format!("/admin/news/discussions/{reply}?lang={lang}");
        for path in ["/admin/news", &queue, &detail] {
            let (status, html) = get(&disabled, path, Some(&reviewer_cookie)).await?;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert!(!html.contains("/discussion"));
        }
        let (status, html) = get(
            &enabled,
            &format!("/admin/news?lang={lang}"),
            Some(&reviewer_cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&format!(r#"href="{queue}""#)));
        let (status, html) = get(&enabled, &queue, Some(&reviewer_cookie)).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&format!(r#"href="{detail}""#)));
        let (status, html) = get(&enabled, &detail, Some(&reviewer_cookie)).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&format!(r#"action="{detail}""#)));
        let href = html
            .split_once(&format!(r#"href="{PLAYER_ORIGIN}/en/news/"#))
            .and_then(|(_, tail)| tail.split_once('"'))
            .map(|(path, _)| format!("{PLAYER_ORIGIN}/en/news/{path}"))
            .ok_or("review discussion link missing")?;
        let (status, html) = get(&enabled, &href, None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("Original article"));
        let (status, html) = get(&disabled, &href, None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("Original article"));
        opened.push((detail, href));
    }

    let news_form = |slug, title, title_pl| {
        format!(
            "reason=Review+news+change&request_key={}&slug={slug}&title={title}&body=Body&title_pl={title_pl}&body_pl=Tresc&published_at=2026-01-01T00%3A00%3A00Z&translation_published_at=2026-01-01T00%3A00%3A00Z",
            Uuid::now_v7()
        )
    };
    let revision = article_revision(&other_worker, &editor_cookie, original).await?;
    let rename_form = news_form("renamed", "Original+article", "Pierwszy+artykul");
    let rename = post_staff(
        &other_worker,
        &format!("/admin/news/{original}"),
        &editor_cookie,
        CSRF,
        &format!("expected_revision={revision}&{rename_form}"),
    )
    .await?;
    assert_eq!(rename, StatusCode::FOUND);
    let replacement = post_staff(
        &other_worker,
        "/admin/news",
        &editor_cookie,
        CSRF,
        &news_form("shared-slug", "Replacement+article", "Drugi+artykul"),
    )
    .await?;
    assert_eq!(replacement, StatusCode::FOUND);

    let restarted = review_router(pool, true)?;
    for (detail, stale_href) in &opened {
        for app in [&enabled, &restarted] {
            let (status, html) = get(app, stale_href, None).await?;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "an open review followed the reused slug"
            );
            assert!(!html.contains("Replacement article"));
        }
        let (status, html) = get(&restarted, detail, Some(&reviewer_cookie)).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&format!(
            r#"href="{PLAYER_ORIGIN}/en/news/renamed/discussion?article_id={original}""#
        )));
    }
    for (lang, replacement_title) in [("en", "Replacement article"), ("pl", "Drugi artykul")] {
        let plain = format!("/{lang}/news/shared-slug/discussion");
        let (status, html) = get(&restarted, &plain, None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(replacement_title));
        assert_eq!(
            get(&restarted, &format!("{plain}?article_id=invalid"), None)
                .await?
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            get(&restarted, &format!("{plain}?article_id={original}"), None)
                .await?
                .0,
            StatusCode::NOT_FOUND
        );
    }

    let (detail, _) = &opened[0];
    let publish = "decision=publish&revision=1&reason=Reviewed";
    assert_eq!(
        post_staff(&restarted, detail, &reviewer_cookie, "", publish).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_staff(&restarted, detail, &reviewer_cookie, CSRF, publish).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post_staff(&restarted, detail, &reviewer_cookie, CSRF, publish).await?,
        StatusCode::CONFLICT
    );
    let persisted: (Uuid, String, i64) =
        sqlx::query_as("SELECT news_id,status,revision FROM news_discussion_replies WHERE id=$1")
            .bind(reply)
            .fetch_one(pool)
            .await?;
    assert_eq!(persisted, (original, "published".into(), 2));
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='news.discussion.moderated' AND target=$1",
    )
    .bind(reply.to_string())
    .fetch_one(pool)
    .await?;
    assert_eq!(audits, 1);

    for lang in ["en", "pl"] {
        let renamed = format!("/{lang}/news/renamed/discussion?article_id={original}");
        let (status, html) = get(&restarted, &renamed, None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("Original reply"));
        assert!(html.contains(&format!(
            r#"href="?page=2&amp;article_id={original}#replies""#
        )));
        let (status, html) = get(&restarted, &format!("{renamed}&page=2"), None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&format!(
            r#"href="?page=1&amp;article_id={original}#replies""#
        )));
    }
    // Restoring the renamed revision withdraws the article. Its bound links
    // must still observe publication eligibility, and the old slug is still reused.
    let source: i64 = sqlx::query_scalar(
        "SELECT id FROM editorial_revisions WHERE kind='news' AND object_key=$1",
    )
    .bind(original.to_string())
    .fetch_one(pool)
    .await?;
    let revision = article_revision(&restarted, &editor_cookie, original).await?;
    let restore = format!("/admin/news/{original}/revisions/{source}/restore");
    assert_eq!(
        post_staff(
            &other_worker,
            &restore,
            &editor_cookie,
            CSRF,
            &format!("reason=Review+news+change&expected_revision={revision}")
        )
        .await?,
        StatusCode::FOUND
    );
    for (detail, stale_href) in &opened {
        assert_eq!(
            get(&restarted, stale_href, None).await?.0,
            StatusCode::NOT_FOUND
        );
        let (status, html) = get(&restarted, detail, Some(&reviewer_cookie)).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains("/news/renamed/discussion"));
    }
    for lang in ["en", "pl"] {
        let restored = format!("/{lang}/news/renamed/discussion?article_id={original}");
        assert_eq!(
            get(&restarted, &restored, None).await?.0,
            StatusCode::NOT_FOUND
        );
    }
    Ok(())
}

async fn article_revision(app: &Router, cookie: &str, id: Uuid) -> TestResult<String> {
    let (status, html) = get(app, &format!("/admin/news/{id}/edit"), Some(cookie)).await?;
    assert_eq!(status, StatusCode::OK);
    let revision = html
        .split_once(r#"name="expected_revision" value=""#)
        .and_then(|(_, tail)| tail.split_once('"'))
        .map(|(value, _)| value.replace('+', "%2B").replace(' ', "%20"))
        .ok_or("article revision missing")?;
    Ok(revision)
}
