use crate::{
    mail::Origins,
    model::{self, Audience, Error, Paging},
    player, view,
};
use axum::{body::Body, http::Request};
use sqlx::{AssertSqlSafe, PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[test]
fn validates_forum_form_values() {
    assert!(matches!(model::handle("a@b.com"), Err(Error::Invalid)));
    assert_eq!(model::handle("  Hero_123  ").ok(), Some("Hero_123"));
    assert!(matches!(
        model::text(" \n \t", 12, true),
        Err(Error::Invalid)
    ));
    let last = Paging {
        page: 10_000,
        quote: None,
        report: None,
        lang: None,
    };
    assert!(last.offset().is_ok());
    assert!(!last.has_next(21));
    assert!(matches!(model::page_number(10_001), Err(Error::Invalid)));
    assert!(matches!(
        model::text("one\ntwo", 12, false),
        Err(Error::Invalid)
    ));
    assert!(matches!(
        model::text("ę".repeat(161).as_str(), 160, false),
        Err(Error::Invalid)
    ));
    assert!(model::text("ę".repeat(160).as_str(), 160, false).is_ok());
    assert!(matches!(
        Paging {
            page: 0,
            quote: None,
            report: None,
            lang: None
        }
        .offset(),
        Err(Error::Invalid)
    ));
}

#[tokio::test]
async fn forum_staff_form_requires_valid_resource_identifiers() -> Result {
    use axum::{Form, extract::FromRequest, http::StatusCode, response::IntoResponse};
    let parse = async |fields: String| {
        let request = Request::post("/admin/forum/actions/post-restore")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(fields))?;
        Ok::<_, axum::http::Error>(Form::<player::Input>::from_request(request, &()).await)
    };
    let thread = Uuid::now_v7();
    let post = Uuid::now_v7();
    let Form(input) = parse(format!("id={thread}&post_id={post}&version=2")).await??;
    assert_eq!(input.id()?, thread);
    assert_eq!(input.post()?, post);
    assert_eq!(input.version()?, 2);
    let Form(missing) = parse(String::new()).await??;
    assert!(matches!(missing.id(), Err(Error::Invalid)));
    assert!(matches!(missing.post(), Err(Error::Invalid)));
    for fields in ["id=bad", "post_id=bad", "version=bad"] {
        let rejection = parse(fields.into())
            .await?
            .err()
            .ok_or("expected a form refusal")?;
        assert_eq!(
            rejection.into_response().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    Ok(())
}

#[test]
fn localized_keys_are_complete() {
    let keys = |catalogue: &'static str| -> std::collections::BTreeSet<_> {
        catalogue
            .lines()
            .filter_map(|line| line.split_once(" = ").map(|(key, _)| key))
            .collect()
    };
    let en = keys(include_str!("../../../templates/forum/en.ftl"));
    assert!(!en.is_empty());
    assert_eq!(en, keys(include_str!("../../../templates/forum/pl.ftl")));
    for key in en {
        assert!(!view::text("en", key).is_empty(), "{key}");
        assert!(!view::text("pl", key).is_empty(), "{key}");
    }
}

#[tokio::test]
async fn forum_posting_visibility_editing_and_batch_delivery_state() -> Result {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        return Ok(());
    };
    forum_database(&url, exercise).await
}

