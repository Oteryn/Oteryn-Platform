#![allow(clippy::unwrap_used)]
use super::*;
use axum::extract::Request;
#[tokio::test]
async fn disabled_router_refuses_before_database() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    use tower::ServiceExt;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .unwrap();
    let app = router(
        pool,
        PanelConfig::default(),
        WorldOptions::default(),
        oteryn_admin::web::PendingAuthentication,
        oteryn_admin::web::PendingAuthentication,
    );
    for method in [axum::http::Method::GET, axum::http::Method::POST] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/admin/world")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
#[test]
fn translations_and_bad_names() {
    for lang in ["pl", "en"] {
        assert!(!text(lang, "title").is_empty());
    }
    assert!(crate::types::validate_label("\0", "name").is_err());
}

#[test]
fn row_revision_requires_an_explicit_absence_or_valid_uuid() {
    let revision = Uuid::now_v7();
    assert_eq!(
        reviewed_revision(Some(&revision.to_string())),
        Ok(Some(revision))
    );
    assert_eq!(reviewed_revision(Some("absent")), Ok(None));
    for invalid in [None, Some(""), Some("not-a-uuid")] {
        assert_eq!(
            reviewed_revision(invalid),
            Err(StatusCode::UNPROCESSABLE_ENTITY)
        );
    }
}

