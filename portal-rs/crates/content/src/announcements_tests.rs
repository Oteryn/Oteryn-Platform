#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use oteryn_admin::rbac::{AccountState, AccountStateUnavailable};
use tower::ServiceExt;
#[derive(Clone)]
struct Accounts;
impl AccountStateReader for Accounts {
    // Synthetic session authority for this fixture; production denies missing proofs.
    async fn authenticated_in(
        &self,
        connection: &mut sqlx::PgConnection,
        context: oteryn_admin::rbac::CheckContext,
    ) -> std::result::Result<bool, oteryn_admin::rbac::AccountStateUnavailable> {
        if let Some(proof) = context.session_proof {
            oteryn_admin::rbac::durable_session_in(connection, context.account, proof).await
        } else {
            Ok(!context.require_staff_mfa || context.mfa_verified)
        }
    }

    async fn state(&self, _: Uuid) -> Result<AccountState, AccountStateUnavailable> {
        Ok(AccountState::Active)
    }
}
fn input() -> Input {
    Input {
        publication_state: "published".into(),
        severity: "warning".into(),
        starts_at: OffsetDateTime::now_utc() - time::Duration::days(1),
        ends_at: None,
        title: "<script>title</script>".into(),
        body: "Details".into(),
        action_label: Some("Read".into()),
        action_url: Some("/news/update".into()),
        title_pl: Some("Tytuł".into()),
        body_pl: Some("Treść".into()),
        action_label_pl: Some("Czytaj".into()),
        translation_published_at: Some(OffsetDateTime::now_utc() - time::Duration::days(1)),
    }
}
#[test]
fn input_and_action_validation() {
    assert!(input().validate().is_ok());
    for url in [
        "//outside.test",
        "https://outside.test",
        "/\\outside",
        "/%2foutside",
        "/bad\npath",
        "/bad\"path",
    ] {
        assert!(!safe_action(url));
    }
    for state in ["Published", "unknown", ""] {
        let mut i = input();
        i.publication_state = state.into();
        assert!(i.validate().is_err());
    }
    let mut i = input();
    i.ends_at = Some(i.starts_at);
    assert!(i.validate().is_err());
    i = input();
    i.body = String::new();
    assert!(i.validate().is_err());
    i = input();
    i.title_pl = None;
    assert!(i.validate().is_err());
}
#[tokio::test]
async fn postgres_announcements_and_today() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping PostgreSQL announcements test: PORTAL_TEST_DATABASE_URL unset");
        return;
    };
    let root = PgPool::connect(&url).await.unwrap();
    let schema = format!("t11d_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await
        .unwrap();
    let path = format!("SET search_path TO {schema}");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(path)).execute(c).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();
    let service = Announcements::new(pool.clone());
    let actor = Uuid::now_v7();
    let mut context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'announcement-password','active','en',now())").bind(actor).bind(format!("{actor}@example.invalid")).execute(&pool).await.unwrap();
    context.session_proof = Some(crate::test_staff::proof(&pool, actor).await.unwrap());
    let auth = Authorizer::new(
        pool.clone(),
        oteryn_admin::web::PortalIdentity::configured(pool.clone()),
    );
    assert!(matches!(
        service
            .create(&auth, context, Uuid::now_v7(), input())
            .await,
        Err(Error::Authorization(_))
    ));
    sqlx::query("INSERT INTO account_roles (account_id,role_id) SELECT $1,id FROM roles WHERE key='content_editor'").bind(actor).execute(&pool).await.unwrap();
    let op_service = Announcements::new(pool.clone());
    let op_auth = auth.clone();
    let result = crate::test_staff::race_session_revocation(&pool, actor, async move {
        op_service
            .create(&op_auth, context, Uuid::now_v7(), input())
            .await
    })
    .await
    .unwrap();
    assert!(matches!(
        result,
        Err(Error::Authorization(oteryn_admin::rbac::Error::Denied))
    ));
    context.session_proof = Some(crate::test_staff::proof(&pool, actor).await.unwrap());
    let id = service
        .create(&auth, context, Uuid::now_v7(), input())
        .await
        .unwrap();
    let at = OffsetDateTime::now_utc();
    assert_eq!(service.active("en", at, 5).await.unwrap().len(), 1);
    assert_eq!(service.active("pl", at, 5).await.unwrap().len(), 1);
    assert!(service.active("de", at, 5).await.is_err());
    assert!(service.active("en", at, 0).await.is_err());
    assert!(matches!(
        service.save(&auth, context, (id, 99), input()).await,
        Err(Error::Conflict)
    ));
    let mut bad = input();
    bad.action_url = Some("//outside.test".into());
    assert!(matches!(
        service.create(&auth, context, Uuid::now_v7(), bad).await,
        Err(Error::Invalid)
    ));
    sqlx::query("UPDATE announcements SET starts_at=$2,ends_at=$2+interval '1 hour' WHERE id=$1")
        .bind(id)
        .bind(at)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(service.active("en", at, 5).await.unwrap().len(), 1);
    assert!(
        service
            .active("en", at + time::Duration::hours(1), 5)
            .await
            .unwrap()
            .is_empty()
    );
    sqlx::query("UPDATE announcements SET translation_source_updated_at=updated_at-interval '1 second' WHERE id=$1").bind(id).execute(&pool).await.unwrap();
    assert!(service.active("pl", at, 5).await.unwrap().is_empty());
    for (slug, start, end, featured) in [
        (
            "future-event",
            at + time::Duration::days(1),
            at + time::Duration::days(2),
            true,
        ),
        (
            "active-event",
            at - time::Duration::hours(1),
            at + time::Duration::hours(1),
            false,
        ),
    ] {
        let event = Uuid::now_v7();
        sqlx::query("INSERT INTO events(id,status,starts_at,ends_at,featured,created_by,updated_by,published_by) VALUES ($1,'published',$2,$3,$4,$5,$5,$5)").bind(event).bind(start).bind(end).bind(featured).bind(actor).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO event_translations(event_id,locale,title,slug,summary,body) VALUES ($1,'en',$2,$2,'Summary','Body')").bind(event).bind(slug).execute(&pool).await.unwrap();
    }
    for n in 0..200 {
        let event = Uuid::now_v7();
        sqlx::query("INSERT INTO events(id,status,starts_at,ends_at,featured,created_by,updated_by,published_by) VALUES($1,'published',$2,$3,true,$4,$4,$4)").bind(event).bind(at-time::Duration::days(3)).bind(at-time::Duration::days(2)).bind(actor).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO event_translations(event_id,locale,title,slug,summary,body) VALUES($1,'en','Expired',$2,'Expired','Expired')").bind(event).bind(format!("expired-{n}")).execute(&pool).await.unwrap();
    }
    let cards = crate::today::cards(&pool, "en", at).await;
    assert_eq!(cards[2].items[0].title, "active-event");
    let updated = sqlx::query(
        "UPDATE editorial_pages e
         SET title = 'Assistance dragon', body = 'Help body'
         FROM pages p
         WHERE e.page_id = p.id AND p.slug = 'support' AND e.locale = 'en'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(updated.rows_affected(), 1);
    let search = oteryn_web::search::routes(oteryn_web::search::SearchState {
        pool: pool.clone(),
        world: None,
        characters: None,
    });
    let mut request = Request::get("/en/search?q=assistance&kind=pages")
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.1:42148".parse::<std::net::SocketAddr>().unwrap(),
    ));
    let response = search.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let href = html
        .split("href=\"")
        .filter_map(|part| part.split_once('"').map(|(href, _)| href))
        .find(|href| *href == "/en/support")
        .unwrap();
    let response = crate::pages::router(pool.clone())
        .oneshot(Request::get(href).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let ticker = crate::today::render_ticker(&pool, "en", at).await;
    assert!(ticker.contains("&lt;script&gt;title"));
    assert!(!ticker.contains("<script>"));
    let page = axum::Router::new()
        .route(
            "/en/example",
            axum::routing::get(|| async {
                axum::response::Html("<!doctype html><html><body><main>Page</main></body></html>")
            }),
        )
        .layer(axum::middleware::from_fn_with_state(pool.clone(), banner));
    let r = page
        .oneshot(
            Request::builder()
                .uri("/en/example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = String::from_utf8(to_bytes(r.into_body(), 100000).await.unwrap().to_vec()).unwrap();
    assert!(html.contains("<aside"));
    assert!(html.contains("Warning: &lt;script&gt;title"));
    assert!(html.find("<aside").unwrap() < html.find("<main").unwrap());
    let router = crate::today::router(pool.clone());
    let r = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/en/today")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["cache-control"], "no-store, max-age=0");
    let body = String::from_utf8(to_bytes(r.into_body(), 100000).await.unwrap().to_vec()).unwrap();
    assert!(body.contains("World status"));
    assert!(body.contains("Some sources are unavailable"));
    assert!(body.contains("&lt;script&gt;title"));
    let r = router
        .oneshot(
            Request::builder()
                .uri("/de/today")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let mut edit = input();
    // Reusing a publication stamp after editing the source does not approve Polish content.
    edit.translation_published_at =
        sqlx::query_scalar("SELECT translation_published_at FROM announcements WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    edit.title = "Updated source".into();
    service
        .save(&auth, context, (id, 1), edit.clone())
        .await
        .unwrap();
    assert!(
        service
            .active("pl", OffsetDateTime::now_utc(), 5)
            .await
            .unwrap()
            .is_empty()
    );
    edit.translation_published_at = Some(OffsetDateTime::now_utc());
    service.save(&auth, context, (id, 2), edit).await.unwrap();
    assert_eq!(
        service
            .active("pl", OffsetDateTime::now_utc(), 5)
            .await
            .unwrap()
            .len(),
        1
    );
    sqlx::query("UPDATE announcements SET publication_state='draft' WHERE id=$1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(service.active("en", at, 5).await.unwrap().is_empty());
    sqlx::query("ALTER TABLE news RENAME TO unavailable_news")
        .execute(&pool)
        .await
        .unwrap();
    let cards = crate::today::cards(&pool, "en", at).await;
    assert_eq!(cards[1].state, crate::today::SourceState::Empty);
    assert_eq!(cards[3].state, crate::today::SourceState::Unavailable);
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await
        .unwrap();
    eprintln!(
        "postgres_announcements_and_today duration: {:?}",
        started.elapsed()
    );
}

#[derive(Clone)]
struct Staff(Uuid, bool);
impl oteryn_admin::web::StaffSession for Staff {
    async fn resolve(
        &self,
        _: &oteryn_web::session::BrowserSession,
    ) -> Option<oteryn_admin::web::StaffIdentity> {
        Some(oteryn_admin::web::StaffIdentity {
            account: self.0,
            mfa_satisfied: self.1,
        })
    }
}
#[tokio::test]
async fn postgres_staff_announcement_dispatch() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")
        .expect("PORTAL_TEST_DATABASE_URL required for staff announcement dispatch");
    let root = PgPool::connect(&url).await.unwrap();
    let schema = format!("t11d_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await
        .unwrap();
    let path = format!("SET search_path TO {schema}");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(path)).execute(c).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();

    let actor = Uuid::now_v7();
    let app = |enabled, host: &str, mfa| {
        staff_router(
            pool.clone(),
            oteryn_admin::web::PanelConfig {
                admin_panel: enabled,
                host: host.into(),
            },
            Staff(actor, mfa),
            Accounts,
        )
    };
    let get = |path: &str| {
        Request::get(path)
            .header("host", "staff.test")
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(
        app(false, "staff.test", true)
            .oneshot(get("/admin/announcements/create"))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app(true, "other.test", true)
            .oneshot(get("/admin/announcements/create"))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app(true, "staff.test", true)
            .oneshot(get("/admin/announcements/create"))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='content_editor'").bind(actor).execute(&pool).await.unwrap();
    sqlx::query("DELETE FROM role_permissions WHERE permission='portal.announcements.manage'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        app(true, "staff.test", true)
            .oneshot(get("/admin/announcements/create"))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO role_permissions(role_id,permission) SELECT id,'portal.announcements.manage' FROM roles WHERE key='content_editor'").execute(&pool).await.unwrap();
    assert_eq!(
        app(true, "staff.test", false)
            .oneshot(get("/admin/announcements/create"))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let response = app(true, "staff.test", true)
        .oneshot(get("/admin/announcements/create"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let token = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let submission_id = hidden_value(&html, "submission_id");
    let send = |path: String, token: &str, version, state: &str, title: &str, translation: &str| {
        let key = if path == "/admin/announcements" {
            format!("&submission_id={submission_id}")
        } else {
            String::new()
        };
        staff_post(
            &path,
            &cookie,
            format!(
                "_csrf={token}&lock_version={version}{key}&publication_state={state}&severity=info&starts_at=2026-01-01T00:00:00Z&title={title}&body=Body&title_pl=Tytul&body_pl=Tresc&translation_published_at={translation}"
            ),
        )
    };
    let service = Announcements::new(pool.clone());
    assert_eq!(
        app(true, "staff.test", true)
            .oneshot(send(
                "/admin/announcements".into(),
                "bad",
                0,
                "draft",
                "Original",
                ""
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let r = app(true, "staff.test", true)
        .oneshot(send(
            "/admin/announcements".into(),
            token,
            0,
            "draft",
            "Original",
            "",
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    let path = r.headers()["location"].to_str().unwrap().to_owned();
    let replay = app(true, "staff.test", true)
        .oneshot(send(
            "/admin/announcements".into(),
            token,
            0,
            "draft",
            "Original",
            "",
        ))
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::SEE_OTHER);
    assert_eq!(replay.headers()["location"], path);
    assert_eq!(announcement_effects(&pool).await, (1, 1, 1));
    assert!(
        service
            .active("en", OffsetDateTime::now_utc(), 10)
            .await
            .unwrap()
            .is_empty()
    );
    for (version, state, title, translation, status, visible, polish) in [
        (
            1,
            "published",
            "Original",
            "2026-01-01T00:00:00Z",
            StatusCode::SEE_OTHER,
            true,
            true,
        ),
        (1, "draft", "Stale", "", StatusCode::CONFLICT, true, true),
        (
            2,
            "published",
            "Edited",
            "2026-01-01T00:00:00Z",
            StatusCode::SEE_OTHER,
            true,
            false,
        ),
        (
            3,
            "published",
            "Edited",
            "2026-01-02T00:00:00Z",
            StatusCode::SEE_OTHER,
            true,
            true,
        ),
        (
            4,
            "draft",
            "Edited",
            "",
            StatusCode::SEE_OTHER,
            false,
            false,
        ),
    ] {
        assert_eq!(
            app(true, "staff.test", true)
                .oneshot(send(
                    path.clone(),
                    token,
                    version,
                    state,
                    title,
                    translation
                ))
                .await
                .unwrap()
                .status(),
            status
        );
        assert_eq!(
            !service
                .active("en", OffsetDateTime::now_utc(), 10)
                .await
                .unwrap()
                .is_empty(),
            visible
        );
        assert_eq!(
            !service
                .active("pl", OffsetDateTime::now_utc(), 10)
                .await
                .unwrap()
                .is_empty(),
            polish
        );
        let response = crate::today::router(pool.clone())
            .oneshot(Request::get("/en/today").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(
            to_bytes(response.into_body(), 100000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let expected = if version <= 1 { "Original" } else { "Edited" };
        assert_eq!(html.contains(expected), visible);
    }
    let response = app(true, "staff.test", true)
        .oneshot(get(&path))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("value=\"5\""));
    assert_eq!(
        app(true, "staff.test", true)
            .oneshot(get("/admin/announcements"))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(actor)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        app(true, "staff.test", true)
            .oneshot(send(path, token, 5, "published", "Denied", ""))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await
        .unwrap();
    eprintln!(
        "postgres_staff_announcement_dispatch duration: {:?}",
        started.elapsed()
    );
}

fn hidden_value<'a>(html: &'a str, name: &str) -> &'a str {
    html.split_once(&format!("name=\"{name}\" value=\""))
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap()
}

async fn dispatch(
    app: &axum::Router,
    request: Request<Body>,
    expected: StatusCode,
) -> axum::response::Response {
    let path = request.uri().clone();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected, "{path}");
    response
}

async fn response_text(response: axum::response::Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 2_000_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

async fn open_creation(app: &axum::Router) -> (String, String) {
    let response = dispatch(
        app,
        staff_get("/admin/announcements/create"),
        StatusCode::OK,
    )
    .await;
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    (cookie, response_text(response).await)
}

async fn announcement_pool(url: &str, schema: &str) -> PgPool {
    let schema = schema.to_owned();
    sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(schema)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(url)
        .await
        .unwrap()
}

async fn grant_role(pool: &PgPool, actor: Uuid, role: &str) {
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
    )
    .bind(actor)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
}

async fn announcement_effects(pool: &PgPool) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM announcements),
                (SELECT count(*) FROM editorial_revisions WHERE kind='announcement'),
                (SELECT count(*) FROM audit_log WHERE action IN
                 ('portal.announcement_saved','portal.announcement_restored'))",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

fn staff_get(path: &str) -> Request<Body> {
    Request::get(path)
        .header("host", "staff.test")
        .body(Body::empty())
        .unwrap()
}

fn staff_post(path: &str, cookie: &str, body: String) -> Request<Body> {
    Request::post(path)
        .header("host", "staff.test")
        .header("origin", "https://staff.test")
        .header("cookie", cookie)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap()
}

fn panel_config(enabled: bool) -> oteryn_admin::web::PanelConfig {
    oteryn_admin::web::PanelConfig {
        admin_panel: enabled,
        host: "staff.test".into(),
    }
}

#[tokio::test]
async fn postgres_staff_announcement_create_replays_once() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let url = std::env::var("PORTAL_TEST_DATABASE_URL").unwrap();
    let root = PgPool::connect(&url).await.unwrap();
    let schema = format!("announce_retry_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await
        .unwrap();
    let pool = announcement_pool(&url, &schema).await;
    oteryn_db::MIGRATOR
        .run_to(20261215001059, &pool)
        .await
        .unwrap();

    let actor = Uuid::now_v7();
    grant_role(&pool, actor, "content_editor").await;
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
                 VALUES ($1,'editor@example.invalid','test-password','active','en',now())",
    )
    .bind(actor)
    .execute(&pool)
    .await
    .unwrap();
    let older: Uuid = sqlx::query_scalar(
        "INSERT INTO announcements (severity,starts_at,title,body,created_by,updated_by)
         VALUES ('info',now(),'Older draft','Earlier content',$1,$1) RETURNING id",
    )
    .bind(actor)
    .fetch_one(&pool)
    .await
    .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();

    let app = |pool: &PgPool, enabled, actor, mfa| {
        staff_router(
            pool.clone(),
            panel_config(enabled),
            Staff(actor, mfa),
            Accounts,
        )
    };
    let staff = app(&pool, true, actor, true);
    let (cookie, html) = open_creation(&staff).await;
    let token = hidden_value(&html, "_csrf");
    let key: Uuid = hidden_value(&html, "submission_id").parse().unwrap();
    let fields = "publication_state=published&severity=warning&starts_at=2026-01-01T00:00:00Z&title=Retry+announcement&body=Details&title_pl=Ponowienie+ogloszenia&body_pl=Komunikat&action_label=Read&action_label_pl=Czytaj&action_url=/worlds&translation_published_at=2026-01-01T00:00:00Z";
    let payload = |token: &str, key: Uuid, fields: &str| {
        format!("_csrf={token}&lock_version=0&submission_id={key}&{fields}")
    };
    let body = payload(token, key, fields);
    let post = |body| staff_post("/admin/announcements", &cookie, body);

    let disabled = app(&pool, false, actor, true);
    dispatch(
        &disabled,
        staff_get("/admin/announcements/create"),
        StatusCode::NOT_FOUND,
    )
    .await;
    dispatch(&disabled, post(body.clone()), StatusCode::NOT_FOUND).await;
    let panel = |enabled| {
        oteryn_admin::web::router(
            pool.clone(),
            panel_config(enabled),
            Staff(actor, true),
            Accounts,
        )
    };
    let disabled_panel = dispatch(&panel(false), staff_get("/admin"), StatusCode::NOT_FOUND).await;
    assert!(
        !response_text(disabled_panel)
            .await
            .contains("/admin/announcements")
    );
    let enabled_panel = dispatch(&panel(true), staff_get("/admin"), StatusCode::OK).await;
    assert!(
        response_text(enabled_panel)
            .await
            .contains("href=\"/admin/announcements\"")
    );

    for (request, expected) in [
        (
            post(payload("bad-token", key, fields)),
            StatusCode::FORBIDDEN,
        ),
        (
            post(body.replace(&format!("&submission_id={key}"), "")),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            post(body.replace(&key.to_string(), "bad-id")),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            post(payload(token, Uuid::nil(), fields)),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            post(body.replace("/worlds", "//outside.test")),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        dispatch(&staff, request, expected).await;
    }
    assert_eq!(announcement_effects(&pool).await, (1, 0, 0));

    // A failure after the publication and submission writes must roll back both.
    sqlx::query("ALTER TABLE audit_log ADD CONSTRAINT reject_test_save CHECK (action <> 'portal.announcement_saved')")
        .execute(&pool).await.unwrap();
    dispatch(&staff, post(body.clone()), StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(announcement_effects(&pool).await, (1, 0, 0));
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM announcement_submissions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(receipts, 0);
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT reject_test_save")
        .execute(&pool)
        .await
        .unwrap();

    // Independent app instances use separate database connections for the double-submit.
    let other_pool = announcement_pool(&url, &schema).await;
    let worker = app(&other_pool, true, actor, true);
    let (first, duplicate) = tokio::join!(
        staff.clone().oneshot(post(body.clone())),
        worker.oneshot(post(body.clone()))
    );
    let first = first.unwrap();
    let duplicate = duplicate.unwrap();
    assert_eq!(first.status(), StatusCode::SEE_OTHER);
    assert_eq!(duplicate.status(), StatusCode::SEE_OTHER);
    let edit = first.headers()["location"].to_str().unwrap().to_owned();
    assert_eq!(duplicate.headers()["location"], edit);
    let base = edit.strip_suffix("/edit").unwrap();
    let id: Uuid = base.rsplit('/').next().unwrap().parse().unwrap();
    assert_eq!(announcement_effects(&pool).await, (2, 1, 1));
    other_pool.close().await;
    let restarted_pool = announcement_pool(&url, &schema).await;
    let restarted = app(&restarted_pool, true, actor, true);
    let replay = dispatch(&restarted, post(body.clone()), StatusCode::SEE_OTHER).await;
    assert_eq!(replay.headers()["location"], edit);
    dispatch(
        &restarted,
        post(body.replace("body_pl=Komunikat", "body_pl=Zmieniono")),
        StatusCode::CONFLICT,
    )
    .await;
    dispatch(
        &app(&pool, true, actor, false),
        post(body.clone()),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(announcement_effects(&pool).await, (2, 1, 1));

    let index = dispatch(
        &restarted,
        staff_get("/admin/announcements"),
        StatusCode::OK,
    )
    .await;
    let index = response_text(index).await;
    assert_eq!(index.matches(&edit).count(), 1);
    let older_edit = format!("/admin/announcements/{older}/edit");
    assert!(index.contains(&older_edit));
    let older_html = dispatch(&restarted, staff_get(&older_edit), StatusCode::OK).await;
    assert!(response_text(older_html).await.contains("Earlier content"));
    let edit_html =
        response_text(dispatch(&restarted, staff_get(&edit), StatusCode::OK).await).await;
    assert!(edit_html.contains(&format!("/admin/discovery/announcements/{id}")));
    assert!(!edit_html.contains("name=\"submission_id\""));
    assert_eq!(hidden_value(&edit_html, "lock_version"), "1");
    let history = format!("{base}/revisions");
    assert!(edit_html.contains(&history));
    let history_html = dispatch(&restarted, staff_get(&history), StatusCode::OK).await;
    assert!(
        response_text(history_html)
            .await
            .contains(&format!("{base}/revisions/"))
    );

    let public = crate::today::router(pool.clone())
        .merge(crate::discovery::public_router(pool.clone()))
        .merge(oteryn_web::seo::router(
            oteryn_web::seo::Seo::new("https://portal.test", true).unwrap(),
        ))
        .layer(axum::middleware::from_fn_with_state(
            oteryn_web::chrome::Shell {
                registry: oteryn_ui::Registry::default(),
                sessions: oteryn_web::session::SessionLayer::new(pool.clone()),
            },
            crate::discovery::shell,
        ));
    let banner_page = axum::Router::new()
        .route(
            "/{lang}/example",
            axum::routing::get(|| async { axum::response::Html("<main>Portal</main>") }),
        )
        .layer(axum::middleware::from_fn_with_state(pool.clone(), banner));
    let public_get = |path: &str| Request::get(path).body(Body::empty()).unwrap();
    let sitemap =
        response_text(dispatch(&public, public_get("/sitemap.xml"), StatusCode::OK).await).await;
    for (locale, title, label) in [
        ("en", "Retry announcement", "Read"),
        ("pl", "Ponowienie ogloszenia", "Czytaj"),
    ] {
        let detail = format!("/{locale}/announcements/{id}");
        assert!(sitemap.contains(&detail));
        for path in [
            &detail,
            &format!("/{locale}/today"),
            &format!("/{locale}/announcements/ticker"),
        ] {
            let html =
                response_text(dispatch(&public, public_get(path), StatusCode::OK).await).await;
            assert!(html.contains(title));
            if path != &detail {
                assert_eq!(html.matches(title).count(), 1);
            }
            assert!(html.contains(label));
            assert!(html.contains("href=\"/worlds\""));
        }
        let decorated = dispatch(
            &banner_page,
            public_get(&format!("/{locale}/example")),
            StatusCode::OK,
        )
        .await;
        assert_eq!(response_text(decorated).await.matches(title).count(), 1);
        let preview = format!("{base}/preview/{locale}/1");
        assert!(edit_html.contains(&preview));
        let preview = dispatch(&restarted, staff_get(&preview), StatusCode::OK).await;
        assert!(response_text(preview).await.contains(title));
    }

    assert_owner_export(&pool, actor, id, key).await;

    let original: i64 = sqlx::query_scalar(
        "SELECT id FROM editorial_revisions WHERE kind='announcement' AND object_key=$1",
    )
    .bind(id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    let restore = format!("{history}/{original}/restore");
    let restore_post = || {
        staff_post(
            &restore,
            &cookie,
            format!("_csrf={token}&expected_revision=1"),
        )
    };
    dispatch(&restarted, restore_post(), StatusCode::SEE_OTHER).await;
    dispatch(&restarted, restore_post(), StatusCode::CONFLICT).await;
    let response = dispatch(&restarted, post(body.clone()), StatusCode::SEE_OTHER).await;
    assert_eq!(response.headers()["location"], edit);
    let current: (String, i64) =
        sqlx::query_as("SELECT publication_state,lock_version FROM announcements WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(current, ("draft".into(), 2));
    assert_eq!(announcement_effects(&pool).await, (2, 2, 2));

    let admin = Uuid::now_v7();
    grant_role(&pool, admin, "platform_admin").await;
    let new_actor = app(&pool, true, admin, true);
    let (admin_cookie, admin_form) = open_creation(&new_actor).await;
    assert_ne!(hidden_value(&admin_form, "submission_id"), key.to_string());
    let admin_post = || {
        staff_post(
            "/admin/announcements",
            &admin_cookie,
            payload(hidden_value(&admin_form, "_csrf"), key, fields),
        )
    };
    let response = dispatch(&new_actor, admin_post(), StatusCode::SEE_OTHER).await;
    assert_ne!(response.headers()["location"], edit);
    let admin_replay = dispatch(&new_actor, admin_post(), StatusCode::SEE_OTHER).await;
    assert_eq!(
        admin_replay.headers()["location"],
        response.headers()["location"]
    );
    let other_submission = payload(token, Uuid::now_v7(), fields);
    let deliberate_copy = dispatch(&restarted, post(other_submission), StatusCode::SEE_OTHER).await;
    assert_ne!(deliberate_copy.headers()["location"], edit);
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(actor)
        .execute(&pool)
        .await
        .unwrap();
    dispatch(&restarted, post(body), StatusCode::FORBIDDEN).await;
    assert_eq!(announcement_effects(&pool).await, (4, 4, 4));
    restarted_pool.close().await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await
        .unwrap();
}

async fn assert_owner_export(pool: &PgPool, actor: Uuid, id: Uuid, key: Uuid) {
    // The owner-only export must contain exactly one row for the retry and no receipt data.
    use oteryn_identity::export::{ExportConfig, stream_download};
    use sha2::{Digest, Sha256};
    let session = "a".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until)
                 VALUES ($1,$2,$3,'test browser',now()+interval '1 hour',now()+interval '1 day',now()+interval '5 minutes')")
        .bind(Sha256::digest(session.as_bytes()).to_vec()).bind(actor).bind("c".repeat(64))
        .execute(pool).await.unwrap();
    assert_eq!(
        stream_download(pool, &ExportConfig::default(), &session)
            .await
            .err(),
        Some(StatusCode::NOT_FOUND)
    );
    let config = ExportConfig { enabled: true };
    let export = stream_download(pool, &config, &session).await.unwrap();
    let export: serde_json::Value =
        serde_json::from_slice(&to_bytes(export, 2_000_000).await.unwrap()).unwrap();
    let exported = export["announcements"].as_array().unwrap();
    assert_eq!(exported.len(), 2);
    assert_eq!(
        exported
            .iter()
            .filter(|row| row["id"] == id.to_string())
            .count(),
        1
    );
    assert!(!export.to_string().contains(&key.to_string()));
    sqlx::query("UPDATE web_sessions SET sudo_until=now() WHERE id_hash=$1")
        .bind(Sha256::digest(session.as_bytes()).to_vec())
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        stream_download(pool, &config, &session).await.err(),
        Some(StatusCode::FORBIDDEN)
    );
}