async fn forum_database(url: &str, test: impl AsyncFn(&PgPool) -> Result) -> Result {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let root = PgPool::connect(url).await?;
    let schema = format!("forum_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let namespace = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let namespace = namespace.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(namespace)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(url)
        .await?;
    let result = test(&pool).await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    result
}

async fn exercise(pool: &PgPool) -> Result {
    oteryn_db::migrate(pool).await?;
    let mut tx = pool.begin().await?;
    let owner = account(&mut tx, 2, true).await?;
    let reader = account(&mut tx, 2, true).await?;
    let new_account = account(&mut tx, 0, true).await?;
    let unverified = account(&mut tx, 2, false).await?;
    let board: Uuid = sqlx::query_scalar(
        "INSERT INTO forum_boards(name_pl,name_en,position,visibility)
         VALUES('Dyskusje','Discussions',100,'public') RETURNING id",
    )
    .fetch_one(&mut *tx)
    .await?;
    let restricted: Uuid = sqlx::query_scalar(
        "INSERT INTO forum_boards(name_pl,name_en,position,visibility)
         VALUES('Zespół','Staff',200,'staff') RETURNING id",
    )
    .fetch_one(&mut *tx)
    .await?;
    assert!(matches!(
        model::board(&mut tx, Audience::Player(owner), restricted).await,
        Err(Error::NotFound)
    ));
    assert!(
        model::board(&mut tx, Audience::Staff(owner), restricted)
            .await
            .is_ok()
    );

    for account in [new_account, unverified] {
        assert!(matches!(
            model::posting_account(&mut tx, account).await,
            Err(Error::Ineligible)
        ));
    }
    assert!(matches!(
        model::posting_account(&mut tx, owner).await,
        Err(Error::HandleRequired)
    ));
    player::save_handle(&mut tx, owner, "PartyLeader").await?;
    model::posting_account(&mut tx, owner).await?;
    let thread = model::create_thread(&mut tx, board, owner, "Quest planning").await?;
    let (first, _) = model::add_post(&mut tx, thread, owner, "First post", None).await?;
    assert!(matches!(
        model::edit_own(&mut tx, thread, first, reader, "Another member", 1).await,
        Err(Error::Forbidden)
    ));
    model::edit_own(&mut tx, thread, first, owner, "Quest starts at noon", 1).await?;
    assert!(matches!(
        model::edit_own(&mut tx, thread, first, owner, "Old draft", 1).await,
        Err(Error::Conflict)
    ));
    let posts = model::posts(&mut tx, Audience::Guest, thread, 0).await?;
    assert_eq!(posts[0].author.as_deref(), Some("PartyLeader"));
    assert!(posts[0].edited_at.is_some());

    let mail = Origins::configured(Some("https://portal.example.test"), None);
    assert!(player::subscription(&mut tx, &mail, "public", reader, thread, true, false).await?);
    let window: time::OffsetDateTime = sqlx::query_scalar(
        "SELECT date_trunc('minute', clock_timestamp()) + interval '1 minute 1 second'",
    )
    .fetch_one(&mut *tx)
    .await?;
    for _ in 0..4 {
        model::posting_account(&mut tx, owner).await?;
        let (post, _) = model::add_post(&mut tx, thread, owner, "A new reply", Some(first)).await?;
        mail.queue(&mut tx, thread, owner, window, "public").await?;
        assert_eq!(
            model::permalink(&mut tx, Audience::Guest, thread, post).await?,
            1
        );
    }
    assert!(matches!(
        model::posting_account(&mut tx, owner).await,
        Err(Error::Limit)
    ));
    let jobs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM forum_mail_batches m JOIN outbox o ON o.idempotency_key=m.email_id::text
          WHERE m.thread_id=$1 AND m.account_id=$2 AND o.kind='notify.email'",
    ).bind(thread).bind(reader).fetch_one(&mut *tx).await?;
    assert_eq!(jobs, 1);
    let topics = model::topics(&mut tx, Audience::Player(reader), board, 0).await?;
    assert!(topics[0].unread);
    model::mark_read(&mut tx, reader, thread, 5).await?;
    model::mark_read(&mut tx, reader, thread, 2).await?;
    let topics = model::topics(&mut tx, Audience::Player(reader), board, 0).await?;
    assert!(!topics[0].unread);

    sqlx::query(
        "UPDATE forum_posts SET created_at=clock_timestamp()-interval '15 minutes' WHERE id=$1",
    )
    .bind(first)
    .execute(&mut *tx)
    .await?;
    assert!(matches!(
        model::edit_own(&mut tx, thread, first, owner, "Late draft", 2).await,
        Err(Error::Forbidden)
    ));
    tx.commit().await?;
    for _ in 0..30 {
        model::charge_mutation(pool, owner).await?;
    }
    assert!(matches!(
        model::charge_mutation(pool, owner).await,
        Err(Error::Limit)
    ));
    sqlx::query(
        "UPDATE forum_mutation_limits SET window_starts=clock_timestamp()-interval '1 minute'
         WHERE account_id=$1",
    )
    .bind(owner)
    .execute(pool)
    .await?;
    model::charge_mutation(pool, owner).await?;
    Ok(())
}

async fn account(db: &mut sqlx::PgConnection, days: i32, verified: bool) -> Result<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,created_at,email_verified_at)
         VALUES($1,$2,'test-hash',$3,'en',clock_timestamp()-make_interval(days=>$4),
                CASE WHEN $5 THEN clock_timestamp() ELSE NULL END)",
    )
    .bind(id)
    .bind(format!("{id}@example.invalid"))
    .bind(if verified {
        "active"
    } else {
        "pending_verification"
    })
    .bind(days)
    .bind(verified)
    .execute(db)
    .await?;
    Ok(id)
}

#[tokio::test]
async fn forum_attempt_revoked_during_counter_wait_rolls_back() -> Result {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    forum_database(&url, attempt_counter_wait).await
}