#[derive(Clone)]
struct Identity {
    account: Uuid,
    mfa: bool,
    state: oteryn_admin::rbac::AccountState,
}
impl StaffSession for Identity {
    async fn resolve(&self, _: &BrowserSession) -> Option<oteryn_admin::web::StaffIdentity> {
        Some(oteryn_admin::web::StaffIdentity {
            account: self.account,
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

    async fn state(
        &self,
        _: Uuid,
    ) -> Result<oteryn_admin::rbac::AccountState, oteryn_admin::rbac::AccountStateUnavailable> {
        Ok(self.state)
    }
}
fn app(pool: PgPool, identity: Identity) -> Router {
    router(
        pool,
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        WorldOptions { enabled: true },
        identity.clone(),
        identity,
    )
}
async fn get(app: Router, uri: &str) -> Response {
    get_in(app, uri, "en").await
}
async fn get_in(app: Router, uri: &str, lang: &str) -> Response {
    use tower::ServiceExt;
    app.oneshot(
        Request::get(uri)
            .header("host", "staff.test")
            .header("accept-language", lang)
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
}
async fn post(app: Router, cookie: &str, csrf: &str, body: String) -> Response {
    post_to(app, "/admin/world", cookie, csrf, body).await
}
async fn post_to(app: Router, path: &str, cookie: &str, csrf: &str, body: String) -> Response {
    send_form(app, path, cookie, Some(csrf), body).await
}
async fn send_form(
    app: Router,
    path: &str,
    cookie: &str,
    csrf: Option<&str>,
    body: String,
) -> Response {
    use tower::ServiceExt;
    let mut request = Request::post(path)
        .header("host", "staff.test")
        .header("origin", "https://staff.test")
        .header("cookie", cookie)
        .header("content-type", "application/x-www-form-urlencoded");
    if let Some(token) = csrf {
        request = request.header("x-csrf-token", token);
    }
    app.oneshot(request.body(axum::body::Body::from(body)).unwrap())
        .await
        .unwrap()
}

async fn admin_db(url: &str) -> (PgPool, PgPool, String) {
    use sqlx::AssertSqlSafe;
    let root = PgPool::connect(url).await.unwrap();
    let schema = format!("world_admin_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await
        .unwrap();
    let pool = admin_pool(url, &schema).await;
    (root, pool, schema)
}

async fn admin_pool(url: &str, schema: &str) -> PgPool {
    let path = schema.to_owned();
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(c)
                    .await?;
                Ok(())
            })
        })
        .connect(url)
        .await
        .unwrap()
}

async fn close_admin_db(root: PgPool, pool: PgPool, schema: String) {
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await
        .unwrap();
    root.close().await;
}

struct PublicationForm {
    cookie: String,
    csrf: String,
    body: String,
}

impl PublicationForm {
    async fn submit(&self, app: &Router) -> Response {
        send_form(
            app.clone(),
            "/admin/world",
            &self.cookie,
            None,
            self.body.clone(),
        )
        .await
    }
}

async fn publication_form(app: &Router, version: Uuid, lang: &str) -> PublicationForm {
    let response = get_in(
        app.clone(),
        &format!("/admin/world?version={version}"),
        lang,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = axum::body::to_bytes(response.into_body(), 200000)
        .await
        .unwrap();
    let html = std::str::from_utf8(&html).unwrap();
    assert!(html.contains(&format!("<html lang=\"{lang}\">")));
    let form = html
        .split("</form>")
        .find(|part| part.contains("name=\"action\" value=\"publish\""))
        .unwrap();
    let fields: Vec<_> = form
        .split("<input type=\"hidden\" name=\"")
        .skip(1)
        .map(|field| {
            let (name, value) = field.split_once("\" value=\"").unwrap();
            (name, value.split('"').next().unwrap())
        })
        .collect();
    let csrf = fields.iter().find(|(name, _)| *name == "_csrf").unwrap().1;
    let body = fields
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    PublicationForm {
        cookie,
        csrf: csrf.to_owned(),
        body,
    }
}

#[tokio::test]
async fn postgres_staff_world_navigation_follows_flag() {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL").unwrap();
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (root, pool, schema) = admin_db(&url).await;
    oteryn_db::migrate(&pool).await.unwrap();
    let identity = Identity {
        account: Uuid::now_v7(),
        mfa: true,
        state: oteryn_admin::rbac::AccountState::Active,
    };
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(identity.account).execute(&pool).await.unwrap();
    let app = oteryn_admin::web::router(
        pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        identity.clone(),
        identity,
    );
    let enabled = std::env::var("OTERYN_WORLD_ADMIN").as_deref() == Ok("true");
    for lang in ["pl", "en"] {
        let response = get_in(app.clone(), "/admin", lang).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = axum::body::to_bytes(response.into_body(), 200000)
            .await
            .unwrap();
        let html = std::str::from_utf8(&html).unwrap();
        assert_eq!(html.contains("href=\"/admin/world\""), enabled);
    }
    close_admin_db(root, pool, schema).await;
}

#[tokio::test]
async fn postgres_legacy_publication_replay_preserves_newer_head() {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL").unwrap();
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (root, pool, schema) = admin_db(&url).await;
    oteryn_db::MIGRATOR
        .run_to(20261215000639, &pool)
        .await
        .unwrap();
    let first = Identity {
        account: Uuid::now_v7(),
        mfa: true,
        state: oteryn_admin::rbac::AccountState::Active,
    };
    let second = Identity {
        account: Uuid::now_v7(),
        ..first.clone()
    };
    for identity in [&first, &second] {
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
            .bind(identity.account).execute(&pool).await.unwrap();
    }
    let original = Uuid::now_v7();
    let destination = Uuid::now_v7();
    let newer = Uuid::now_v7();
    for version in [original, destination, newer] {
        sqlx::query(
            "INSERT INTO world_versions(id,source_commit,status) VALUES($1,repeat('a',40),'ready')",
        )
        .bind(version)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
        .bind(original)
        .execute(&pool)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
         VALUES($1,'world.publish',$2,'{\"version\":null}',$3,uuidv7())",
    )
    .bind(first.account)
    .bind(original.to_string())
    .bind(json!({"version":original}))
    .execute(&pool)
    .await
    .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();
    for version in [original, destination, newer] {
        sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES($1,'test','entry','{}',true)")
            .bind(version).execute(&pool).await.unwrap();
    }
    let store = WorldStore::new(pool.clone(), WorldOptions { enabled: true });
    store.allow("test", "entry").await.unwrap();

    let first_app = app(pool.clone(), first.clone());
    let second_pool = admin_pool(&url, &schema).await;
    let second_app = app(second_pool.clone(), second.clone());
    let form = publication_form(&first_app, destination, "pl").await;
    assert!(form.body.contains(&format!("expected_active={original}")));
    let stale = publication_form(&first_app, newer, "pl").await;
    assert_eq!(
        form.submit(&first_app).await.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(store.active_version_id().await.unwrap(), Some(destination));
    assert_eq!(
        form.submit(&first_app).await.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        stale.submit(&first_app).await.status(),
        StatusCode::CONFLICT
    );
    let rollback_stale = publication_form(&second_app, original, "en").await;
    let second_form = publication_form(&second_app, newer, "en").await;
    assert!(
        second_form
            .body
            .contains(&format!("expected_active={destination}"))
    );
    assert_eq!(
        second_form.submit(&second_app).await.status(),
        StatusCode::SEE_OTHER
    );

    // Recreate the first service against persisted sessions and publication receipts.
    drop(first_app);
    drop(store);
    pool.close().await;
    let pool = admin_pool(&url, &schema).await;
    let first_app = app(pool.clone(), first);
    let replay = form.submit(&first_app).await;
    assert_eq!(replay.status(), StatusCode::SEE_OTHER);
    assert_eq!(replay.headers()[header::LOCATION], "/admin/world");

    let wrong_csrf = form.body.replace(&form.csrf, "invalid");
    assert_eq!(
        send_form(
            first_app.clone(),
            "/admin/world",
            &form.cookie,
            None,
            wrong_csrf
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    let wrong_actor = form.body.replace(&form.csrf, &second_form.csrf);
    assert_eq!(
        send_form(
            second_app.clone(),
            "/admin/world",
            &second_form.cookie,
            None,
            wrong_actor
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    for (body, status) in [
        (
            form.body.replace(
                &format!("version={destination}"),
                &format!("version={newer}"),
            ),
            StatusCode::CONFLICT,
        ),
        (
            form.body.replace(
                &format!("expected_active={original}"),
                "expected_active=invalid",
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            format!("action=publish&version={destination}"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            post(first_app.clone(), &form.cookie, &form.csrf, body)
                .await
                .status(),
            status
        );
    }
    let pointers: (Uuid, Uuid) = sqlx::query_as(
        "SELECT version_id,previous_version_id FROM world_active_version WHERE singleton",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pointers, (newer, destination));
    let audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='world.publish'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audits, 3);
    let store = WorldStore::new(pool.clone(), WorldOptions { enabled: true });
    let listed = store.list_by_kind("test", None, 10).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].version_id, newer);
    assert_eq!(
        store
            .get_entity("test", "entry")
            .await
            .unwrap()
            .unwrap()
            .version_id,
        newer
    );
    assert_eq!(
        store.public_snapshot(&["test"]).await.unwrap().unwrap().0,
        newer
    );
    let mut tx = pool.begin().await.unwrap();
    assert_eq!(
        store
            .get_entity_locked(&mut tx, "test", "entry")
            .await
            .unwrap()
            .unwrap()
            .version_id,
        newer
    );
    tx.rollback().await.unwrap();
    let panel = get(first_app, "/admin/world").await;
    let html = axum::body::to_bytes(panel.into_body(), 200000)
        .await
        .unwrap();
    assert!(
        std::str::from_utf8(&html)
            .unwrap()
            .contains(&format!("<p>Active version: <code>{newer}</code></p>"))
    );

    assert_eq!(store.rollback().await.unwrap(), destination);
    assert_eq!(
        rollback_stale.submit(&second_app).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(store.active_version_id().await.unwrap(), Some(destination));
    second_pool.close().await;
    close_admin_db(root, pool, schema).await;
}

#[tokio::test]
async fn postgres_staff_publication_visibility_names_diff_and_refusals() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    use axum::body::to_bytes;
    use oteryn_admin::rbac::AccountState;
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED PostgreSQL T14C test: PORTAL_TEST_DATABASE_URL is unset");
        return;
    };
    let (root, pool, schema) = admin_db(&url).await;
    oteryn_db::migrate(&pool).await.unwrap();
    let identity = Identity {
        account: Uuid::now_v7(),
        mfa: true,
        state: AccountState::Active,
    };
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(identity.account).execute(&pool).await.unwrap();
    let one = Uuid::now_v7();
    let two = Uuid::now_v7();
    let failed = Uuid::now_v7();
    for (id, commit, status) in [
        (one, "a".repeat(40), "ready"),
        (two, "b".repeat(40), "ready"),
        (failed, "c".repeat(40), "failed"),
    ] {
        sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES($1,$2,$3)")
            .bind(id)
            .bind(commit)
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
    }
    for (id, key, data, publishable) in [
        (one, "entry", json!({"value":1}), true),
        (two, "entry", json!({"value":2}), true),
        (two, "hidden", json!({"secret":true}), false),
        (two, "<script>", json!({}), true),
    ] {
        sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES($1,'test',$2,$3,$4)").bind(id).bind(key).bind(data).bind(publishable).execute(&pool).await.unwrap();
    }
    sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
        .bind(one)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO world_versions(id,source_commit,status,created_at)
         SELECT uuidv7(), repeat('f',40), 'failed', now() + interval '1 second'
         FROM generate_series(1,100)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let response = get(
        app(pool.clone(), identity.clone()),
        &format!("/admin/world?version={two}&compare={one}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let body = String::from_utf8(
        to_bytes(response.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    assert!(body.contains("Validation results"));
    assert!(body.contains(&format!("value=\"{two}\" selected")));
    assert!(body.contains("name=\"action\" value=\"publish\""));
    assert!(!body.contains("name=\"action\" value=\"visibility\""));
    assert!(!body.contains("name=\"action\" value=\"names\""));
    assert!(body.contains("script"));
    assert!(!body.contains("<script>"));
    assert!(body.contains("value"));
    std::fs::write("/tmp/t14c-en.html", &body).unwrap();
    assert_eq!(
        get(app(pool.clone(), identity.clone()), "/admin/world?compare=")
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        get(
            app(pool.clone(), identity.clone()),
            &format!("/admin/world?version={one}&compare={one}")
        )
        .await
        .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        get(
            app(pool.clone(), identity.clone()),
            "/admin/world?version=bad"
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get(
            app(pool.clone(), identity.clone()),
            &format!("/admin/world?version={}", Uuid::now_v7())
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    let publish = publication_form(&app(pool.clone(), identity.clone()), two, "en")
        .await
        .body;
    let publish = publish
        .split('&')
        .filter(|field| !field.starts_with("_csrf="))
        .collect::<Vec<_>>()
        .join("&");
    assert_eq!(
        post(
            app(pool.clone(), identity.clone()),
            &cookie,
            "wrong",
            publish.clone()
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            app(pool.clone(), identity.clone()),
            &cookie,
            csrf,
            publish.replace(&format!("version={two}"), &format!("version={failed}"))
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(app(pool.clone(), identity.clone()), &cookie, csrf, publish)
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    let store = WorldStore::new(pool.clone(), WorldOptions { enabled: true });
    assert_eq!(store.active_version_id().await.unwrap(), Some(two));
    let visible = format!(
        "action=visibility&version={two}&kind=test&key=entry&allowed=true&row_revision=absent"
    );
    assert_eq!(
        post(
            app(pool.clone(), identity.clone()),
            &cookie,
            csrf,
            visible.clone()
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert!(store.get_entity("test", "entry").await.unwrap().is_some());
    assert_eq!(
        post(
            app(pool.clone(), identity.clone()),
            &cookie,
            csrf,
            format!("action=visibility&version={two}&kind=test&key=hidden&allowed=true&row_revision=absent")
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert!(store.get_entity("test", "hidden").await.unwrap().is_none());
    assert_eq!(
        post(
            app(pool.clone(), identity.clone()),
            &cookie,
            csrf,
            format!("action=names&version={two}&kind=test&key=entry&pl=Test&en=Example&row_revision=absent")
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(
            app(pool.clone(), identity.clone()),
            &cookie,
            csrf,
            format!(
                "action=names&version={two}&kind=test&key=entry&pl=&en=Example&row_revision=absent"
            )
        )
        .await
        .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let names: (String, String) =
        sqlx::query_as("SELECT pl,en FROM world_admin_names WHERE kind='test' AND key='entry'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(names, ("Test".into(), "Example".into()));
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action LIKE 'world.%'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 3);
    for (mfa, state) in [
        (false, AccountState::Active),
        (true, AccountState::Unknown),
        (true, AccountState::Ambiguous),
        (true, AccountState::Disabled),
    ] {
        assert_eq!(
            get(
                app(
                    pool.clone(),
                    Identity {
                        mfa,
                        state,
                        ..identity.clone()
                    }
                ),
                "/admin/world"
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
    }
    // The real audited admin action works on the dedicated native catalogue pointer.
    let fixture = catalog_fixture::supported();
    let mut source = fixture_source(&fixture);
    let candidate =
        crate::catalog::verify(&fixture.bytes, &fixture.sidecar, &source.fence).unwrap();
    assert!(native_status(&pool, &source, true).await.unwrap().is_none());
    candidate.persist_inactive(&pool).await.unwrap();
    assert!(
        native_status(&pool, &source, true)
            .await
            .unwrap()
            .unwrap()
            .capabilities
            .is_none()
    );
    let inactive = get(app(pool.clone(), identity.clone()), "/admin/world").await;
    assert_eq!(inactive.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(inactive.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains(candidate.snapshot_id()));
    assert!(html.contains("Verified import"));
    assert!(html.contains(">Inactive</dd>"));
    let review = get(
        app(pool.clone(), identity.clone()),
        &format!("/admin/world?candidate={}", candidate.snapshot_id()),
    )
    .await;
    assert_eq!(review.status(), StatusCode::OK);
    let html = to_bytes(review.into_body(), 200000).await.unwrap();
    let html = std::str::from_utf8(&html).unwrap();
    assert!(html.contains("Compare with active snapshot"));
    assert!(html.contains("oteryn:item.training_sword"));

    candidate.publish(&pool).await.unwrap();
    let status = native_status(&pool, &source, true).await.unwrap().unwrap();
    assert_eq!(status.capabilities.unwrap(), ["item"]);
    assert_eq!(status.snapshot_id, candidate.snapshot_id());
    assert!(
        native_status(&pool, &source, false)
            .await
            .unwrap()
            .unwrap()
            .capabilities
            .is_none()
    );
    source.fence.authority_epoch = "different-epoch".into();
    assert!(native_status(&pool, &source, true).await.unwrap().is_none());
    let selected = get(app(pool.clone(), identity.clone()), "/admin/world").await;
    let html = String::from_utf8(
        to_bytes(selected.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("Selected for publication"));
    let native: Uuid =
        sqlx::query_scalar("SELECT version_id FROM world_catalog_versions WHERE snapshot_id=$1")
            .bind(candidate.snapshot_id())
            .fetch_one(&pool)
            .await
            .unwrap();
    for (action, status) in [
        (
            "visibility&kind=Item&key=oteryn%3Aitem.training_sword&allowed=true&row_revision=absent",
            StatusCode::SEE_OTHER,
        ),
        ("publish", StatusCode::CONFLICT),
        (
            "names&kind=Item&key=oteryn%3Aitem.training_sword&pl=Changed&en=Changed",
            StatusCode::CONFLICT,
        ),
    ] {
        assert_eq!(
            post(
                app(pool.clone(), identity.clone()),
                &cookie,
                csrf,
                format!("action={action}&version={native}")
            )
            .await
            .status(),
            status
        );
    }
    let approved:bool=sqlx::query_scalar("SELECT allowed FROM world_visibility WHERE kind='Item' AND key='oteryn:item.training_sword'").fetch_one(&pool).await.unwrap();
    assert!(approved);
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='world.visibility' AND target=$1",
    )
    .bind(native.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audits, 1);
    assert_eq!(store.active_version_id().await.unwrap(), Some(two));
    let restore = publication_form(&app(pool.clone(), identity.clone()), one, "en")
        .await
        .body;
    // An audit failure must roll back the pointer and visibility change.
    sqlx::query("CREATE FUNCTION fail_world_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'test audit failure'; END; $$").execute(&pool).await.unwrap();
    sqlx::query("CREATE TRIGGER fail_world_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION fail_world_audit()").execute(&pool).await.unwrap();
    assert_eq!(
        post(
            app(pool.clone(), identity.clone()),
            &cookie,
            csrf,
            restore.clone()
        )
        .await
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(store.active_version_id().await.unwrap(), Some(two));
    sqlx::query("DROP TRIGGER fail_world_audit ON audit_log")
        .execute(&pool)
        .await
        .unwrap();
    exact_snapshot_rollback(&pool, &identity, &cookie, csrf)
        .await
        .unwrap();
    // With no puzzle today, a scheduled puzzle alone must also block publication.
    sqlx::query(
        "INSERT INTO puzzles_daily (day,kind,world_version,definition,image)
         VALUES ((clock_timestamp() AT TIME ZONE 'UTC')::date+2,'atlas',$1,'{}',decode('01','hex'))",
    )
    .bind(two)
    .execute(&pool)
    .await
    .unwrap();
    let blocked = publication_form(&app(pool.clone(), identity.clone()), one, "en")
        .await
        .body;
    assert_eq!(
        post(app(pool.clone(), identity.clone()), &cookie, csrf, blocked)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(store.active_version_id().await.unwrap(), Some(two));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log WHERE action='world.publish' AND target=$1"
        )
        .bind(one.to_string())
        .fetch_one(&pool)
        .await
        .unwrap(),
        0
    );
    sqlx::query(
        "INSERT INTO puzzles_daily (id,day,kind,world_version,definition)
         VALUES (uuidv7(),(clock_timestamp() AT TIME ZONE 'UTC')::date,'quiz',$1,'{}')",
    )
    .bind(two)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        post(
            app(pool.clone(), identity.clone()),
            &cookie,
            csrf,
            restore.clone(),
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(store.active_version_id().await.unwrap(), Some(two));
    sqlx::query("DELETE FROM role_permissions WHERE permission='game_catalog.snapshots.activate'")
        .execute(&pool)
        .await
        .unwrap();
    let inspect = get(
        app(pool.clone(), identity.clone()),
        &format!("/admin/world?version={one}"),
    )
    .await;
    assert_eq!(inspect.status(), StatusCode::OK);
    let html = to_bytes(inspect.into_body(), 200000).await.unwrap();
    let html = std::str::from_utf8(&html).unwrap();
    assert!(html.contains("Validation results"));
    assert!(!html.contains("name=\"action\" value=\"publish\""));
    assert_eq!(
        post(
            app(pool.clone(), identity.clone()),
            &cookie,
            csrf,
            restore.clone()
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(identity.account)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        get(app(pool.clone(), identity), "/admin/world")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    close_admin_db(root, pool, schema).await;
}

// Native review runs in its own schema: the exact-rollback flow above leaves an
// operator selection that pauses automatic publication by design.
#[tokio::test]
async fn postgres_native_review_authorizes_only_current_pin() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    use oteryn_admin::rbac::AccountState;
    use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED PostgreSQL native review test: PORTAL_TEST_DATABASE_URL is unset");
        return;
    };
    let root = PgPool::connect(&url).await.unwrap();
    let schema = format!("world_review_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await
        .unwrap();
    let path = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(c)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();
    let identity = Identity {
        account: Uuid::now_v7(),
        mfa: true,
        state: AccountState::Active,
    };
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(identity.account).execute(&pool).await.unwrap();
    sqlx::query("CREATE FUNCTION fail_world_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'test audit failure'; END; $$").execute(&pool).await.unwrap();
    let fixture = catalog_fixture::supported();
    publish_fixture(&pool, &fixture).await.unwrap();
    native_review_authorizes_only_current_pin(&pool, &identity, &fixture).await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema)
        .await
        .unwrap();
    root.close().await;
}

fn fixture_source(fixture: &catalog_fixture::Fixture) -> Source {
    Source::local(
        "unavailable-producer".into(),
        crate::catalog::Fence {
            source_revision: fixture.text("source_revision"),
            authority_epoch: fixture.text("authority_epoch"),
            ruleset_id: fixture.text("ruleset_id"),
            content_profile_id: fixture.text("content_profile_id"),
            snapshot_id: fixture.text("snapshot_id"),
        },
        fixture.sha256(),
    )
}

fn native_app(pool: &PgPool, identity: &Identity, source: Source, enabled: bool) -> Router {
    guarded_router(
        pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        identity.clone(),
        identity.clone(),
        Some(source),
        enabled,
    )
}

fn authorization_body(source: &Source, active: &str, configured: &str) -> String {
    let fence = &source.fence;
    format!(
        "snapshot_id={}&artifact_sha256={}&source_revision={}&authority_epoch={}&ruleset_id={}&content_profile_id={}&active={active}&configured={configured}",
        fence.snapshot_id,
        source.expected_sha256,
        fence.source_revision,
        fence.authority_epoch,
        fence.ruleset_id,
        fence.content_profile_id,
    )
}

async fn native_review_authorizes_only_current_pin(
    pool: &PgPool,
    identity: &Identity,
    active: &catalog_fixture::Fixture,
) {
    use crate::catalog::{CatalogStore, RetryPolicy, refresh_source_in_background, verify};
    use std::sync::atomic::AtomicBool;
    let previous = active.text("snapshot_id");
    let mut input = catalog_fixture::supported_source();
    input["authority_epoch"] = "native-epoch-2".into();
    input["entities"][0]["data"]["attack"] = 8.into();
    for index in 0..51 {
        input["entities"].as_array_mut().unwrap().push(json!({
            "type": "item",
            "content_key": format!("oteryn:item.zz_{index:03}"),
            "capability_id": "item",
            "data": { "name": format!("Training item {index}") }
        }));
    }
    let next = catalog_fixture::emit(input);
    let source = fixture_source(&next);
    let candidate = verify(&next.bytes, &next.sidecar, &source.fence).unwrap();
    candidate.persist_inactive(pool).await.unwrap();
    let id = candidate.snapshot_id();
    let review = get(
        native_app(pool, identity, source.clone(), true),
        &format!("/admin/world?candidate={id}"),
    )
    .await;
    assert_eq!(review.status(), StatusCode::OK);
    let cookie = review.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = axum::body::to_bytes(review.into_body(), 200000)
        .await
        .unwrap();
    let html = std::str::from_utf8(&html).unwrap();
    assert!(html.contains(&previous));
    assert!(html.contains("supported / complete"));
    assert!(html.contains("oteryn:item.training_sword"));
    assert!(html.contains("Showing the first 50 record changes."));
    assert!(!html.contains("oteryn:item.zz_050"));
    assert!(html.contains("Authorize publication"));
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();

    let route = "/admin/world/catalog/authorize";
    let correct = authorization_body(&source, &previous, "");
    let mut changed = source.clone();
    changed.expected_sha256 = "0".repeat(64);
    let inactive = CatalogStore::new(pool.clone(), Some(source.clone()));
    for (enabled, mfa, token, form, expected) in [
        (false, true, csrf, correct.clone(), StatusCode::NOT_FOUND),
        (true, false, csrf, correct.clone(), StatusCode::FORBIDDEN),
        (true, true, "wrong", correct.clone(), StatusCode::FORBIDDEN),
        (
            true,
            true,
            csrf,
            authorization_body(&changed, &previous, ""),
            StatusCode::CONFLICT,
        ),
        (
            true,
            true,
            csrf,
            authorization_body(&source, "", ""),
            StatusCode::CONFLICT,
        ),
    ] {
        let actor = Identity {
            mfa,
            ..identity.clone()
        };
        assert_eq!(
            post_to(
                native_app(pool, &actor, source.clone(), enabled),
                route,
                &cookie,
                token,
                form
            )
            .await
            .status(),
            expected
        );
    }
    let receipt_count = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_log WHERE action=$1 AND target=$2")
            .bind(review::AUTHORIZE)
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    assert_eq!(receipt_count().await, 0);
    sqlx::query("CREATE TRIGGER fail_world_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION fail_world_audit()")
        .execute(pool).await.unwrap();
    assert_eq!(
        post_to(
            native_app(pool, identity, source.clone(), true),
            route,
            &cookie,
            csrf,
            correct.clone()
        )
        .await
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    sqlx::query("DROP TRIGGER fail_world_audit ON audit_log")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(receipt_count().await, 0);
    for _ in 0..2 {
        assert_eq!(
            post_to(
                native_app(pool, identity, source.clone(), true),
                route,
                &cookie,
                csrf,
                correct.clone()
            )
            .await
            .status(),
            StatusCode::SEE_OTHER
        );
    }
    assert_eq!(receipt_count().await, 1);
    assert!(inactive.active_version_id().await.unwrap().is_none());
    refresh_source_in_background(
        pool.clone(),
        source,
        true,
        RetryPolicy::new(1, 1, 1).unwrap(),
        Arc::new(AtomicBool::new(false)),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(inactive.active_version_id().await.unwrap().is_some());
    let audited: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log a JOIN audit_log r ON a.after->>'authorization_id'=r.id::text
         WHERE a.action='world.catalog.activated' AND r.action=$1 AND a.target=$2 AND a.actor=$3 AND r.actor=$3)",
    )
    .bind(review::AUTHORIZE).bind(id).bind(identity.account).fetch_one(pool).await.unwrap();
    assert!(audited);

    let mut input = catalog_fixture::supported_source();
    input["source_revision"] = "c".repeat(40).into();
    let retired = catalog_fixture::emit(input);
    let retired_source = fixture_source(&retired);
    verify(&retired.bytes, &retired.sidecar, &retired_source.fence)
        .unwrap()
        .persist_inactive(pool)
        .await
        .unwrap();
    let form = authorization_body(&retired_source, id, id);
    assert_eq!(
        post_to(
            native_app(pool, identity, retired_source, true),
            route,
            &cookie,
            csrf,
            form
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert!(inactive.active_version_id().await.unwrap().is_some());
}

use crate::catalog_fixture;

async fn publish_fixture(
    pool: &PgPool,
    fixture: &catalog_fixture::Fixture,
) -> Result<(Source, Uuid), Box<dyn std::error::Error>> {
    let source = fixture_source(fixture);
    let candidate = catalog::verify(&fixture.bytes, &fixture.sidecar, &source.fence)?;
    candidate.persist_inactive(pool).await?;
    candidate.publish(pool).await?;
    let version =
        sqlx::query_scalar("SELECT version_id FROM world_catalog_versions WHERE snapshot_id=$1")
            .bind(candidate.snapshot_id())
            .fetch_one(pool)
            .await?;
    Ok((source, version))
}

async fn authorize_current_cut(
    pool: &PgPool,
    identity: &Identity,
    source: &Source,
) -> Result<(), Box<dyn std::error::Error>> {
    let cut = catalog::review::cut(pool, false).await?;
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
         VALUES ($1,$2,$3,$4,$5,uuidv7())",
    )
    .bind(identity.account)
    .bind(catalog::review::AUTHORIZE)
    .bind(&source.fence.snapshot_id)
    .bind(json!(cut))
    .bind(json!(catalog::review::Pin::from(source)))
    .execute(pool)
    .await?;
    Ok(())
}

async fn reviewed_authorization_form(
    pool: &PgPool,
    identity: &Identity,
    source: &Source,
    active: &str,
    configured: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = get(
        native_app(pool, identity, source.clone(), true),
        &format!("/admin/world?candidate={}", source.fence.snapshot_id),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = axum::body::to_bytes(response.into_body(), 200000).await?;
    let html = std::str::from_utf8(&html)?;
    assert!(html.contains("Authorize publication"));
    let mut form = authorization_body(source, active, configured);
    for field in ["rollback_token", "rollback_selected"] {
        if let Some((_, value)) = html.split_once(&format!("name=\"{field}\" value=\"")) {
            form.push_str(&format!("&{field}={}", value.split('"').next().unwrap()));
        }
    }
    Ok(form)
}

async fn exact_snapshot_rollback(
    pool: &PgPool,
    identity: &Identity,
    cookie: &str,
    csrf: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::catalog::{Error, RetryPolicy, refresh_source_in_background};
    use std::{sync::atomic::AtomicBool, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    let retired = sqlx::query_scalar::<_, Uuid>("SELECT version_id FROM world_catalog_versions")
        .fetch_one(pool)
        .await?;
    let mut input = catalog_fixture::supported_source();
    input["authority_epoch"] = "native-epoch-2".into();
    let mut other = input.clone();
    other["content_profile_id"] = "oteryn:profile.other".into();
    let (_, incompatible) = publish_fixture(pool, &catalog_fixture::emit(other)).await?;
    let (a, av) = publish_fixture(pool, &catalog_fixture::emit(input.clone())).await?;
    input["source_revision"] = "b".repeat(40).into();
    input["entities"][0]["data"]["name"] = "Revised Training Sword".into();
    let fixture = catalog_fixture::emit(input.clone());
    let mut b = fixture_source(&fixture);
    let artifact = tempfile::NamedTempFile::new()?;
    std::fs::write(artifact.path(), &fixture.bytes)?;
    b.file = artifact.path().into();
    let policy = RetryPolicy::new(1, 1, 1)?;
    // Configured refresh publishes only a staff-authorized, reviewed pin.
    catalog::verify(&fixture.bytes, &fixture.sidecar, &b.fence)?
        .persist_inactive(pool)
        .await?;
    authorize_current_cut(pool, identity, &b).await?;
    refresh_source_in_background(
        pool.clone(),
        b.clone(),
        true,
        policy,
        Arc::new(AtomicBool::new(false)),
    )
    .await??;
    artifact.close()?;
    let bv: Uuid =
        sqlx::query_scalar("SELECT version_id FROM world_catalog_versions WHERE snapshot_id=$1")
            .bind(&b.fence.snapshot_id)
            .fetch_one(pool)
            .await?;

    let reader = CatalogStore::new(pool.clone(), Some(b.clone()));
    let active = || reader.active_version_id();
    let key = "oteryn:item.training_sword";
    assert_eq!(active().await?, Some(bv));
    assert_eq!(
        reader.get_entity("Item", key).await?.unwrap().data["name"],
        "Revised Training Sword"
    );

    let rollback_app = |staff: Identity, enabled| {
        let app = app(pool.clone(), staff);
        if enabled {
            app.layer(Extension(b.clone()))
        } else {
            app
        }
    };
    let inspect = get(
        rollback_app(identity.clone(), true),
        &format!("/admin/world?version={av}"),
    )
    .await;
    assert_eq!(inspect.status(), StatusCode::OK);
    let html = axum::body::to_bytes(inspect.into_body(), 200000).await?;
    assert!(std::str::from_utf8(&html)?.contains("name=\"action\" value=\"rollback\""));
    let request = |staff, version, proof, enabled, token: &str| {
        post(
            rollback_app(staff, enabled),
            cookie,
            proof,
            format!("action=rollback&version={version}&expected_rollback_token={token}"),
        )
    };
    let no_mfa = Identity {
        mfa: false,
        ..identity.clone()
    };
    for (actor, proof, enabled, status) in [
        (identity.clone(), csrf, false, StatusCode::NOT_FOUND),
        (no_mfa, csrf, true, StatusCode::FORBIDDEN),
        (identity.clone(), "wrong", true, StatusCode::FORBIDDEN),
    ] {
        assert_eq!(
            request(actor, av, proof, enabled, "absent").await.status(),
            status
        );
        assert_eq!(active().await?, Some(bv));
    }
    sqlx::query("DELETE FROM role_permissions WHERE permission='game_catalog.snapshots.activate' AND role_id=(SELECT id FROM roles WHERE key='platform_admin')")
        .execute(pool).await?;
    assert_eq!(
        request(identity.clone(), av, csrf, true, "absent")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(active().await?, Some(bv));
    sqlx::query("INSERT INTO role_permissions(role_id, permission) SELECT id, 'game_catalog.snapshots.activate' FROM roles WHERE key='platform_admin'")
        .execute(pool).await?;
    for version in [incompatible, retired] {
        assert_eq!(
            request(identity.clone(), version, csrf, true, "absent")
                .await
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(active().await?, Some(bv));
    }

    sqlx::query("CREATE TRIGGER fail_world_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION fail_world_audit()")
        .execute(pool).await?;
    assert_eq!(
        request(identity.clone(), av, csrf, true, "absent")
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(active().await?, Some(bv));
    sqlx::query("DROP TRIGGER fail_world_audit ON audit_log")
        .execute(pool)
        .await?;

    input["source_revision"] = "c".repeat(40).into();
    let c = catalog_fixture::emit(input);
    let mut source = fixture_source(&c);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    source.file = std::path::PathBuf::new();
    source.url = Some(url::Url::parse(&format!(
        "http://{}/catalog",
        listener.local_addr()?
    ))?);
    let delayed = refresh_source_in_background(
        pool.clone(),
        source,
        true,
        policy,
        Arc::new(AtomicBool::new(false)),
    );
    // Receipt of the fetch proves the worker already observed B.
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await??;
    let mut buffer = [0; 4096];
    assert!(socket.read(&mut buffer).await? > 0);
    // Even a staff authorization for the cut the worker observed cannot override
    // the operator's rollback selection.
    let c_source = fixture_source(&c);
    catalog::verify(&c.bytes, &c.sidecar, &c_source.fence)?
        .persist_inactive(pool)
        .await?;
    authorize_current_cut(pool, identity, &c_source).await?;

    assert_eq!(
        request(identity.clone(), av, csrf, true, "absent")
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(active().await?, Some(av));
    assert_eq!(
        reader.get_entity("Item", key).await?.unwrap().data["name"],
        "Training Sword"
    );
    assert_eq!(
        reader.list_by_kind("Item", None, 10).await?[0].version_id,
        av
    );

    socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                c.bytes.len()
            )
            .as_bytes(),
        )
        .await?;
    socket.write_all(&c.bytes).await?;
    assert_eq!(delayed.await?, Err(Error::ProvenanceConflict));
    assert_eq!(active().await?, Some(av));
    assert_eq!(
        CatalogStore::new(pool.clone(), Some(a.clone()))
            .active_version_id()
            .await?,
        None
    );
    let ready = Arc::new(AtomicBool::new(false));
    assert_eq!(
        refresh_source_in_background(pool.clone(), b.clone(), true, policy, ready.clone())
            .await??,
        Some(b.fence.snapshot_id.clone()),
    );
    assert_eq!(
        reader
            .clone()
            .with_readiness(ready)
            .active_version_id()
            .await?,
        Some(av)
    );

    let source_state: (String, String) = sqlx::query_as(
        "SELECT configured_snapshot_id, authority_epoch FROM world_catalog_publication WHERE singleton",
    ).fetch_one(pool).await?;
    assert_eq!(
        source_state,
        (b.fence.snapshot_id.clone(), b.fence.authority_epoch.clone())
    );

    let audits: Vec<(Option<Uuid>, String, serde_json::Value, serde_json::Value)> = sqlx::query_as(
        "SELECT actor, target, before, after FROM audit_log WHERE action='world.rollback'",
    )
    .fetch_all(pool)
    .await?;
    assert_eq!(
        audits,
        vec![(
            Some(identity.account),
            a.fence.snapshot_id.clone(),
            json!({"snapshot_id":b.fence.snapshot_id}),
            json!({"snapshot_id":a.fence.snapshot_id})
        )]
    );
    let review_page = get(
        native_app(pool, identity, b.clone(), true),
        &format!("/admin/world?candidate={}", b.fence.snapshot_id),
    )
    .await;
    assert_eq!(review_page.status(), StatusCode::OK);
    let html = axum::body::to_bytes(review_page.into_body(), 200000).await?;
    assert!(std::str::from_utf8(&html)?.contains(&format!(
        r#"href="/admin/world?version={bv}">Restore configured catalog</a>"#
    )));
    let paused = catalog::review::cut(pool, false).await?;
    let token = paused.rollback_token.unwrap().to_string();
    let restore = get(
        rollback_app(identity.clone(), true),
        &format!("/admin/world?version={bv}"),
    )
    .await;
    assert_eq!(restore.status(), StatusCode::OK);
    let html = axum::body::to_bytes(restore.into_body(), 200000).await?;
    let html = std::str::from_utf8(&html)?;
    assert!(html.contains("Restore configured catalog"));
    assert!(html.contains(&format!(
        r#"name="expected_rollback_token" value="{token}""#
    )));

    for (proof, submitted, expected) in [
        ("wrong", token.as_str(), StatusCode::FORBIDDEN),
        (csrf, "malformed", StatusCode::UNPROCESSABLE_ENTITY),
        (csrf, "absent", StatusCode::CONFLICT),
    ] {
        assert_eq!(
            request(identity.clone(), bv, proof, true, submitted)
                .await
                .status(),
            expected
        );
        assert_eq!(active().await?, Some(av));
    }
    assert_eq!(
        request(identity.clone(), bv, csrf, true, &token)
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(active().await?, Some(bv));
    let restored = catalog::review::cut(pool, false).await?;
    assert!(!restored.rollback_selected);
    let restored_token = restored.rollback_token.unwrap().to_string();
    assert_ne!(restored_token, token);
    assert_eq!(
        request(identity.clone(), bv, csrf, true, &token)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM audit_log WHERE action='world.catalog.restored' AND actor=$1 AND target=$2)"
    ).bind(identity.account).bind(&b.fence.snapshot_id).fetch_one(pool).await?);
    assert_eq!(
        request(identity.clone(), av, csrf, true, &restored_token)
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(active().await?, Some(av));

    let resume_path = "/admin/world/catalog/authorize";
    let review = |pin| {
        reviewed_authorization_form(
            pool,
            identity,
            pin,
            &a.fence.snapshot_id,
            &b.fence.snapshot_id,
        )
    };
    let stale = review(&c_source).await?;
    let reselect = review(&b).await?;
    assert_eq!(
        post_to(
            native_app(pool, identity, b.clone(), true),
            resume_path,
            cookie,
            csrf,
            reselect
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    refresh_source_in_background(
        pool.clone(),
        b.clone(),
        true,
        policy,
        Arc::new(AtomicBool::new(false)),
    )
    .await??;
    assert_eq!(active().await?, Some(bv));
    let token = catalog::review::cut(pool, false)
        .await?
        .rollback_token
        .unwrap()
        .to_string();
    assert_eq!(
        request(identity.clone(), av, csrf, true, &token)
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(active().await?, Some(av));

    let resume_app = || native_app(pool, identity, c_source.clone(), true);
    assert_eq!(
        post_to(resume_app(), resume_path, cookie, csrf, stale)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let resume_form = review(&c_source).await?;
    assert_eq!(
        post_to(
            resume_app(),
            resume_path,
            cookie,
            "wrong",
            resume_form.clone()
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(active().await?, Some(av));
    assert_eq!(
        post_to(resume_app(), resume_path, cookie, csrf, resume_form)
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    let ready = Arc::new(AtomicBool::new(false));
    assert_eq!(
        refresh_source_in_background(pool.clone(), c_source.clone(), true, policy, ready.clone())
            .await?,
        Ok(Some(c_source.fence.snapshot_id.clone()))
    );
    let current = CatalogStore::new(pool.clone(), Some(c_source.clone())).with_readiness(ready);
    assert!(current.active_version_id().await?.is_some());
    assert_eq!(active().await?, None);
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT rollback_selected FROM world_catalog_publication WHERE singleton"
        )
        .fetch_one(pool)
        .await?
    );
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM audit_log
         WHERE action='world.catalog.activated' AND actor=$1 AND target=$2)"
        )
        .bind(identity.account)
        .bind(&c_source.fence.snapshot_id)
        .fetch_one(pool)
        .await?
    );
    Ok(())
}

#[tokio::test]
async fn postgres_achievement_catalogue_rolls_back_if_staff_proof_expires_after_write() {
    use sha2::{Digest, Sha256};

    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!(
            "SKIPPED achievement catalogue PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset"
        );
        return;
    };
    let source_revision = "a".repeat(40);
    let catalogue_revision = format!("sha256:{}", "b".repeat(64));
    let data = serde_json::to_vec(&json!({
        "contract_version": 1,
        "source_revision": source_revision,
        "catalogue_revision": catalogue_revision,
        "achievements": [{
            "achievement_id": "oteryn:achievement/expedition",
            "name": "Expedition",
            "version": "1",
            "featureable": true
        }]
    }))
    .unwrap();
    if std::env::var_os("OTERYN_WORLD_ACHIEVEMENT_EXPIRY_TEST").is_none() {
        let dir = tempfile::tempdir().unwrap();
        let artifact = dir.path().join("achievements.json");
        let digest = hex::encode(Sha256::digest(&data));
        std::fs::write(&artifact, &data).unwrap();
        std::fs::write(
            dir.path().join("achievements.json.sha256"),
            format!("{digest}\n"),
        )
        .unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "admin::tests::postgres_achievement_catalogue_rolls_back_if_staff_proof_expires_after_write",
                "--nocapture",
            ])
            .env("OTERYN_WORLD_ACHIEVEMENT_EXPIRY_TEST", "1")
            .env("OTERYN_G4_ACHIEVEMENT_CATALOG_ADMIN", "true")
            .env("OTERYN_G4_ACHIEVEMENT_CATALOG_FILE", artifact)
            .env("OTERYN_G4_ACHIEVEMENT_CATALOG_SOURCE_REVISION", source_revision)
            .env("OTERYN_G4_ACHIEVEMENT_CATALOG_SHA256", digest)
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr),
        );
        return;
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let root = PgPool::connect(&url).await.unwrap();
    let schema = format!("achievement_authority_{}", Uuid::now_v7().simple());
    oteryn_db::test_support::create_fixture_schema(&root, &schema)
        .await
        .unwrap();
    let pool = PgPool::connect_with(
        root.connect_options()
            .as_ref()
            .clone()
            .options([("search_path", schema.as_str())]),
    )
    .await
    .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();

    let actor = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'world-staff@example.invalid','fixture','active','en',now())")
        .bind(actor).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(actor).execute(&pool).await.unwrap();
    let grant = "a".repeat(64);
    let session = "b".repeat(64);
    let csrf = "c".repeat(64);
    sqlx::query(
        "INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,'fixture',true)",
    )
    .bind(actor)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
        SELECT sha256(convert_to($2,'UTF8')),account_id,generation,sha256(convert_to('fixture','UTF8')),'grant',now()+interval '1 hour'
        FROM account_mfa_totp WHERE account_id=$1")
        .bind(actor).bind(&grant).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,data,idle_expires_at,absolute_expires_at,authorization_generation)
        SELECT sha256(convert_to($2,'UTF8')),id,$3,'fixture',jsonb_build_object('mfa_grant',$4::text),now()+interval '1 hour',now()+interval '1 day',native_security_generation
        FROM accounts WHERE id=$1")
        .bind(actor).bind(&session).bind(&csrf).bind(&grant).execute(&pool).await.unwrap();

    // Expire the durable proof during the final write, without racing wall-clock
    // time or waiting behind the session locks held by the mutation.
    sqlx::raw_sql(
        "CREATE FUNCTION expire_catalogue_proof() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
            IF NEW.action = 'world.achievement_catalogue.import' THEN
                UPDATE account_mfa_tokens SET expires_at=clock_timestamp() WHERE account_id=NEW.actor;
            ELSIF NEW.action = 'world.achievement_catalogue.activate' THEN
                UPDATE web_sessions SET absolute_expires_at=clock_timestamp() WHERE account_id=NEW.actor;
            END IF;
            RETURN NEW;
         END $$;
         CREATE TRIGGER expire_catalogue_proof AFTER INSERT ON audit_log
         FOR EACH ROW EXECUTE FUNCTION expire_catalogue_proof();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let app = app(
        pool.clone(),
        Identity {
            account: actor,
            mfa: true,
            state: oteryn_admin::rbac::AccountState::Active,
        },
    );
    let cookie = format!("{}={session}", oteryn_web::session::COOKIE_NAME);
    let path = "/admin/world/achievement-catalogue";
    let import = post_to(app.clone(), path, &cookie, &csrf, "action=import".into())
        .await
        .status();
    let imported: i64 = sqlx::query_scalar("SELECT count(*) FROM achievement_catalogue_entries")
        .fetch_one(&pool)
        .await
        .unwrap();

    // Stage directly so the activation case also runs against the unfixed handler.
    let candidate = catalog::achievements::Source::configured()
        .unwrap()
        .read()
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    candidate.persist_inactive(&mut tx).await.unwrap();
    sqlx::query("UPDATE account_mfa_tokens SET expires_at=clock_timestamp()+interval '1 hour' WHERE account_id=$1")
        .bind(actor).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let activate = post_to(
        app,
        path,
        &cookie,
        &csrf,
        format!("action=activate&catalogue_revision={catalogue_revision}"),
    )
    .await
    .status();
    let active: bool = sqlx::query_scalar("SELECT activated_at IS NOT NULL FROM achievement_catalogue_revisions WHERE catalogue_revision=$1")
        .bind(catalogue_revision).fetch_one(&pool).await.unwrap();
    let audit_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action LIKE 'world.achievement_catalogue.%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema)
        .await
        .unwrap();

    assert_eq!(
        (import, imported, activate, active, audit_count),
        (StatusCode::FORBIDDEN, 0, StatusCode::FORBIDDEN, false, 0),
        "expired staff proof must roll back the catalogue and audit writes"
    );
}
