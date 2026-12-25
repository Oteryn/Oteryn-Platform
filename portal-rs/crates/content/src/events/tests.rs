#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use oteryn_admin::{
    rbac::{AccountState, AccountStateReader, AccountStateUnavailable, Authorizer, CheckContext},
    web::{PanelConfig, StaffIdentity, StaffSession},
};
use oteryn_web::session::BrowserSession;
use sqlx::{AssertSqlSafe, PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;

#[derive(Clone)]
struct Identity {
    actor: Uuid,
    mfa: bool,
    state: AccountState,
}
impl StaffSession for Identity {
    async fn resolve(&self, _: &BrowserSession) -> Option<StaffIdentity> {
        Some(StaffIdentity {
            account: self.actor,
            mfa_satisfied: self.mfa,
        })
    }
}
impl AccountStateReader for Identity {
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
        Ok(self.state)
    }
}
fn context(actor: Uuid) -> CheckContext {
    CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    }
}
fn draft(slug: &str) -> Draft {
    Draft {
        reason: "Editorial test change".into(),
        starts_at: OffsetDateTime::now_utc() + time::Duration::days(1),
        ends_at: OffsetDateTime::now_utc() + time::Duration::days(2),
        featured: false,
        en: Translation {
            title: "<script>unsafe</script>".into(),
            slug: slug.into(),
            summary: "Summary".into(),
            body: "<img src=x onerror=alert(1)>".into(),
        },
        pl: None,
    }
}
#[test]
fn states_and_invalid_input_fail_closed() {
    for state in [
        "draft",
        "scheduled",
        "archived",
        "active",
        "Published",
        " published",
        "unknown",
        "",
    ] {
        assert!(!Status::visible(state));
    }
    assert!(Status::visible("published"));
    for slug in [
        "",
        "-event",
        "event-",
        "two--parts",
        "Event",
        "../event",
        "a/b",
    ] {
        assert!(!valid_slug(slug));
    }
    assert!(valid_slug("event-12"));
    let mut d = draft("valid");
    d.ends_at = d.starts_at;
    assert!(d.validate().is_err());
    let mut d = draft("valid");
    d.en.title = " ".into();
    assert!(d.validate().is_err());
    let mut d = draft("valid");
    d.pl = Some(Translation {
        title: "Title".into(),
        slug: "slug".into(),
        summary: "".into(),
        body: "Body".into(),
    });
    assert!(d.validate().is_err());
}
struct Database {
    root: PgPool,
    pool: PgPool,
    schema: String,
}
impl Database {
    async fn open() -> Option<Self> {
        let db = Self::unmigrated().await?;
        oteryn_db::migrate(&db.pool).await.unwrap();
        Some(db)
    }
    async fn unmigrated() -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("Skipping PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let root = PgPool::connect(&url).await.unwrap();
        let schema = format!("t11c_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await
            .unwrap();
        let pool = Self::connect(&url, &schema).await;
        Some(Self { root, pool, schema })
    }
    async fn connect(url: &str, schema: &str) -> PgPool {
        let path = format!("SET search_path TO {schema}");
        PgPoolOptions::new()
            .max_connections(8)
            .after_connect(move |c, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(path)).execute(c).await?;
                    Ok(())
                })
            })
            .connect(url)
            .await
            .unwrap()
    }
    async fn close(self) {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema)
            .await
            .unwrap();
        self.root.close().await;
    }
    async fn author(&self) -> (Uuid, Authorizer<Identity>, Identity) {
        let actor = Uuid::now_v7();
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(actor).execute(&self.pool).await.unwrap();
        let identity = Identity {
            actor,
            mfa: true,
            state: AccountState::Active,
        };
        (
            actor,
            Authorizer::new(self.pool.clone(), identity.clone()),
            identity,
        )
    }
}
#[tokio::test]
async fn postgres_publication_versions_validation_and_refusals() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let (actor, auth, _) = db.author().await;
    let c = context(actor);
    let events = Events::new(db.pool.clone());
    let mut missing_reason = draft("event");
    missing_reason.reason = " ".into();
    assert!(matches!(
        events.save(&auth, c, None, missing_reason).await,
        Err(Error::Invalid)
    ));
    let id = events.save(&auth, c, None, draft("event")).await.unwrap();
    assert!(events.public("en", None).await.unwrap().is_empty());
    assert!(matches!(
        events.transition(&auth, c, id, 1, "scheduled", " ").await,
        Err(Error::Invalid)
    ));
    events
        .transition(&auth, c, id, 1, "scheduled", "Editorial test change")
        .await
        .unwrap();
    assert!(events.public("en", None).await.unwrap().is_empty());
    assert!(matches!(
        events
            .transition(&auth, c, id, 1, "published", "Editorial test change")
            .await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        events
            .transition(&auth, c, id, 2, "unknown", "Editorial test change")
            .await,
        Err(Error::Invalid)
    ));
    events
        .transition(&auth, c, id, 2, "published", "Editorial test change")
        .await
        .unwrap();
    assert_eq!(events.public("en", Some("event")).await.unwrap().len(), 1);
    assert!(events.public("pl", Some("event")).await.unwrap().is_empty());
    assert_eq!(
        events.public_destination("event", "pl").await.unwrap(),
        Some(("en".into(), "event".into()))
    );
    events
        .transition(&auth, c, id, 3, "archived", "Editorial test change")
        .await
        .unwrap();
    assert!(events.public("en", None).await.unwrap().is_empty());
    assert_eq!(
        events.public_destination("event", "pl").await.unwrap(),
        None
    );
    events
        .transition(&auth, c, id, 4, "published", "Editorial test change")
        .await
        .unwrap();
    events
        .save(&auth, c, Some((id, 5)), draft("event"))
        .await
        .unwrap();
    assert!(events.public("en", None).await.unwrap().is_empty());
    assert!(matches!(
        events.save(&auth, c, Some((id, 5)), draft("event")).await,
        Err(Error::Conflict)
    ));
    let mut bad = draft("bad");
    bad.ends_at = bad.starts_at;
    assert!(matches!(
        events.save(&auth, c, None, bad).await,
        Err(Error::Invalid)
    ));
    let mut duplicate = draft("event");
    duplicate.en.title = "Different event".into();
    assert!(matches!(
        events.save(&auth, c, None, duplicate).await,
        Err(Error::Conflict)
    ));
    let denied = Authorizer::new(
        db.pool.clone(),
        Identity {
            actor,
            mfa: true,
            state: AccountState::Ambiguous,
        },
    );
    assert!(matches!(
        events
            .transition(&denied, c, id, 6, "published", "Editorial test change")
            .await,
        Err(Error::Authorization(_))
    ));
    let editor = Uuid::now_v7();
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES ('event_editor') RETURNING id")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES ($1,'events.manage')")
        .bind(role)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(editor)
        .bind(role)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(matches!(
        events
            .transition(
                &auth,
                context(editor),
                id,
                6,
                "published",
                "Editorial test change"
            )
            .await,
        Err(Error::Authorization(_))
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE target=$1")
        .bind(id.to_string())
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 6);
    // Failed translation uniqueness must roll back the event insert as well.
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    db.close().await;
}
async fn request(app: Router, path: &str) -> axum::response::Response {
    app.oneshot(
        Request::get(path)
            .header("host", "staff.test")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
}
fn staff(pool: PgPool, identity: Identity) -> Router {
    web::admin_router(
        pool,
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        identity.clone(),
        identity,
    )
}
#[tokio::test]
async fn postgres_http_public_visibility_staff_form_and_csrf() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let (actor, auth, identity) = db.author().await;
    let events = Events::new(db.pool.clone());
    let id = events
        .save(&auth, context(actor), None, draft("event"))
        .await
        .unwrap();
    assert_eq!(
        request(web::public_router(db.pool.clone()), "/en/events/event")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let r = request(
        staff(db.pool.clone(), identity.clone()),
        &format!("/admin/events/{id}/preview/en/1"),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["cache-control"], "no-store");
    let html = String::from_utf8(to_bytes(r.into_body(), 100_000).await.unwrap().to_vec()).unwrap();
    assert!(html.contains("lang=\"en\""));
    assert!(html.contains(&crate::preview::notice("en")));
    assert!(html.contains("href=\"/static/css/events-calendar.css\""));
    assert!(!html.contains("href=\"/en/events/event\""));
    assert!(html.contains("&#60;script&#62;"));
    assert!(!html.contains("<script>"));
    for suffix in ["xx/1", "pl/1", "en/999"] {
        let r = request(
            staff(db.pool.clone(), identity.clone()),
            &format!("/admin/events/{id}/preview/{suffix}"),
        )
        .await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }
    let denied = Identity {
        mfa: false,
        ..identity.clone()
    };
    let r = request(
        staff(db.pool.clone(), denied),
        &format!("/admin/events/{id}/preview/en/1"),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    events
        .transition(
            &auth,
            context(actor),
            id,
            1,
            "published",
            "Editorial test change",
        )
        .await
        .unwrap();
    let app = staff(db.pool.clone(), identity.clone());
    let stale = request(app.clone(), &format!("/admin/events/{id}/preview/en/1")).await;
    assert_eq!(stale.status(), StatusCode::NOT_FOUND);

    let (saved, english, polish) = events.load(id).await.unwrap();
    assert_eq!(saved.lock_version, 2);
    assert_eq!(english.slug, "event");
    assert!(polish.is_none());
    let editor = request(app, &format!("/admin/events/{id}/edit")).await;
    assert_eq!(editor.status(), StatusCode::OK);
    let editor = String::from_utf8(
        to_bytes(editor.into_body(), 100_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(editor.contains(&format!("href=\"/admin/events/{id}/preview/en/2\"")));

    let r = request(web::public_router(db.pool.clone()), "/en/events/event").await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["cache-control"], "no-store");
    let html = String::from_utf8(to_bytes(r.into_body(), 100000).await.unwrap().to_vec()).unwrap();
    std::fs::write("/tmp/t11c-public.html", &html).unwrap();
    assert!(html.contains("unsafe"));
    assert!(!html.contains("<script>"));
    assert!(!html.contains("<img"));
    let app = staff(db.pool.clone(), identity.clone());
    let r = request(app.clone(), &format!("/admin/events/{id}/edit")).await;
    assert_eq!(r.status(), StatusCode::OK);
    let cookie = r.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = String::from_utf8(to_bytes(r.into_body(), 100000).await.unwrap().to_vec()).unwrap();
    std::fs::write("/tmp/t11c-form.html", &html).unwrap();
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    assert!(html.contains("name=\"en_body\""));
    assert!(html.contains("name=\"status\""));
    for (language, expected) in [
        (
            "en",
            "Some information could not be accepted. Check your input and try again.",
        ),
        (
            "pl",
            "Niektóre informacje nie zostały zaakceptowane. Sprawdź dane i spróbuj ponownie.",
        ),
    ] {
        for (status, version) in [("invalid", "2"), ("archived", "invalid")] {
            let response = app
                .clone()
                .oneshot(
                    Request::post(format!("/admin/events/{id}/status"))
                        .header("host", "staff.test")
                        .header("origin", "https://staff.test")
                        .header("cookie", &cookie)
                        .header("accept-language", language)
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(Body::from(format!(
                            "_csrf={csrf}&status={status}&lock_version={version}"
                        )))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(
                to_bytes(response.into_body(), 2048).await.unwrap().as_ref(),
                expected.as_bytes(),
            );
        }
    }
    let r = app
        .clone()
        .oneshot(
            Request::post(format!("/admin/events/{id}/status"))
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(
                    "status=archived&lock_version=2&reason=Archive+editorial+event",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = app
        .clone()
        .oneshot(
            Request::post(format!("/admin/events/{id}/status"))
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&status=archived&lock_version=2&reason=Archive+editorial+event"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        request(web::public_router(db.pool.clone()), "/en/events/event")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    for (title, expected) in [
        ("", StatusCode::UNPROCESSABLE_ENTITY),
        ("Updated", StatusCode::SEE_OTHER),
    ] {
        let body = format!(
            "_csrf={csrf}&lock_version=3&reason=Edit+editorial+event&starts_at=2027-01-01T12%3A00&ends_at=2027-01-02T12%3A00&en_title={title}&en_slug=event&en_summary=Summary&en_body=Body"
        );
        let r = app
            .clone()
            .oneshot(
                Request::post(format!("/admin/events/{id}"))
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), expected);
    }
    assert_eq!(events.load(id).await.unwrap().0.status, "draft");
    let mut no_mfa = identity.clone();
    no_mfa.mfa = false;
    assert_eq!(
        request(staff(db.pool.clone(), no_mfa), "/admin/events")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    for language in ["en", "pl"] {
        assert_eq!(
            request(
                web::public_router(db.pool.clone()),
                &format!("/{language}/events")
            )
            .await
            .status(),
            StatusCode::OK
        );
    }
    assert_eq!(
        request(web::public_router(db.pool.clone()), "/de/events")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_a3_current_events_and_staff_continuation_are_reachable() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Database::open().await.expect("PostgreSQL required");
    let (actor, _, identity) = db.author().await;
    sqlx::query("INSERT INTO events(status,starts_at,ends_at,created_by,updated_by,published_by) SELECT 'published',now()-interval '2 days',now()-interval '1 day',$1,$1,$1 FROM generate_series(1,200)")
        .bind(actor).execute(&db.pool).await.unwrap();
    let current: Uuid=sqlx::query_scalar("INSERT INTO events(status,starts_at,ends_at,created_by,updated_by,published_by) VALUES('published',now()-interval '1 hour',now()+interval '1 hour',$1,$1,$1) RETURNING id")
        .bind(actor).fetch_one(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO event_translations(event_id,locale,title,slug,summary,body) SELECT e.id,l.locale,CASE WHEN e.id=$1 THEN 'Current gathering' ELSE 'Historical gathering' END,'event-'||e.id,'Community gathering','Community gathering details' FROM events e CROSS JOIN (VALUES('en'),('pl')) l(locale)")
        .bind(current).execute(&db.pool).await.unwrap();
    for lang in ["en", "pl"] {
        let response = request(
            web::public_router(db.pool.clone()),
            &format!("/{lang}/events"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(
            to_bytes(response.into_body(), 1_000_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains("Current gathering"));
        assert!(html.contains("?page=1"));
        let response = request(
            web::public_router(db.pool.clone()),
            &format!("/{lang}/events?page=1"),
        )
        .await;
        let html = String::from_utf8(
            to_bytes(response.into_body(), 1_000_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains("Historical gathering"));
    }
    let response = request(staff(db.pool.clone(), identity.clone()), "/admin/events").await;
    let html = String::from_utf8(
        to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("?page=1"));
    let response = request(staff(db.pool.clone(), identity), "/admin/events?page=1").await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("/edit"));
    db.close().await;
    eprintln!(
        "postgres_a3_current_events_and_staff_continuation_are_reachable duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_a3_events_refuse_session_revoked_after_authentication() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Database::open().await.expect("PostgreSQL required");
    let (actor, _, _) = db.author().await;
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'events-password','active','en',now())").bind(actor).bind(format!("{actor}@example.invalid")).execute(&db.pool).await.unwrap();
    let mut context = context(actor);
    context.session_proof = Some(crate::test_staff::proof(&db.pool, actor).await.unwrap());
    let auth = Authorizer::new(
        db.pool.clone(),
        oteryn_admin::web::PortalIdentity::configured(db.pool.clone()),
    );
    let events = Events::new(db.pool.clone());
    let result = crate::test_staff::race_session_revocation(&db.pool, actor, async move {
        events
            .save(&auth, context, None, draft("reviewed-event"))
            .await
    })
    .await
    .unwrap();
    assert!(matches!(
        result,
        Err(Error::Authorization(oteryn_admin::rbac::Error::Denied))
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM events")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    db.close().await;
    eprintln!(
        "postgres_a3_events_refuse_session_revoked_after_authentication duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn manage_only_save_cannot_unpublish_event() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let (publisher, auth, _) = db.author().await;
    let editor = Uuid::now_v7();
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES ('calendar_editor') RETURNING id")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES ($1,'admin.access'),($1,'events.manage')")
        .bind(role).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(editor)
        .bind(role)
        .execute(&db.pool)
        .await
        .unwrap();
    let events = Events::new(db.pool.clone());
    let content = draft("calendar-event");
    let id = events
        .save(&auth, context(editor), None, content.clone())
        .await
        .unwrap();
    events
        .transition(
            &auth,
            context(publisher),
            id,
            1,
            "published",
            "Editorial test change",
        )
        .await
        .unwrap();
    let result = events
        .save(&auth, context(editor), Some((id, 2)), content)
        .await;
    assert_eq!(
        events
            .public("en", Some("calendar-event"))
            .await
            .unwrap()
            .len(),
        1,
        "editor save removed the published event"
    );
    assert!(matches!(result, Err(Error::Authorization(_))));
    db.close().await;
}

#[tokio::test]
async fn postgres_event_save_audits_changed_content_and_removed_locale() {
    use sha2::{Digest, Sha256};

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let (actor, auth, _) = db.author().await;
    let events = Events::new(db.pool.clone());
    let mut initial = draft("content-audit");
    initial.en.title = "Original title".into();
    initial.en.body = "Original body".into();
    initial.pl = Some(Translation {
        slug: "tresc-audytu".into(),
        title: "Polski tytuł".into(),
        summary: "Opis".into(),
        body: "Polska treść".into(),
    });
    let context = context(actor);
    let id = events
        .save(&auth, context, None, initial.clone())
        .await
        .unwrap();
    events
        .transition(&auth, context, id, 1, "published", "Publish original event")
        .await
        .unwrap();
    initial.en.title = "Edited title".into();
    initial.en.body = "Edited body".into();
    initial.pl = None;
    events
        .save(&auth, context, Some((id, 2)), initial)
        .await
        .unwrap();

    let (before, after): (serde_json::Value, serde_json::Value) = sqlx::query_as(
        "SELECT before,after FROM audit_log WHERE action='events.event_updated' AND target=$1",
    )
    .bind(id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let hash = |v: &str| hex::encode(Sha256::digest(v));
    let old = &before["translations"];
    let new = &after["translations"];
    assert_eq!(before["published_by"], serde_json::json!(actor));
    assert_eq!(after.get("published_by"), Some(&serde_json::Value::Null));
    assert_eq!(old["en"]["slug"], "content-audit");
    assert_eq!(new["en"]["slug"], "content-audit");
    assert_eq!(old["en"]["title_sha256"], hash("Original title"));
    assert_eq!(new["en"]["title_sha256"], hash("Edited title"));
    assert_eq!(old["en"]["body_sha256"], hash("Original body"));
    assert_eq!(new["en"]["body_sha256"], hash("Edited body"));
    assert_eq!(old["en"]["summary_sha256"], new["en"]["summary_sha256"]);
    assert_eq!(old["pl"]["slug"], "tresc-audytu");
    assert_eq!(old["pl"]["body_sha256"], hash("Polska treść"));
    assert!(new.get("pl").is_none());
    assert!(!before.to_string().contains("Original body"));
    assert!(!after.to_string().contains("Edited body"));
    db.close().await;
}

#[tokio::test]
async fn postgres_public_events_only_link_to_nonempty_pages() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let app = web::public_router(db.pool.clone());
    for count in [200, 1] {
        sqlx::query(
            "WITH added AS (
                INSERT INTO events(status, starts_at, ends_at, created_by, updated_by, published_by)
                SELECT 'published', '2096-04-01 01:00Z'::timestamptz,
                       '2096-04-02 00:00Z'::timestamptz, $1, $1, $1
                FROM generate_series(1, $2) RETURNING id
            )
            INSERT INTO event_translations(event_id, locale, title, slug, summary, body)
            SELECT id, locale, 'Event', id::text, 'Summary', 'Body'
            FROM added CROSS JOIN (VALUES ('en'), ('pl')) AS locales(locale)",
        )
        .bind(Uuid::now_v7())
        .bind(count)
        .execute(&db.pool)
        .await
        .unwrap();
        for (lang, next) in [("en", "Next"), ("pl", "Następna")] {
            let path = format!("/{lang}/events");
            let first = public_html(&app, &path).await;
            assert_eq!(first.matches("<article ").count(), 200);
            assert_eq!(
                first.contains(&format!("href=\"?page=1\">{next}</a>")),
                count == 1
            );
            let second = public_html(&app, &format!("{path}?page=1")).await;
            assert_eq!(second.matches("<article ").count(), usize::from(count == 1));
            assert!(!second.contains("href=\"?page=2\""));

            let calendar = format!("{path}/calendar/month?month=2096-04");
            let first = public_html(&app, &calendar).await;
            assert_eq!(first.matches("id=\"day-2096-04-01\"").count(), 1);
            assert!(!first.contains("id=\"day-2096-04-02\""));
            assert_eq!(first.contains("&amp;page=1\" rel=\"next\""), count == 1);
            let second = request(app.clone(), &format!("{calendar}&page=1")).await;
            assert_eq!(
                second.status(),
                if count == 1 {
                    StatusCode::OK
                } else {
                    StatusCode::NOT_FOUND
                }
            );
            if count == 1 {
                let second = to_bytes(second.into_body(), 50_000).await.unwrap();
                let second = std::str::from_utf8(&second).unwrap();
                assert!(second.contains("&amp;page=0\" rel=\"prev\""));
                assert!(!second.contains("&amp;page=2\" rel=\"next\""));
            }

            let feed = format!("{path}/upcoming.ics");
            let first = request(app.clone(), &feed).await;
            assert_eq!(first.status(), StatusCode::OK);
            let follow = format!("<{feed}?page=1>; rel=\"next\"");
            assert_eq!(
                first
                    .headers()
                    .get(header::LINK)
                    .map(|link| link.to_str().unwrap()),
                (count == 1).then_some(follow.as_str()),
            );
            let first = to_bytes(first.into_body(), 100_000).await.unwrap();
            let first = std::str::from_utf8(&first).unwrap();
            assert_eq!(first.matches("BEGIN:VEVENT\r\n").count(), 200);
            if count == 1 {
                let second = public_html(&app, &format!("{feed}?page=1")).await;
                assert_eq!(second.matches("BEGIN:VEVENT\r\n").count(), 1);
                let uid = second
                    .lines()
                    .find(|line| line.starts_with("UID:"))
                    .unwrap();
                assert!(!first.contains(uid));
            }
        }
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_events_share_the_public_read_budget() {
    use axum::extract::ConnectInfo;
    use oteryn_web::ratelimit::{Keys, NamedPolicy, RateLimiter};
    use std::net::SocketAddr;

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let peer: SocketAddr = "192.0.2.10:443".parse().unwrap();
    let policy = NamedPolicy::PublicGameData;
    RateLimiter::new(db.pool.clone())
        .check(policy, &[Keys::source(peer.ip())])
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO web_rate_limits (limiter_name, key_hash, window_start, count)
         SELECT limiter_name, key_hash, window_start + make_interval(secs => $3 * n), $2
         FROM web_rate_limits CROSS JOIN generate_series(0, 1) AS n
         WHERE limiter_name = $1
         ON CONFLICT (limiter_name, key_hash, window_start) DO UPDATE
         SET count = excluded.count",
    )
    .bind(policy.name())
    .bind(policy.limit())
    .bind(policy.window_seconds() as f64)
    .execute(&db.pool)
    .await
    .unwrap();

    let app = web::public_router(db.pool.clone());
    for (method, path) in [
        ("GET", "/en/events"),
        ("GET", "/en/events/example"),
        ("GET", "/events/example"),
        ("GET", "/en/events/calendar/month"),
        ("POST", "/en/events/calendar/month"),
        ("GET", "/en/events/upcoming.ics"),
        ("GET", "/en/events/example/event.ics"),
    ] {
        let reply = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .extension(ConnectInfo(peer))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(reply.headers().contains_key(header::RETRY_AFTER));
    }
    db.close().await;
}

async fn public_html(app: &Router, path: &str) -> String {
    let response = app
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    response_html(response, path).await
}

async fn response_html(response: axum::response::Response, path: &str) -> String {
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    String::from_utf8(
        to_bytes(response.into_body(), 2_000_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

fn scheduled_public_app(pool: &PgPool) -> Router {
    let seo = oteryn_web::seo::Seo::new("https://portal.example", true).unwrap();
    web::public_router(pool.clone())
        .fallback(oteryn_web::redirects::redirect)
        .merge(crate::today::router(pool.clone()))
        .merge(oteryn_web::search::routes(
            oteryn_web::search::SearchState {
                pool: pool.clone(),
                world: None,
                characters: None,
            },
        ))
        .merge(oteryn_web::seo::router(seo))
        .layer(axum::middleware::from_fn_with_state(
            oteryn_web::chrome::Shell {
                registry: oteryn_ui::Registry::default(),
                sessions: oteryn_web::session::SessionLayer::new(pool.clone()),
            },
            crate::discovery::shell,
        ))
        .layer(axum::Extension(axum::extract::ConnectInfo(
            "192.0.2.10:443".parse::<std::net::SocketAddr>().unwrap(),
        )))
}

async fn assert_scheduled_event_readers(app: &Router, month: &str, visible: bool) {
    let sitemap = public_html(app, "/sitemap.xml").await;
    for (lang, slug, title, other_slug) in [
        (
            "en",
            "scheduled-gathering",
            "Scheduled gathering",
            "zaplanowane-spotkanie",
        ),
        (
            "pl",
            "zaplanowane-spotkanie",
            "Zaplanowane spotkanie",
            "scheduled-gathering",
        ),
    ] {
        let list = format!("/{lang}/events");
        let detail = format!("{list}/{slug}");
        let link = format!("href=\"{detail}\"");
        assert_eq!(
            public_html(app, &list).await.contains(&link),
            visible,
            "{list}"
        );
        for path in [
            format!("{list}/calendar/month?month={month}"),
            format!("/{lang}/today"),
            format!(
                "/{lang}/search?kind=events&q={}",
                title.split_whitespace().next().unwrap()
            ),
        ] {
            assert_eq!(
                public_html(app, &path).await.contains(&link),
                visible,
                "{path}"
            );
        }
        assert_eq!(
            public_html(app, &format!("{list}/upcoming.ics"))
                .await
                .contains(title),
            visible,
            "{list}/upcoming.ics"
        );
        assert_eq!(sitemap.contains(&detail), visible, "sitemap {detail}");

        let expected = if visible {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        let page = app
            .clone()
            .oneshot(
                Request::get(&detail)
                    .header(header::ACCEPT, "text/html")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page.status(), expected, "{detail}");
        let html = to_bytes(page.into_body(), 100_000).await.unwrap();
        let html = std::str::from_utf8(&html).unwrap();
        assert_eq!(html.contains("Editorial menu gathering"), visible);
        if visible {
            assert!(html.contains(title));
            assert!(html.contains(&format!("{detail}/event.ics")));
            assert!(html.contains(&format!("/events/{other_slug}")));
        }
        let export = request(app.clone(), &format!("{detail}/event.ics")).await;
        assert_eq!(export.status(), expected, "{detail}/event.ics");
        if visible {
            let body = to_bytes(export.into_body(), 100_000).await.unwrap();
            assert!(std::str::from_utf8(&body).unwrap().contains(title));
        }
        let alias = app
            .clone()
            .oneshot(
                Request::get(format!("/events/{other_slug}"))
                    .header(header::ACCEPT_LANGUAGE, lang)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        if visible {
            assert_eq!(alias.status(), StatusCode::MOVED_PERMANENTLY);
            assert_eq!(alias.headers()[header::LOCATION], detail);
        } else {
            assert_eq!(alias.status(), StatusCode::NOT_FOUND);
            assert!(!alias.headers().contains_key(header::LOCATION));
        }
    }
}

#[tokio::test]
async fn postgres_scheduled_event_becomes_public_at_start() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::unmigrated().await.expect("disposable PostgreSQL");
    // Schedule on the prior schema to exercise an upgrade with existing rows.
    oteryn_db::MIGRATOR
        .run_to(20261206103040, &db.pool)
        .await
        .unwrap();
    let (actor, auth, identity) = db.author().await;
    let events = Events::new(db.pool.clone());
    let mut content = draft("scheduled-gathering");
    content.en.title = "Scheduled gathering".into();
    content.pl = Some(Translation {
        title: "Zaplanowane spotkanie".into(),
        slug: "zaplanowane-spotkanie".into(),
        summary: "Opis".into(),
        body: "Program".into(),
    });
    let id = events
        .save(&auth, context(actor), None, content)
        .await
        .unwrap();
    let app = staff(db.pool.clone(), identity.clone());
    let editor = format!("/admin/events/{id}/edit");
    let form = request(app.clone(), &editor).await;
    assert_eq!(form.status(), StatusCode::OK);
    let cookie = form.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let form = to_bytes(form.into_body(), 100_000).await.unwrap();
    let form = std::str::from_utf8(&form).unwrap();
    assert!(form.contains("value=\"scheduled\""));
    let csrf = form
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let post_status =
        async |router: &Router, status: &str, token: &str, version: i64, reason: &str| {
            let request = Request::post(format!("/admin/events/{id}/status"))
                .header(header::HOST, "staff.test")
                .header(header::ORIGIN, "https://staff.test")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "status={status}&lock_version={version}&reason={reason}&_csrf={token}"
                )))
                .unwrap();
            router.clone().oneshot(request).await.unwrap()
        };
    let config = |admin_panel| PanelConfig {
        admin_panel,
        host: "staff.test".into(),
    };
    let console = |enabled| {
        oteryn_admin::web::router(
            db.pool.clone(),
            config(enabled),
            identity.clone(),
            identity.clone(),
        )
    };
    let off = console(false).merge(web::admin_router(
        db.pool.clone(),
        config(false),
        identity.clone(),
        identity.clone(),
    ));
    for path in ["/admin", "/admin/events", editor.as_str()] {
        let response = request(off.clone(), path).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = to_bytes(response.into_body(), 100_000).await.unwrap();
        assert!(
            !std::str::from_utf8(&body)
                .unwrap()
                .contains("/admin/events")
        );
    }
    assert_eq!(
        post_status(&off, "scheduled", csrf, 1, "Schedule")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let response = request(console(true), "/admin").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 100_000).await.unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("href=\"/admin/events\"")
    );
    assert_eq!(events.load(id).await.unwrap().0.status, "draft");
    for (token, reason, expected) in [
        ("", "Schedule", StatusCode::FORBIDDEN),
        (csrf, "", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let response = post_status(&app, "scheduled", token, 1, reason).await;
        assert_eq!(response.status(), expected);
    }
    assert_eq!(events.load(id).await.unwrap().0.lock_version, 1);

    // Set the fixture's time before approval and let the database clock cross it
    // without any later write to the schedule. The remaining migrations and the
    // first round of reads have to end before it, on a busy runner too.
    let (starts_at, month): (OffsetDateTime, String) = sqlx::query_as(
        "UPDATE events SET starts_at=statement_timestamp()+interval '20 seconds'
         WHERE id=$1 RETURNING starts_at, to_char(starts_at AT TIME ZONE 'UTC', 'YYYY-MM')",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let response = post_status(&app, "scheduled", csrf, 1, "Schedule").await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], editor);
    assert_eq!(
        post_status(&app, "scheduled", csrf, 1, "Schedule")
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let saved = events.load(id).await.unwrap().0;
    assert_eq!(
        (
            saved.status.as_str(),
            saved.lock_version,
            saved.published_by
        ),
        ("scheduled", 2, Some(actor))
    );
    // Existing discovery metadata must follow visibility, including menu links.
    sqlx::query(
        "INSERT INTO editorial_discovery(event_id,indexing,title_en,title_pl,description_en,description_pl,
                 placement,menu_key,menu_position,menu_label_en,menu_label_pl)
         VALUES($1,true,'','','','','community','scheduled-gathering',1,
                'Editorial menu gathering','Editorial menu gathering')",
    ).bind(id).execute(&db.pool).await.unwrap();
    oteryn_db::migrate(&db.pool).await.unwrap();
    let public = scheduled_public_app(&db.pool);
    assert_scheduled_event_readers(&public, &month, false).await;
    let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        now < starts_at,
        "pre-start requests ran after the visibility cutoff"
    );
    sqlx::query("SELECT pg_sleep(extract(epoch FROM ($1 - clock_timestamp())))")
        .bind(starts_at)
        .execute(&db.pool)
        .await
        .unwrap();
    let url = std::env::var("PORTAL_TEST_DATABASE_URL").unwrap();
    let restarted_pool = Database::connect(&url, &db.schema).await;
    let public_after_restart = scheduled_public_app(&restarted_pool);
    assert_scheduled_event_readers(&public_after_restart, &month, true).await;
    assert_eq!(
        post_status(&app, "scheduled", csrf, 2, "Reschedule")
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let after_start = events.load(id).await.unwrap().0;
    assert_eq!(
        (
            after_start.status,
            after_start.lock_version,
            after_start.published_by
        ),
        (saved.status, 2, Some(actor))
    );
    for (lang, label) in [("en", "Scheduled"), ("pl", "Zaplanowane")] {
        let panel = app
            .clone()
            .oneshot(
                Request::get("/admin/events")
                    .header(header::HOST, "staff.test")
                    .header(header::ACCEPT_LANGUAGE, lang)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(panel.status(), StatusCode::OK);
        let panel = to_bytes(panel.into_body(), 100_000).await.unwrap();
        assert!(
            std::str::from_utf8(&panel)
                .unwrap()
                .contains(&format!("{label} (2)"))
        );
        let preview = format!("/admin/events/{id}/preview/{lang}/2");
        assert_eq!(
            request(app.clone(), &preview).await.status(),
            StatusCode::OK
        );
    }
    let audits: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT after FROM audit_log WHERE action='events.status_changed' AND target=$1",
    )
    .bind(id.to_string())
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0]["published_by"], serde_json::json!(actor));
    assert_eq!(audits[0]["status"], "scheduled");

    let response = post_status(&app, "archived", csrf, 2, "Archive").await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_scheduled_event_readers(&public_after_restart, &month, false).await;
    restarted_pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn postgres_calendar_visibility_preferences_and_exports() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let (actor, auth, _) = db.author().await;
    let events = Events::new(db.pool.clone());
    let utc = |year, month, day, hour, minute| {
        time::Date::from_calendar_date(year, month, day)
            .unwrap()
            .with_hms(hour, minute, 0)
            .unwrap()
            .assume_utc()
    };
    let mut content = draft("month-meeting");
    content.starts_at = utc(2096, time::Month::March, 31, 22, 30);
    content.ends_at = utc(2096, time::Month::April, 1, 1, 30);
    content.en.title = "Meeting, west; east".to_owned();
    content.en.summary = "First line\r\nSecond \\ line".to_owned();
    let id = events
        .save(&auth, context(actor), None, content)
        .await
        .unwrap();
    let mut past = draft("past-meeting");
    past.starts_at = utc(2020, time::Month::January, 1, 1, 0);
    past.ends_at = utc(2020, time::Month::January, 1, 2, 0);
    let past_id = events
        .save(&auth, context(actor), None, past)
        .await
        .unwrap();
    let app = web::public_router(db.pool.clone());
    let month = "/en/events/calendar/month?month=2096-04";
    let detail = "/en/events/month-meeting";
    let single = "/en/events/month-meeting/event.ics";
    let upcoming = "/en/events/upcoming.ics";
    let uid = format!("UID:{id}@oteryn.com");
    let html = public_html(&app, month).await;
    assert!(!html.contains("month-meeting"));
    assert_eq!(
        request(app.clone(), single).await.status(),
        StatusCode::NOT_FOUND
    );

    for id in [id, past_id] {
        events
            .transition(
                &auth,
                context(actor),
                id,
                1,
                "published",
                "Publish meetings",
            )
            .await
            .unwrap();
    }
    let html = public_html(&app, month).await;
    assert!(html.contains("2096-03-31 22:30"));
    assert!(
        !public_html(&app, "/pl/events/calendar/month?month=2096-04")
            .await
            .contains("month-meeting")
    );
    for bad_month in ["2096-13", "2096-4", "2096-04-01", "0000-04", ""] {
        assert_eq!(
            request(
                app.clone(),
                &format!("/en/events/calendar/month?month={bad_month}")
            )
            .await
            .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    let page = request(app.clone(), month).await;
    let cookie = page.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html =
        String::from_utf8(to_bytes(page.into_body(), 200_000).await.unwrap().to_vec()).unwrap();
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    for (token, zone, expected) in [
        ("", "Europe%2FWarsaw", StatusCode::FORBIDDEN),
        (csrf, "Mars%2FOlympus", StatusCode::UNPROCESSABLE_ENTITY),
        (csrf, "Europe%2FWarsaw", StatusCode::SEE_OTHER),
    ] {
        let reply = app
            .clone()
            .oneshot(
                Request::post(month)
                    .header(header::COOKIE, &cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={token}&zone={zone}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reply.status(), expected);
        if reply.status() == StatusCode::SEE_OTHER {
            assert_eq!(reply.headers()[header::LOCATION], month);
            let prefs = reply.headers()[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap();
            let shown = app
                .clone()
                .oneshot(
                    Request::get(detail)
                        .header(header::COOKIE, prefs)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let shown =
                String::from_utf8(to_bytes(shown.into_body(), 200_000).await.unwrap().to_vec())
                    .unwrap();
            assert!(shown.contains("2096-04-01 00:30"));
            assert!(shown.contains("datetime=\"2096-03-31T22:30:00Z\""));
        } else {
            assert!(!reply.headers().contains_key(header::SET_COOKIE));
        }
    }

    let download = request(app.clone(), single).await;
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(
        download.headers()[header::CONTENT_TYPE],
        "text/calendar; charset=utf-8"
    );
    let ics = String::from_utf8(
        to_bytes(download.into_body(), 8_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(ics.contains(&uid));
    assert!(ics.contains("DTSTART:20960331T223000Z\r\n"));
    assert!(ics.contains("SUMMARY:Meeting\\, west\\; east\r\n"));
    assert!(ics.contains("DESCRIPTION:First line\\nSecond \\\\ line\r\n"));
    let feed = public_html(&app, upcoming).await;
    assert!(feed.contains(&uid));
    assert!(!feed.contains(&past_id.to_string()));

    events
        .transition(&auth, context(actor), id, 2, "archived", "Archive meeting")
        .await
        .unwrap();
    assert_eq!(
        request(app.clone(), single).await.status(),
        StatusCode::NOT_FOUND
    );
    assert!(!public_html(&app, upcoming).await.contains(&uid));
    assert!(!public_html(&app, month).await.contains("month-meeting"));
    db.close().await;
}

#[tokio::test]
async fn postgres_admin_events_list_localizes_titles_with_english_fallback() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let (actor, auth, identity) = db.author().await;
    let events = Events::new(db.pool.clone());
    let mut bilingual = draft("bilingual-event");
    bilingual.en.title = "Autumn Tournament".into();
    bilingual.pl = Some(Translation {
        title: "Jesienny Turniej".into(),
        slug: "jesienny-turniej".into(),
        summary: "Zapowiedź".into(),
        body: "Program turnieju".into(),
    });
    let id = events
        .save(&auth, context(actor), None, bilingual)
        .await
        .unwrap();
    let fallback = events
        .save(&auth, context(actor), None, draft("english-only-event"))
        .await
        .unwrap();
    let app = staff(db.pool.clone(), identity);
    let mut pages = Vec::new();
    for (locale, title) in [("en", "Autumn Tournament"), ("pl", "Jesienny Turniej")] {
        let response = app
            .clone()
            .oneshot(
                Request::get("/admin/events")
                    .header(header::HOST, "staff.test")
                    .header(header::ACCEPT_LANGUAGE, locale)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 100_000).await.unwrap();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        pages.push((title, html));
    }
    db.close().await;
    for (title, html) in pages {
        assert!(html.contains(&format!("href=\"/admin/events/{id}/edit\">{title}")));
        assert!(html.contains(&format!(
            "href=\"/admin/events/{fallback}/edit\">&#60;script&#62;unsafe&#60;/script&#62;"
        )));
        assert!(!html.contains("<script>"));
    }
}

#[tokio::test]
async fn events_archive_alias_preserves_valid_pagination() {
    let pool = oteryn_db::lazy_pool("postgres://localhost/unreachable").unwrap();
    let app = web::public_router(pool);
    for (path, expected) in [
        ("/events", "/pl/events"),
        ("/events?page=2", "/pl/events?page=2"),
    ] {
        let response = request(app.clone(), path).await;
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(response.headers()[header::LOCATION], expected);
    }
    let response = request(app, "/events?page=invalid").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key(header::LOCATION));
}

#[tokio::test]
async fn postgres_event_detail_alias_resolves_only_published_localized_slugs() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let (actor, _, _) = db.author().await;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO events(status,starts_at,ends_at,created_by,updated_by,published_by)
         VALUES ('published',now(),now()+interval '1 hour',$1,$1,$1) RETURNING id",
    )
    .bind(actor)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO event_translations(event_id,locale,title,slug,summary,body)
         VALUES ($1,'en','Event','english-event','Summary','Body'),
                ($1,'pl','Wydarzenie','polish-event','Opis','Treść')",
    )
    .bind(id)
    .execute(&db.pool)
    .await
    .unwrap();
    let app = web::public_router(db.pool.clone());
    for (path, locale, expected) in [
        ("/events/english-event", "pl", "/pl/events/polish-event"),
        ("/events/polish-event", "en", "/en/events/english-event"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::ACCEPT_LANGUAGE, locale)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(response.headers()[header::LOCATION], expected);
        assert_eq!(
            request(app.clone(), expected).await.status(),
            StatusCode::OK
        );
    }
    sqlx::query("DELETE FROM event_translations WHERE event_id=$1 AND locale='pl'")
        .bind(id)
        .execute(&db.pool)
        .await
        .unwrap();
    let fallback = app
        .clone()
        .oneshot(
            Request::get("/events/english-event")
                .header(header::COOKIE, "portal_language=pl")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fallback.status(), StatusCode::MOVED_PERMANENTLY);
    assert_eq!(
        fallback.headers()[header::LOCATION],
        "/en/events/english-event"
    );
    sqlx::query("UPDATE events SET status='draft',published_by=NULL WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await
        .unwrap();
    for path in [
        "/events/english-event",
        "/events/unknown-event",
        "/events/Invalid!",
    ] {
        assert_eq!(
            request(app.clone(), path).await.status(),
            StatusCode::NOT_FOUND
        );
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_keyless_event_create_distinguishes_conflict_from_invalid_input() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let (actor, auth, _) = db.author().await;
    let actor = context(actor);
    let events = Events::new(db.pool.clone());
    let original = draft("keyless-event");
    let id = events
        .save(&auth, actor, None, original.clone())
        .await
        .unwrap();
    assert_eq!(
        events
            .save(&auth, actor, None, original.clone())
            .await
            .unwrap(),
        id,
    );
    let mut changed = original.clone();
    changed.ends_at += time::Duration::hours(1);
    assert!(matches!(
        events.save(&auth, actor, None, changed).await,
        Err(Error::Conflict)
    ));
    let mut invalid = original;
    invalid.ends_at = invalid.starts_at;
    assert!(matches!(
        events.save(&auth, actor, None, invalid).await,
        Err(Error::Invalid)
    ));
    db.close().await;
}

#[tokio::test]
async fn postgres_event_create_replays_same_form() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    let (actor, _, identity) = db.author().await;
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'events-editor@example.invalid','fixture','active','en',now())")
        .bind(actor).execute(&db.pool).await.unwrap();
    let app = staff(db.pool.clone(), identity);
    let form = request(app.clone(), "/admin/events/create").await;
    assert_eq!(form.status(), StatusCode::OK);
    let cookie = form.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html =
        String::from_utf8(to_bytes(form.into_body(), 100_000).await.unwrap().to_vec()).unwrap();
    let field = |name: &str| {
        html.split(&format!("name=\"{name}\" value=\""))
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
    };
    let mutation = |csrf: &str, key: &str, title: &str| {
        let key_field = if key.is_empty() {
            String::new()
        } else {
            format!("&request_key={key}")
        };
        Request::post("/admin/events")
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf={csrf}{key_field}&reason=Test&starts_at=2026-12-04T10%3A00&ends_at=2026-12-04T11%3A00&en_title={title}&en_slug=event-replay&en_summary=Summary&en_body=Body")))
            .unwrap()
    };
    let key = field("request_key");
    let csrf = field("_csrf");
    let rejected = app
        .clone()
        .oneshot(mutation("bad", key, "Event"))
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
    let created = app
        .clone()
        .oneshot(mutation(csrf, key, "Event"))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::SEE_OTHER);
    let replay = app
        .clone()
        .oneshot(mutation(csrf, key, "Event"))
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::SEE_OTHER);
    assert_eq!(created.headers()["location"], replay.headers()["location"]);
    let legacy = app
        .clone()
        .oneshot(mutation(csrf, "", "Event"))
        .await
        .unwrap();
    assert_eq!(legacy.status(), StatusCode::SEE_OTHER);
    assert_eq!(created.headers()["location"], legacy.headers()["location"]);
    assert_eq!(
        app.clone()
            .oneshot(mutation(csrf, "", "Changed"))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    for (key, title, status) in [
        (key, "Changed", StatusCode::CONFLICT),
        (
            &Uuid::now_v7().to_string(),
            "Event",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let rejected = app
            .clone()
            .oneshot(mutation(csrf, key, title))
            .await
            .unwrap();
        assert_eq!(rejected.status(), status);
    }
    let audit_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='events.event_created'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(audit_count, 1);
    db.close().await;
}

#[tokio::test]
async fn events_archive_alias_negotiates_language_with_pagination() {
    let pool = oteryn_db::lazy_pool("postgres://localhost/unreachable").unwrap();
    let app = web::public_router(pool);
    for (cookie, accept, expected) in [
        ("", "en-GB", "/en/events?page=2"),
        ("portal_language=en", "pl", "/en/events?page=2"),
        ("portal_language=pl", "en", "/pl/events?page=2"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get("/events?page=2")
                    .header(header::COOKIE, cookie)
                    .header(header::ACCEPT_LANGUAGE, accept)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(response.headers()[header::LOCATION], expected);
    }
}

async fn insert_slug_collision(pool: &PgPool) -> (Uuid, Uuid) {
    let owner = Uuid::now_v7();
    let (legacy, other) = (Uuid::now_v7(), Uuid::now_v7());
    sqlx::query(
        "INSERT INTO events(id,status,starts_at,ends_at,created_by,updated_by,published_by)
         VALUES ($1,'published','2096-04-01 01:00Z','2096-04-01 02:00Z',$3,$3,$3),
                ($2,'published','2096-04-01 01:00Z','2096-04-01 02:00Z',$3,$3,$3)",
    )
    .bind(legacy)
    .bind(other)
    .bind(owner)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO event_translations(event_id,locale,title,slug,summary,body)
         VALUES ($1,'pl','Wiosenne zawody','spring','Opis','Treść'),
                ($1,'en','Spring tournament','spring-tournament','Summary','Body'),
                ($2,'en','Spring market','spring','Summary','Body')",
    )
    .bind(legacy)
    .bind(other)
    .execute(pool)
    .await
    .unwrap();
    (legacy, other)
}

#[tokio::test]
async fn postgres_event_alias_keeps_legacy_identity_across_languages() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let (legacy, other) = insert_slug_collision(&db.pool).await;
    let app = web::public_router(db.pool.clone());

    for (language, location) in [
        ("en", "/en/events/spring-tournament"),
        ("pl", "/pl/events/spring"),
    ] {
        for _ in 0..2 {
            let reply = app
                .clone()
                .oneshot(
                    Request::get("/events/spring")
                        .header(header::COOKIE, format!("portal_language={language}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(reply.status(), StatusCode::MOVED_PERMANENTLY);
            assert_eq!(reply.headers()[header::LOCATION], location);
            let export = public_html(&app, &format!("{location}/event.ics")).await;
            assert!(export.contains(&format!("UID:{legacy}@oteryn.com")));
        }
    }

    // A suspended bookmark does not acquire the other event's identity.
    sqlx::query("UPDATE events SET status='archived' WHERE id=$1")
        .bind(legacy)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        request(app.clone(), "/events/spring").await.status(),
        StatusCode::NOT_FOUND
    );
    let export = public_html(&app, "/en/events/spring/event.ics").await;
    assert!(export.contains(&format!("UID:{other}@oteryn.com")));
    db.close().await;
}

fn with_portal_shell(app: Router, pool: &PgPool) -> Router {
    let mut registry = oteryn_ui::Registry::default();
    crate::navigation::register(&mut registry);
    app.layer(axum::middleware::from_fn_with_state(
        oteryn_web::chrome::Shell {
            registry,
            sessions: oteryn_web::session::SessionLayer::new(pool.clone()),
        },
        crate::discovery::shell,
    ))
}

fn event_shell(pool: &PgPool) -> Router {
    with_portal_shell(web::public_router(pool.clone()), pool)
}

fn footer_language_link<'a>(html: &'a str, locale: &str) -> &'a str {
    let (_, footer) = html.split_once("class=\"foot-langs\"").unwrap();
    let (before, _) = footer.split_once(&format!("\" lang=\"{locale}\"")).unwrap();
    before.rsplit_once("href=\"").unwrap().1
}

#[tokio::test]
async fn postgres_event_detail_footer_keeps_event_without_discovery_metadata() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    insert_slug_collision(&db.pool).await;
    let app = event_shell(&db.pool);

    let mut lock = db.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE editorial_discovery IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();

    for (source, other_locale, target, title) in [
        (
            "/pl/events/spring",
            "en",
            "/en/events/spring-tournament",
            "Spring tournament",
        ),
        (
            "/en/events/spring-tournament",
            "pl",
            "/pl/events/spring",
            "Wiosenne zawody",
        ),
    ] {
        let html = public_html(&app, source).await;
        let alternate = footer_language_link(&html, other_locale);
        assert_eq!(alternate, target);
        assert!(public_html(&app, alternate).await.contains(title));
    }
    let english_only = public_html(&app, "/en/events/spring").await;
    assert_eq!(footer_language_link(&english_only, "pl"), "/language/pl");

    lock.rollback().await.unwrap();
    db.close().await;
}

async fn seed_bilingual_event_pages(pool: &PgPool) {
    sqlx::query(
        "WITH added AS (
            INSERT INTO events(status, starts_at, ends_at, created_by, updated_by, published_by)
            SELECT 'published', start, start + interval '1 minute', $1, $1, $1
            FROM generate_series('2096-04-01 01:00Z'::timestamptz,
                                 '2096-04-01 07:40Z'::timestamptz, interval '1 minute') start
            RETURNING id, starts_at
        )
        INSERT INTO event_translations(event_id, locale, title, slug, summary, body)
        SELECT id, locale, CASE WHEN starts_at = '2096-04-01 07:40Z' THEN 'Final event'
                                ELSE 'Earlier event' END, id::text, 'Summary', 'Body'
        FROM added CROSS JOIN (VALUES ('en'), ('pl')) AS locales(locale)",
    )
    .bind(Uuid::now_v7())
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn postgres_event_archive_footer_preserves_page() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    seed_bilingual_event_pages(&db.pool).await;
    let app = event_shell(&db.pool);

    for (from, to) in [("pl", "en"), ("en", "pl")] {
        let html = public_html(&app, &format!("/{from}/events?page=2")).await;
        let alternate = footer_language_link(&html, to);
        assert_eq!(alternate, format!("/{to}/events?page=2"));
        let target = public_html(&app, alternate).await;
        assert!(target.contains("Final event"));
        assert!(!target.contains("Earlier event"));
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_event_calendar_footer_preserves_month_and_page() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    seed_bilingual_event_pages(&db.pool).await;
    let app = event_shell(&db.pool);

    for (from, to) in [("en", "pl"), ("pl", "en")] {
        let path = format!("/{from}/events/calendar/month?month=2096-04&page=2");
        let html = public_html(&app, &path).await;
        let alternate = footer_language_link(&html, to);
        assert_eq!(
            alternate,
            format!("/{to}/events/calendar/month?month=2096-04&#38;page=2")
        );
        let target = public_html(&app, &alternate.replace("&#38;", "&")).await;
        assert!(target.contains("Final event"));
        assert!(!target.contains("Earlier event"));
        assert!(target.contains("id=\"day-2096-04-01\""));
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_staff_event_footer_switch_preserves_preview_revision_and_guard() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let (actor, auth, identity) = db.author().await;
    let events = Events::new(db.pool.clone());
    let mut content = draft("english-preview");
    content.en.title = "English preview".into();
    content.pl = Some(Translation {
        title: "Polski podgląd".into(),
        slug: "polski-podglad".into(),
        summary: "Opis".into(),
        body: "Treść".into(),
    });
    let id = events
        .save(&auth, context(actor), None, content.clone())
        .await
        .unwrap();
    let en = format!("/admin/events/{id}/preview/en/1");
    let pl = format!("/admin/events/{id}/preview/pl/1");
    let editor = format!("/admin/events/{id}/edit");
    let app = with_portal_shell(staff(db.pool.clone(), identity.clone()), &db.pool);
    let english = response_html(request(app.clone(), &en).await, &en).await;
    let switched = footer_language_link(&english, "pl");
    assert_eq!(switched, pl);
    let polish = response_html(request(app.clone(), switched).await, switched).await;
    assert!(polish.contains("<h1>Polski podgląd</h1>"));
    assert_eq!(footer_language_link(&polish, "en"), en);
    assert!(english.contains("<h1>English preview</h1>"));

    let disabled = web::admin_router(
        db.pool.clone(),
        PanelConfig {
            admin_panel: false,
            host: "staff.test".into(),
        },
        identity.clone(),
        identity.clone(),
    );
    let response = request(with_portal_shell(disabled, &db.pool), switched).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let denied = Identity {
        actor: Uuid::now_v7(),
        ..identity.clone()
    };
    assert_eq!(
        request(staff(db.pool.clone(), denied), switched)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let no_mfa = Identity {
        mfa: false,
        ..identity
    };
    assert_eq!(
        request(staff(db.pool.clone(), no_mfa), switched)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    for invalid in [
        format!("/admin/events/{id}/preview/xx/1"),
        format!("/admin/events/{id}/preview/pl/0"),
    ] {
        assert_eq!(
            request(app.clone(), &invalid).await.status(),
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        request(
            web::public_router(db.pool.clone()),
            "/pl/events/polski-podglad"
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );

    content.pl = None;
    events
        .save(&auth, context(actor), Some((id, 1)), content)
        .await
        .unwrap();
    assert_eq!(
        request(app.clone(), switched).await.status(),
        StatusCode::NOT_FOUND
    );
    let en = format!("/admin/events/{id}/preview/en/2");
    let english = response_html(request(app.clone(), &en).await, &en).await;
    let switched = footer_language_link(&english, "pl");
    assert_eq!(switched, editor);
    assert!(
        response_html(request(app.clone(), switched).await, switched)
            .await
            .contains("English preview")
    );
    db.close().await;
}