async fn attempt_counter_wait(pool: &PgPool) -> Result {
    use axum::Extension;
    use oteryn_web::{csrf::CsrfConfig, session::COOKIE_NAME};

    oteryn_db::migrate(pool).await?;
    let origin = "https://forum.example.test";
    let app = player::configured_router(pool.clone(), &mut oteryn_ui::Registry::default())?
        .layer(Extension(oteryn_ui::Chrome::default()))
        .layer(Extension(CsrfConfig {
            trusted_origins: vec![origin.into()],
            ..CsrfConfig::default()
        }));
    for revoke in [true, false] {
        let actor = account(&mut *pool.acquire().await?, 2, true).await?;
        let csrf = "a".repeat(64);
        let token = forum_session(pool, actor, &csrf).await?;
        sqlx::query("INSERT INTO forum_mutation_limits VALUES($1,clock_timestamp(),1)")
            .bind(actor)
            .execute(pool)
            .await?;
        let mut blocker = pool.begin().await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await?;
        sqlx::query("SELECT account_id FROM forum_mutation_limits WHERE account_id=$1 FOR UPDATE")
            .bind(actor)
            .execute(&mut *blocker)
            .await?;
        let request = Request::post("/en/forum/actions/name")
            .header("cookie", format!("{COOKIE_NAME}={token}"))
            .header("origin", origin)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("handle=ForumPlayer&_csrf={csrf}")))?;
        let pending = tokio::spawn(send(app.clone(), request));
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
            sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
                .bind(actor)
                .execute(pool)
                .await?;
        }
        blocker.rollback().await?;
        let response = pending.await??;
        let (attempts, profile): (i32, bool) = sqlx::query_as(
            "SELECT attempts, EXISTS(SELECT 1 FROM forum_profiles WHERE account_id=$1)
             FROM forum_mutation_limits WHERE account_id=$1",
        )
        .bind(actor)
        .fetch_one(pool)
        .await?;
        assert_eq!(
            (attempts, profile),
            if revoke { (1, false) } else { (2, true) }
        );
        assert_eq!(
            response.headers()["location"],
            if revoke {
                "/en/login"
            } else {
                "/en/forum/preferences"
            }
        );
    }
    Ok(())
}

#[tokio::test]
async fn deleted_thread_frees_subscription_slot() -> Result {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    forum_database(&url, subscription_limit).await
}

async fn subscription_limit(pool: &PgPool) -> Result {
    oteryn_db::migrate(pool).await?;
    let mut tx = pool.begin().await?;
    let reader = account(&mut tx, 2, true).await?;
    let board: Uuid = sqlx::query_scalar(
        "INSERT INTO forum_boards(name_pl,name_en,position,visibility)
         VALUES('Dyskusje','Discussions',100,'public') RETURNING id",
    )
    .fetch_one(&mut *tx)
    .await?;
    let mail = Origins::configured(Some("https://portal.example.test"), None);
    let old = model::create_thread(&mut tx, board, reader, "Old thread").await?;
    assert!(player::subscription(&mut tx, &mail, "public", reader, old, true, false).await?);
    for i in 1..100 {
        let id = model::create_thread(&mut tx, board, reader, &format!("Thread {i}")).await?;
        assert!(player::subscription(&mut tx, &mail, "public", reader, id, true, false).await?);
    }
    let new = model::create_thread(&mut tx, board, reader, "New thread").await?;
    assert!(matches!(
        player::subscription(&mut tx, &mail, "public", reader, new, true, false).await,
        Err(Error::Limit)
    ));
    sqlx::query("UPDATE forum_threads SET deleted_at=now() WHERE id=$1")
        .bind(old)
        .execute(&mut *tx)
        .await?;
    let staff_board: Uuid = sqlx::query_scalar(
        "INSERT INTO forum_boards(name_pl,name_en,position,visibility)
         VALUES('Zespol','Staff',101,'staff') RETURNING id",
    )
    .fetch_one(&mut *tx)
    .await?;
    let staff_mail = Origins::configured(
        Some("https://portal.example.test"),
        Some("admin.example.test"),
    );
    let secret = model::create_thread(&mut tx, staff_board, reader, "Staff thread").await?;
    assert!(player::subscription(&mut tx, &staff_mail, "staff", reader, secret, true, true).await?);
    assert!(matches!(
        player::subscription(&mut tx, &mail, "public", reader, new, true, true).await,
        Err(Error::Limit)
    ));
    assert!(player::subscription(&mut tx, &mail, "public", reader, new, true, false).await?);
    Ok(())
}

