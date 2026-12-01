use super::*;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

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
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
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
    let (id, article): (Uuid, Uuid) =
        sqlx::query_as("SELECT id,news_id FROM news_discussion_replies")
            .fetch_one(pool)
            .await?;

    let app = review_router(pool, true)?;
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

const CSRF: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PLAYER_ORIGIN: &str = "https://players.example.test";
const STAFF_HOST: &str = "staff.example.test";

async fn browser_cookie(pool: &PgPool, actor: Uuid) -> TestResult<String> {
    let bearer = format!("{:x}", Sha256::digest(Uuid::now_v7().as_bytes()));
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
            "slug={slug}&title={title}&body=Body&title_pl={title_pl}&body_pl=Tresc&published_at=2026-01-01T00%3A00%3A00Z&translation_published_at=2026-01-01T00%3A00%3A00Z"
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
            &format!("expected_revision={revision}")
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
