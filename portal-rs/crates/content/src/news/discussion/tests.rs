use super::*;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use sha2::{Digest, Sha256};
use sqlx::{
    AssertSqlSafe,
    postgres::{PgPoolCopyExt, PgPoolOptions},
};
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
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        return Ok(());
    };
    let root = PgPool::connect(&url).await?;
    let schema = format!("discussion_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let pool = PgPoolOptions::new()
        .connect_with(
            url.parse::<sqlx::postgres::PgConnectOptions>()?
                .options([("search_path", &schema)]),
        )
        .await?;
    let result = lifecycle(&pool).await;
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}

async fn lifecycle(pool: &PgPool) -> TestResult {
    oteryn_db::MIGRATOR.run_to(20261205101200, pool).await?;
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
    let legacy: Uuid = sqlx::query_scalar(
        "INSERT INTO news_discussion_replies(news_id,author_id,body,status,created_at)
         SELECT id,$2,'An older reply','published',now()-interval '2 hours'
         FROM news WHERE slug=$1 RETURNING id",
    )
    .bind(slug)
    .bind(author.account)
    .fetch_one(pool)
    .await?;
    oteryn_db::migrate(pool).await?;
    let auth =
        MutationAuthorization::new(std::sync::Arc::new(oteryn_admin::rbac::Authorizer::new(
            pool.clone(),
            oteryn_admin::web::PortalIdentity::configured(pool.clone()),
        )));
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
    let posting_app = discussion_app(pool.clone(), "https://players.example.test", false)?;
    let author_cookie = browser_cookie(pool, author.account).await?;
    let path = format!("/en/news/{slug}/discussion");
    let (csrf, submission_id) = reply_form(&posting_app, &path, &author_cookie).await?;
    let form = format!("_csrf={csrf}&submission_id={submission_id}");
    let fields = format!("{form}&body=A+reply+with+2+%3C+3");
    let first = post_reply(&posting_app, &path, &author_cookie, &fields).await?;
    assert_eq!(first.status(), StatusCode::SEE_OTHER);
    let id: Uuid =
        sqlx::query_scalar("SELECT id FROM news_discussion_replies WHERE status='pending'")
            .fetch_one(pool)
            .await?;
    let worker_pool = PgPoolOptions::new()
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let worker = discussion_app(worker_pool.clone(), "https://players.example.test", false)?;
    let retry = post_reply(&worker, &path, &author_cookie, &fields).await?;
    assert_eq!(retry.status(), first.status());
    assert_eq!(
        retry.headers()[header::LOCATION],
        first.headers()[header::LOCATION]
    );
    let replies: Vec<(Uuid, String, i64)> =
        sqlx::query_as("SELECT id,status,revision FROM news_discussion_replies ORDER BY id")
            .fetch_all(pool)
            .await?;
    assert_eq!(
        replies,
        [(legacy, "published".into(), 1), (id, "pending".into(), 1)]
    );
    let pl_path = format!("/pl/news/{slug}/discussion");
    let retry_pl = post_reply(&worker, &pl_path, &author_cookie, &fields).await?;
    assert_eq!(retry_pl.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        retry_pl.headers()[header::LOCATION],
        format!("{pl_path}#replies")
    );
    for (invalid, expected) in [
        (format!("{form}&body=Changed+body"), StatusCode::CONFLICT),
        (
            format!("{form}&body=%2A%2Amarkup%2A%2A"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            format!("_csrf={csrf}&body=Missing+key"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            format!("_csrf={csrf}&submission_id=invalid&body=Invalid+key"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            fields.replace(&csrf, &"0".repeat(64)),
            StatusCode::FORBIDDEN,
        ),
    ] {
        let refused = post_reply(&worker, &pl_path, &author_cookie, &invalid).await?;
        assert_eq!(refused.status(), expected);
    }
    let app = discussion_app(pool.clone(), "https://players.example.test/", true)?;
    let staff_path = format!("/admin/news/discussions/{id}?lang=pl");
    let visit_review = async |host, cookie: &str| get(&app, &staff_path, host, cookie).await;
    let anonymous = visit_review("staff.example.test", "").await?;
    assert_eq!(anonymous.status(), StatusCode::SEE_OTHER);

    let cookie = browser_cookie(pool, editor.account).await?;
    for staff_path in ["/admin/news", "/admin/news/discussions", &staff_path] {
        assert_eq!(
            get(&posting_app, staff_path, "staff.example.test", &cookie)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }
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

    let encoded = "A reply with 2 &#60; 3";
    for lang in ["en", "pl"] {
        let article_path = format!("/{lang}/news/{slug}");
        let discussion_path = format!("{article_path}/discussion");
        let article = get_html(&posting_app, &article_path, "players.example.test", "").await?;
        assert!(article.contains(&format!("href=\"{discussion_path}\"")));
        assert!(!article.contains("/admin/news/discussions"));
        let own = get_html(
            &app,
            &discussion_path,
            "players.example.test",
            &author_cookie,
        )
        .await?;
        assert_eq!(own.matches(&format!("id=\"reply-{id}\"")).count(), 1);
        assert!(own.contains(encoded));
        assert!(own.contains("An older reply"));
        let pending_label = if lang == "pl" {
            "Oczekuje na moderację"
        } else {
            "Awaiting review"
        };
        assert!(own.contains(pending_label));

        let queue_path = format!("/admin/news/discussions?lang={lang}");
        let panel = get_html(
            &app,
            &format!("/admin/news?lang={lang}"),
            "staff.example.test",
            &cookie,
        )
        .await?;
        assert!(panel.contains(&format!("href=\"{queue_path}\"")));
        let queue = get_html(&app, &queue_path, "staff.example.test", &cookie).await?;
        let detail_path = format!("/admin/news/discussions/{id}?lang={lang}");
        assert_eq!(queue.matches(&format!("href=\"{detail_path}\"")).count(), 1);
        assert_eq!(queue.matches(encoded).count(), 1);
        let detail = get_html(&app, &detail_path, "staff.example.test", &cookie).await?;
        assert!(detail.contains(encoded));

        let response = app
            .clone()
            .oneshot(Request::get(format!("/{lang}/news/{slug}/discussion")).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = axum::body::to_bytes(response.into_body(), 64 * 1024).await?;
        assert!(!String::from_utf8_lossy(&html).contains("A reply with"));
        assert!(String::from_utf8_lossy(&html).contains("An older reply"));
    }
    assert_reply_export(pool, &author_cookie, id, legacy).await?;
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
    let (pl_csrf, pl_submission_id) = reply_form(&worker, &pl_path, &author_cookie).await?;
    assert_ne!(pl_submission_id, submission_id);
    let pl_fields =
        format!("_csrf={pl_csrf}&submission_id={pl_submission_id}&body=A+reply+with+2+%3C+3");
    let (one, two) = tokio::join!(
        post_reply(&posting_app, &pl_path, &author_cookie, &pl_fields),
        post_reply(&worker, &pl_path, &author_cookie, &pl_fields)
    );
    assert_eq!(one?.status(), StatusCode::SEE_OTHER);
    assert_eq!(two?.status(), StatusCode::SEE_OTHER);
    let pending_matching: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM news_discussion_replies WHERE status='pending' AND body='A reply with 2 < 3'",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(pending_matching, 1);
    worker_pool.close().await;

    for _ in 2..HOURLY_LIMIT {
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
    let (current_csrf, current_submission_id) =
        reply_form(&posting_app, &path, &author_cookie).await?;
    let over_quota =
        format!("_csrf={current_csrf}&submission_id={current_submission_id}&body=Over+quota");
    assert_eq!(
        post_reply(&posting_app, &path, &author_cookie, &over_quota)
            .await?
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    restore_reply_rows(pool).await?;
    let restarted_pool = PgPoolOptions::new()
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let restarted = discussion_app(
        restarted_pool.clone(),
        "https://players.example.test",
        false,
    )?;
    assert_eq!(
        post_reply(&restarted, &path, &author_cookie, &fields)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let restored: (String, String, i64) =
        sqlx::query_as("SELECT body,status,revision FROM news_discussion_replies WHERE id=$1")
            .bind(id)
            .fetch_one(&restarted_pool)
            .await?;
    assert_eq!(restored, ("A corrected reply".into(), "hidden".into(), 5));
    restarted_pool.close().await;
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
    assert_eq!(
        post_reply(&posting_app, &path, &author_cookie, &fields)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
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

fn new_reply(body: &str) -> Write<'_> {
    Write::Reply {
        body,
        submission_id: Some(Uuid::now_v7()),
    }
}

fn discussion_app(pool: PgPool, origin: &str, admin_panel: bool) -> TestResult<Router> {
    super::super::configured_router_from(pool, &|key| match key {
        "OTERYN_PUBLIC_ORIGIN" => Some(origin.into()),
        "OTERYN_ADMIN_PANEL" => Some(admin_panel.to_string()),
        "OTERYN_ADMIN_HOST" => Some("staff.example.test".into()),
        "OTERYN_MFA_KEY" => Some("11".repeat(32)),
        _ => None,
    })
}

async fn browser_cookie(pool: &PgPool, account: Uuid) -> TestResult<String> {
    let bearer = format!("{:x}", Sha256::digest(Uuid::now_v7().as_bytes()));
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token)
         VALUES($1,now()+interval '1 hour',now()+interval '1 day','discussion-review',$2)",
    )
    .bind(Sha256::digest(bearer.as_bytes()).to_vec())
    .bind("a".repeat(64))
    .execute(pool)
    .await?;
    let cookie = format!("{}={bearer}", oteryn_web::session::COOKIE_NAME);
    crate::test_staff::browser(pool, account, &cookie).await?;
    Ok(cookie)
}

async fn post_reply(
    app: &Router,
    path: &str,
    cookie: &str,
    fields: &str,
) -> TestResult<axum::response::Response> {
    Ok(app
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::HOST, "players.example.test")
                .header(header::ORIGIN, "https://players.example.test")
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(fields.to_owned()))?,
        )
        .await?)
}

async fn get(
    app: &Router,
    path: &str,
    host: &str,
    cookie: &str,
) -> TestResult<axum::response::Response> {
    Ok(app
        .clone()
        .oneshot(
            Request::get(path)
                .header(header::HOST, host)
                .header(header::COOKIE, cookie)
                .body(Body::empty())?,
        )
        .await?)
}

async fn get_html(app: &Router, path: &str, host: &str, cookie: &str) -> TestResult<String> {
    let response = get(app, path, host, cookie).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024).await?;
    Ok(String::from_utf8(bytes.to_vec())?)
}

async fn reply_form(app: &Router, path: &str, cookie: &str) -> TestResult<(String, Uuid)> {
    let html = get_html(app, path, "players.example.test", cookie).await?;
    let hidden_value = |name: &str| -> TestResult<&str> {
        let marker = format!("name=\"{name}\" value=\"");
        let (_, rest) = html.split_once(&marker).ok_or("missing hidden field")?;
        Ok(rest.split_once('"').ok_or("unterminated hidden field")?.0)
    };
    Ok((
        hidden_value("_csrf")?.into(),
        hidden_value("submission_id")?.parse()?,
    ))
}

async fn assert_reply_export(pool: &PgPool, cookie: &str, id: Uuid, legacy: Uuid) -> TestResult {
    use oteryn_identity::export::{ExportConfig, stream_download};

    let bearer = cookie.split_once('=').ok_or("missing session bearer")?.1;
    assert!(matches!(
        stream_download(pool, &ExportConfig::default(), bearer).await,
        Err(StatusCode::NOT_FOUND)
    ));
    let enabled = ExportConfig { enabled: true };
    assert!(matches!(
        stream_download(pool, &enabled, bearer).await,
        Err(StatusCode::FORBIDDEN)
    ));
    let session_hash: [u8; 32] = Sha256::digest(bearer.as_bytes()).into();
    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '5 minutes' WHERE id_hash=$1")
        .bind(session_hash.as_slice())
        .execute(pool)
        .await?;
    let body = stream_download(pool, &enabled, bearer)
        .await
        .map_err(|status| format!("reply export returned {status}"))?;
    let bytes = axum::body::to_bytes(body, 1024 * 1024).await?;
    let document: serde_json::Value = serde_json::from_slice(&bytes)?;
    let rows = document["news_discussion_replies"]
        .as_array()
        .ok_or("missing reply export")?;
    assert_eq!(rows.len(), 2);
    for (reply, status, body) in [
        (id, "pending", "A reply with 2 < 3"),
        (legacy, "published", "An older reply"),
    ] {
        let row = rows
            .iter()
            .find(|row| row["id"] == reply.to_string())
            .ok_or("reply missing from export")?;
        assert_eq!(row["status"], status);
        assert_eq!(row["body"], body);
        assert!(row.get("submission_id").is_none());
        assert!(row.get("submission_digest").is_none());
    }
    Ok(())
}

async fn restore_reply_rows(pool: &PgPool) -> TestResult {
    let backup = pool
        .copy_out_raw("COPY news_discussion_replies TO STDOUT")
        .await?;
    let bytes = axum::body::to_bytes(Body::from_stream(backup), 64 * 1024).await?;
    let mut tx = pool.begin().await?;
    let deleted = sqlx::query("DELETE FROM news_discussion_replies")
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let mut restore = tx
        .copy_in_raw("COPY news_discussion_replies FROM STDIN")
        .await?;
    restore.send(bytes).await?;
    assert_eq!(restore.finish().await?, deleted);
    tx.commit().await?;
    Ok(())
}