#[test]
fn discovery_input_and_language_links() -> Result {
    use model::Discovery;
    for (q, view, page) in [
        ("x", "recent", 1),
        ("ab\n", "", 1),
        ("abc", "other", 1),
        ("", "", 0),
        ("", "", 1001),
        (&"ą".repeat(81), "", 1),
    ] {
        assert!(
            Discovery {
                q: q.into(),
                view: view.into(),
                page,
                lang: None
            }
            .validate()
            .is_err()
        );
    }
    for (lang, other) in [("pl", "en"), ("en", "pl")] {
        let chrome = oteryn_ui::Registry::default().chrome(
            lang,
            &format!("/{lang}/forum/search"),
            Default::default(),
        );
        let mut page = view::Page::new(chrome, lang.into(), false, view::Screen::Discovery);
        let mut query = Discovery {
            q: "  A   & B ".into(),
            view: "unanswered".into(),
            page: 2,
            lang: None,
        };
        query.validate()?;
        page.search = query.q;
        page.view = query.view;
        page.page = query.page;
        page.set_alternate("/search");
        assert_eq!(
            page.chrome.alternate_url,
            format!("/{other}/forum/search?page=2&view=unanswered&q=A+%26+B")
        );
        assert_eq!(page.page_url(3), "?page=3&view=unanswered&q=A+%26+B");
        page.search.clear();
        page.view.clear();
        page.set_alternate("/boards/1");
        assert_eq!(
            page.chrome.alternate_url,
            format!("/{other}/forum/boards/1?page=2")
        );
    }
    Ok(())
}

#[tokio::test]
async fn postgres_forum_discovery_readable_topics() -> Result {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        return Ok(());
    };
    forum_database(&url, discovery_cases).await
}

async fn discovery_cases(pool: &PgPool) -> Result {
    use axum::{
        Extension,
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Request, StatusCode},
    };
    oteryn_db::migrate(pool).await?;
    let mut tx = pool.begin().await?;
    let owner = account(&mut tx, 2, true).await?;
    let mut threads = vec![];
    for scope in ["public", "signed-in", "staff"] {
        let board: Uuid = sqlx::query_scalar(
            "INSERT INTO forum_boards(name_pl,name_en,position,visibility)
             VALUES($1,$1,10,$1) RETURNING id",
        )
        .bind(scope)
        .fetch_one(&mut *tx)
        .await?;
        let thread = model::create_thread(&mut tx, board, owner, scope).await?;
        model::add_post(&mut tx, thread, owner, "Map <route>", None).await?;
        threads.push(thread);
    }
    let (reply, _) = model::add_post(&mut tx, threads[0], owner, "Later map", None).await?;
    tx.commit().await?;
    let mut query = model::Discovery {
        q: "MAP".into(),
        page: 1,
        ..Default::default()
    };
    query.validate()?;
    for (audience, count) in [
        (Audience::Guest, 1),
        (Audience::Player(owner), 2),
        (Audience::Staff(owner), 3),
    ] {
        let results = model::discover(pool, audience, "en", &query).await?;
        assert_eq!(results.len(), count);
        assert_eq!(results[0].replies, 1);
        assert_eq!(results[0].post, reply);
    }
    query.view = "unanswered".into();
    assert!(
        model::discover(pool, Audience::Guest, "en", &query)
            .await?
            .is_empty()
    );
    sqlx::query("UPDATE forum_posts SET deleted_at=now() WHERE id=$1")
        .bind(reply)
        .execute(pool)
        .await?;
    let read = || model::discover(pool, Audience::Guest, "en", &query);
    let (one, two) = tokio::join!(read(), read());
    for result in [one?, two?] {
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].snippet, "Map <route>");
        assert_eq!(result[0].replies, 0);
    }
    let mut registry = oteryn_ui::Registry::default();
    let app = player::configured_router(pool.clone(), &mut registry)?
        .layer(Extension(registry.chrome(
            "en",
            "/en/forum/search",
            Default::default(),
        )))
        .layer(Extension(oteryn_web::Language::En))
        .layer(Extension(ConnectInfo(
            "127.0.0.1:5500".parse::<std::net::SocketAddr>()?,
        )));
    let request = || Request::get("/en/forum/search?view=unanswered&q=map").body(Body::empty());
    let r = send(app.clone(), request()?).await?;
    assert_eq!(r.status(), StatusCode::OK);
    let body = String::from_utf8(to_bytes(r.into_body(), 1_000_000).await?.to_vec())?;
    assert!(body.contains("Map &#60;route&#62;"));
    assert!(!body.contains("Later map"));
    sqlx::query("UPDATE forum_threads SET deleted_at=now() WHERE id=$1")
        .bind(threads[0])
        .execute(pool)
        .await?;
    assert!(read().await?.is_empty());
    let policy = oteryn_web::ratelimit::NamedPolicy::WikiSearch;
    // Fill both sides of a possible minute boundary using the route's actual key.
    let charged = sqlx::query("UPDATE web_rate_limits SET count=$1 WHERE limiter_name=$2")
        .bind(policy.limit())
        .bind(policy.name())
        .execute(pool)
        .await?;
    assert_eq!(charged.rows_affected(), 1);
    sqlx::query("INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count,limit_threshold)
      SELECT limiter_name,key_hash,window_start+interval '1 minute',count,limit_threshold FROM web_rate_limits WHERE limiter_name=$1")
      .bind(policy.name()).execute(pool).await?;
    assert_eq!(
        send(app, request()?).await?.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    Ok(())
}

async fn forum_session(pool: &PgPool, actor: Uuid, csrf: &str) -> Result<String> {
    let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,csrf_token,user_agent_summary,authorization_generation)
             SELECT sha256(convert_to($2,'UTF8')),id,now()+interval '1 hour',now()+interval '1 day',$3,'forum fixture',native_security_generation
             FROM accounts WHERE id=$1",
        )
        .bind(actor)
        .bind(&token)
        .bind(csrf)
        .execute(pool)
        .await?;
    Ok(token)
}

async fn send<S>(mut app: S, request: Request<Body>) -> std::result::Result<S::Response, S::Error>
where
    S: axum::ServiceExt<Request<Body>>,
{
    app.call(request).await
}

#[tokio::test]
async fn player_discussion_through_router() -> Result {
    forum_database(&std::env::var("PORTAL_TEST_DATABASE_URL")?, discussion).await
}

async fn discussion(pool: &PgPool) -> Result {
    use axum::{Extension, http::StatusCode};
    use oteryn_web::{csrf::CsrfConfig, session::COOKIE_NAME};
    oteryn_db::migrate(pool).await?;
    let origin = "https://forum.example.test";
    let router = player::configured_router(pool.clone(), &mut oteryn_ui::Registry::default())?
        .layer(Extension(oteryn_ui::Chrome::default()))
        .layer(Extension(CsrfConfig {
            trusted_origins: vec![origin.into()],
            ..Default::default()
        }));
    let board: Uuid = sqlx::query_scalar("INSERT INTO forum_boards(name_pl,name_en,position,visibility) VALUES('Dyskusje','Discussions',100,'public') RETURNING id").fetch_one(pool).await?;
    let csrf = "a".repeat(64);
    let mut users = Vec::new();
    for handle in ["Author", "Reader"] {
        let actor = account(&mut *pool.acquire().await?, 2, true).await?;
        let token = forum_session(pool, actor, &csrf).await?;
        player::save_handle(&mut *pool.acquire().await?, actor, handle).await?;
        users.push((actor, token));
    }
    let submit = async |user: usize, action: &str, fields: String| -> Result<_> {
        let req = Request::post(format!("/en/forum/actions/{action}"))
            .header("cookie", format!("{COOKIE_NAME}={}", users[user].1))
            .header("origin", origin)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(fields))?;
        Ok(send(router.clone(), req).await?)
    };
    let fields = format!("id={board}&title=Discussion&body=%3Cem%3Ehello%3C%2Fem%3E");
    assert_eq!(
        submit(0, "new-thread", fields.clone()).await?.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        submit(
            0,
            "new-thread",
            format!("id={board}&title=Empty&_csrf={csrf}")
        )
        .await?
        .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let created = submit(0, "new-thread", format!("{fields}&_csrf={csrf}")).await?;
    assert_eq!(created.status(), StatusCode::SEE_OTHER);
    let thread_path = created.headers()["location"].to_str()?;
    let thread: Uuid = thread_path
        .strip_prefix("/en/forum/threads/")
        .ok_or("missing thread redirect")?
        .parse()?;
    for (lang, empty) in [
        ("pl", "Na tej stronie nie ma wpisów do wyświetlenia."),
        ("en", "There are no posts to show on this page."),
    ] {
        let page = format!("/{lang}/forum/threads/{thread}");
        let read = async |uri: String| -> Result<_> {
            Ok(send(router.clone(), Request::get(uri).body(Body::empty())?).await?)
        };
        let response = read(page.clone()).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
        let html = std::str::from_utf8(&html)?;
        assert!(html.contains("&lt;em&gt;hello&lt;/em&gt;"));
        assert!(!html.contains("<em>hello</em>"));
        let last = read(format!("{page}?page=10000")).await?;
        assert_eq!(last.status(), StatusCode::OK);
        let html = axum::body::to_bytes(last.into_body(), 1024 * 1024).await?;
        assert!(std::str::from_utf8(&html)?.contains(empty));
        for outside in [0, 10001] {
            assert_eq!(
                read(format!("{page}?page={outside}")).await?.status(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
    }
    let reply = submit(1, "reply", format!("id={thread}&body=Reply&_csrf={csrf}")).await?;
    assert_eq!(reply.status(), StatusCode::SEE_OTHER);
    let post: Uuid = reply.headers()["location"]
        .to_str()?
        .strip_prefix("/en/forum/posts/")
        .ok_or("missing reply redirect")?
        .parse()?;
    let version: i64 = sqlx::query_scalar("SELECT version FROM forum_posts WHERE id=$1")
        .bind(post)
        .fetch_one(pool)
        .await?;
    let edit = format!("id={thread}&post_id={post}&version={version}&body=Updated&_csrf={csrf}");
    assert_eq!(
        submit(0, "edit", edit.clone()).await?.status(),
        StatusCode::FORBIDDEN
    );
    let (a, b) = tokio::join!(submit(1, "edit", edit.clone()), submit(1, "edit", edit));
    let mut statuses = [a?.status(), b?.status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::SEE_OTHER, StatusCode::CONFLICT]);
    let stored: (String, i64) = sqlx::query_as("SELECT body,version FROM forum_posts WHERE id=$1")
        .bind(post)
        .fetch_one(pool)
        .await?;
    assert_eq!(stored, ("Updated".into(), version + 1));
    let report = format!(
        "id={thread}&post_id={post}&category=spam&reason=Repeated+advertising&_csrf={csrf}"
    );
    let first = submit(0, "report", report.clone()).await?;
    assert_eq!(first.status(), StatusCode::SEE_OTHER);
    let again = submit(0, "report", report).await?;
    assert_eq!(again.headers()["location"], first.headers()["location"]);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM player_reports WHERE forum_post_id=$1 AND reporter_account_id=$2"
        )
        .bind(post)
        .bind(users[0].0)
        .fetch_one(pool)
        .await?,
        1
    );
    sqlx::query(
        "UPDATE forum_mutation_limits SET attempts=30,window_starts=now() WHERE account_id=$1",
    )
    .bind(users[0].0)
    .execute(pool)
    .await?;
    assert_eq!(
        submit(0, "reply", format!("id={thread}&body=Another&_csrf={csrf}"))
            .await?
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    // Keep a valid CSRF proof while moving the session to a signed-out state.
    sqlx::query(
        "UPDATE web_sessions SET account_id=NULL,authorization_generation=NULL WHERE account_id=$1",
    )
    .bind(users[0].0)
    .execute(pool)
    .await?;
    let refused = submit(
        0,
        "reply",
        format!("id={thread}&body=Signed+out&_csrf={csrf}"),
    )
    .await?;
    assert_eq!(refused.headers()["location"], "/en/login");
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(users[1].0)
        .execute(pool)
        .await?;
    let refused = submit(
        1,
        "reply",
        format!("id={thread}&body=Suspended&_csrf={csrf}"),
    )
    .await?;
    // Session invalidation can reject at CSRF verification or redirect to sign-in.
    if refused.status() != StatusCode::FORBIDDEN {
        assert_eq!(refused.status(), StatusCode::SEE_OTHER);
        assert_eq!(refused.headers()["location"], "/en/login");
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT last_position FROM forum_threads WHERE id=$1")
            .bind(thread)
            .fetch_one(pool)
            .await?,
        2
    );
    Ok(())
}

#[tokio::test]
async fn staff_discussion_changes_are_versioned_and_audited() -> Result {
    const CHILD: &str = "FORUM_STAFF_ROUTER_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "tests::staff_discussion_changes_are_versioned_and_audited",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", "staff.example.test")
            .env("OTERYN_MFA_KEY", "27".repeat(32))
            .status()?;
        assert!(status.success());
        return Ok(());
    }
    forum_database(
        &std::env::var("PORTAL_TEST_DATABASE_URL")?,
        staff_discussion,
    )
    .await
}

async fn staff_discussion(pool: &PgPool) -> Result {
    use axum::{Extension, http::StatusCode};
    use oteryn_web::session::COOKIE_NAME;
    oteryn_db::migrate(pool).await?;
    let mut tx = pool.begin().await?;
    let moderator = account(&mut tx, 2, true).await?;
    let author = account(&mut tx, 2, true).await?;
    let board = sqlx::query_scalar("INSERT INTO forum_boards(name_pl,name_en,position,visibility) VALUES('Dyskusje','Discussions',100,'public') RETURNING id").fetch_one(&mut *tx).await?;
    let thread = model::create_thread(&mut tx, board, author, "Community events").await?;
    let (post, _) = model::add_post(&mut tx, thread, author, "Meet at noon.", None).await?;
    let destination: Uuid = sqlx::query_scalar("INSERT INTO forum_boards(name_pl,name_en,position,visibility) VALUES('Wyprawy','Adventures',102,'public') RETURNING id").fetch_one(&mut *tx).await?;
    let other_thread = model::create_thread(&mut tx, destination, author, "Expeditions").await?;
    let (other_post, _) =
        model::add_post(&mut tx, other_thread, author, "Leave at dawn.", None).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='moderator'")
        .bind(moderator).execute(&mut *tx).await?;
    let grant = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    sqlx::query("WITH enrollment AS (
        INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,sha256(convert_to($2,'UTF8')),true)
        RETURNING generation)
        INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
        SELECT sha256(convert_to($2,'UTF8')),a.id,generation,sha256(convert_to(a.password_hash,'UTF8')),'grant',now()+interval '10 minutes'
        FROM enrollment,accounts a WHERE a.id=$1").bind(moderator).bind(&grant).execute(&mut *tx).await?;
    tx.commit().await?;
    let csrf = "b".repeat(64);
    let cookie = forum_session(pool, moderator, &csrf).await?;
    sqlx::query(
        "UPDATE web_sessions SET data=jsonb_build_object('mfa_grant',$2::text) WHERE account_id=$1",
    )
    .bind(moderator)
    .bind(grant)
    .execute(pool)
    .await?;
    let router = player::configured_router(pool.clone(), &mut oteryn_ui::Registry::default())?
        .layer(Extension(oteryn_ui::Chrome::default()));
    let submit = async |action: &str, fields: String| -> Result<_> {
        let req = Request::post(format!("/admin/forum/actions/{action}?lang=en"))
            .header("host", "staff.example.test")
            .header("origin", "https://staff.example.test")
            .header("cookie", format!("{COOKIE_NAME}={cookie}"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(fields))?;
        Ok(send(router.clone(), req).await?.status())
    };
    let moderate = async |action: &str, fields: String| -> Result<_> {
        submit(
            action,
            format!("id={thread}&post_id={post}&reason=Community+guidelines&{fields}"),
        )
        .await
    };
    assert_eq!(
        moderate("lock", "version=1".into()).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        moderate("lock", format!("_csrf={csrf}")).await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let lock = format!("version=1&_csrf={csrf}");
    let (first, second) = tokio::join!(moderate("lock", lock.clone()), moderate("lock", lock));
    let mut results = [first?, second?];
    results.sort();
    assert_eq!(results, [StatusCode::SEE_OTHER, StatusCode::CONFLICT]);
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT locked FROM forum_threads WHERE id=$1")
            .bind(thread)
            .fetch_one(pool)
            .await?
    );
    assert_eq!(
        moderate("post-edit", format!("body=Updated&version=1&_csrf={csrf}")).await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        moderate("post-delete", format!("version=2&_csrf={csrf}")).await?,
        StatusCode::SEE_OTHER
    );
    let edit = format!(
        "id={board}&version=1&position=101&visibility=public&name_pl=Spotkania&name_en=Meetings&_csrf={csrf}"
    );
    assert_eq!(
        submit("edit-board", edit.clone()).await?,
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(moderator).execute(pool).await?;
    for (fields, expected) in [
        (
            edit.replace("position=101", "position=-1"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            edit.replace(&board.to_string(), "bad"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            edit.replace(&board.to_string(), &thread.to_string()),
            StatusCode::NOT_FOUND,
        ),
        (edit.clone(), StatusCode::SEE_OTHER),
        (edit, StatusCode::CONFLICT),
    ] {
        assert_eq!(submit("edit-board", fields).await?, expected);
    }
    let saved: (String, String, i32, i64) =
        sqlx::query_as("SELECT name_pl,name_en,position,version FROM forum_boards WHERE id=$1")
            .bind(board)
            .fetch_one(pool)
            .await?;
    assert_eq!(saved, ("Spotkania".into(), "Meetings".into(), 101, 2));

    let move_fields = format!("version=2&destination={destination}&_csrf={csrf}");
    assert_eq!(
        moderate("move", format!("version=2&_csrf={csrf}")).await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        moderate("move", format!("version=2&destination={post}&_csrf={csrf}")).await?,
        StatusCode::NOT_FOUND
    );
    let (first, second) = tokio::join!(
        moderate("move", move_fields.clone()),
        moderate("move", move_fields.clone())
    );
    let mut moved = [first?, second?];
    moved.sort();
    assert_eq!(moved, [StatusCode::SEE_OTHER, StatusCode::CONFLICT]);

    for (action, version, expected) in [
        ("thread-restore", 3, StatusCode::CONFLICT),
        ("thread-delete", 3, StatusCode::SEE_OTHER),
        ("thread-restore", 4, StatusCode::SEE_OTHER),
        ("thread-restore", 4, StatusCode::CONFLICT),
    ] {
        assert_eq!(
            moderate(action, format!("version={version}&_csrf={csrf}")).await?,
            expected
        );
    }
    let restore =
        format!("id={other_thread}&post_id={other_post}&reason=Reviewed&version=2&_csrf={csrf}");
    assert_eq!(
        submit("post-delete", restore.replace("version=2", "version=1")).await?,
        StatusCode::SEE_OTHER
    );
    for (action, fields, expected) in [
        (
            "thread-restore",
            format!("id={thread}&version=5&_csrf={csrf}"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "thread-restore",
            format!("id={post}&reason=Reviewed&version=1&_csrf={csrf}"),
            StatusCode::NOT_FOUND,
        ),
        (
            "post-restore",
            restore.replace("reason=Reviewed", "reason="),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "post-restore",
            restore.replace(&other_thread.to_string(), &thread.to_string()),
            StatusCode::NOT_FOUND,
        ),
        ("post-restore", restore.clone(), StatusCode::SEE_OTHER),
        ("post-restore", restore.clone(), StatusCode::CONFLICT),
    ] {
        assert_eq!(submit(action, fields).await?, expected);
    }
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(moderator)
        .execute(pool)
        .await?;
    assert_eq!(
        moderate("post-restore", format!("version=3&_csrf={csrf}")).await?,
        StatusCode::FORBIDDEN
    );
    for (action, fields) in [
        ("move", move_fields),
        ("thread-restore", format!("version=5&_csrf={csrf}")),
    ] {
        assert_eq!(moderate(action, fields).await?, StatusCode::FORBIDDEN);
    }
    let topic: (Uuid, bool, i64) =
        sqlx::query_as("SELECT board_id,deleted_at IS NULL,version FROM forum_threads WHERE id=$1")
            .bind(thread)
            .fetch_one(pool)
            .await?;
    assert_eq!(topic, (destination, true, 5));
    let restored: (bool, i64) =
        sqlx::query_as("SELECT deleted_at IS NULL,version FROM forum_posts WHERE id=$1")
            .bind(other_post)
            .fetch_one(pool)
            .await?;
    assert_eq!(restored, (true, 3));
    let stored: (String, bool, i64) =
        sqlx::query_as("SELECT body,deleted_at IS NOT NULL,version FROM forum_posts WHERE id=$1")
            .bind(post)
            .fetch_one(pool)
            .await?;
    assert_eq!(stored, ("Updated".into(), true, 3));
    for (target, action) in [
        (board, "forum.board.edit"),
        (thread, "forum.thread.move"),
        (thread, "forum.thread.delete"),
        (thread, "forum.thread.restore"),
        (other_post, "forum.post.delete"),
        (other_post, "forum.post.restore"),
        (thread, "forum.thread.lock"),
        (post, "forum.post.edit"),
        (post, "forum.post.delete"),
    ] {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM audit_log WHERE actor=$1 AND target=$2 AND action=$3"
            )
            .bind(moderator)
            .bind(target.to_string())
            .bind(action)
            .fetch_one(pool)
            .await?,
            1
        );
    }
    Ok(())
}

#[test]
fn forum_pagination_preserves_valid_page_offsets() -> Result {
    for (query, offset, has_next) in [
        ("", 0, true),
        ("?page=2", model::PAGE_SIZE, true),
        ("?page=10000", 9999 * model::PAGE_SIZE, false),
    ] {
        let uri = format!("/pl/forum/boards/general{query}").parse()?;
        let paging = axum::extract::Query::<Paging>::try_from_uri(&uri)?;
        assert_eq!(paging.offset()?, offset);
        assert!(!paging.has_next(model::PAGE_SIZE as usize));
        assert_eq!(paging.has_next(model::PAGE_SIZE as usize + 1), has_next);
    }
    Ok(())
}
