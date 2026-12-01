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
    let response = app
        .oneshot(
            Request::builder()
                .uri("/admin/world")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
#[test]
fn translations_and_bad_names() {
    for lang in ["pl", "en"] {
        assert!(!text(lang, "title").is_empty());
    }
    assert!(crate::types::validate_label("\0", "name").is_err());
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
    get_localized(app, uri, "en").await
}

async fn get_localized(app: Router, uri: &str, lang: &str) -> Response {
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
    use tower::ServiceExt;
    app.oneshot(
        Request::post(path)
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", cookie)
            .header("x-csrf-token", csrf)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(body))
            .unwrap(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn postgres_staff_publication_visibility_names_diff_and_refusals() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    use axum::body::to_bytes;
    use oteryn_admin::rbac::AccountState;
    use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED PostgreSQL T14C test: PORTAL_TEST_DATABASE_URL is unset");
        return;
    };
    let root = PgPool::connect(&url).await.unwrap();
    let schema = format!("world_admin_{}", Uuid::now_v7().simple());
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
    let publish = format!("action=publish&version={two}");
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
            format!("action=publish&version={failed}")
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
    let visible = format!("action=visibility&version={two}&kind=test&key=entry&allowed=true");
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
            format!("action=visibility&version={two}&kind=test&key=hidden&allowed=true")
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
            format!("action=names&version={two}&kind=test&key=entry&pl=Test&en=Example")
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
            format!("action=names&version={two}&kind=test&key=entry&pl=&en=Example")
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
            "visibility&kind=Item&key=oteryn%3Aitem.training_sword&allowed=true",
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
    // An audit failure must roll back the pointer and visibility change.
    sqlx::query("CREATE FUNCTION fail_world_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'test audit failure'; END; $$").execute(&pool).await.unwrap();
    sqlx::query("CREATE TRIGGER fail_world_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION fail_world_audit()").execute(&pool).await.unwrap();
    assert_eq!(
        post(
            app(pool.clone(), identity.clone()),
            &cookie,
            csrf,
            format!("action=publish&version={one}")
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
            format!("action=publish&version={one}")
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
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await
        .unwrap();
    root.close().await;
}

#[tokio::test]
async fn postgres_native_review_authorizes_only_current_pin() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = NativeReviewDb::open().await else {
        return;
    };
    sqlx::query("CREATE FUNCTION fail_world_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'test audit failure'; END; $$").execute(&db.pool).await.unwrap();
    let fixture = catalog_fixture::supported();
    publish_fixture(&db.pool, &fixture).await.unwrap();
    native_review_authorizes_only_current_pin(&db.pool, &db.identity, &fixture).await;
    db.close().await;
}

struct NativeReviewDb {
    root: PgPool,
    pool: PgPool,
    schema: String,
    identity: Identity,
}

impl NativeReviewDb {
    async fn open() -> Option<Self> {
        Self::open_at(None).await
    }

    async fn open_at(version: Option<i64>) -> Option<Self> {
        use oteryn_admin::rbac::AccountState;
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED PostgreSQL native review test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let root = PgPool::connect(&url).await.unwrap();
        let schema = format!("world_review_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await
            .unwrap();
        let connection = root
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", &schema)]);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect_with(connection)
            .await
            .unwrap();
        match version {
            Some(version) => oteryn_db::MIGRATOR.run_to(version, &pool).await.unwrap(),
            None => oteryn_db::migrate(&pool).await.unwrap(),
        }

        let identity = Identity {
            account: Uuid::now_v7(),
            mfa: true,
            state: AccountState::Active,
        };
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(identity.account).execute(&pool).await.unwrap();
        Some(Self {
            root,
            pool,
            schema,
            identity,
        })
    }

    async fn close(self) {
        self.pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.root)
        .await
        .unwrap();
        self.root.close().await;
    }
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
    let request = |staff, version, proof, enabled| {
        post(
            rollback_app(staff, enabled),
            cookie,
            proof,
            format!(
                "action=rollback&version={version}&rollback_from={}&rollback_generation=0",
                b.fence.snapshot_id
            ),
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
        assert_eq!(request(actor, av, proof, enabled).await.status(), status);
        assert_eq!(active().await?, Some(bv));
    }
    sqlx::query("DELETE FROM role_permissions WHERE permission='game_catalog.snapshots.activate' AND role_id=(SELECT id FROM roles WHERE key='platform_admin')")
        .execute(pool).await?;
    assert_eq!(
        request(identity.clone(), av, csrf, true).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(active().await?, Some(bv));
    sqlx::query("INSERT INTO role_permissions(role_id, permission) SELECT id, 'game_catalog.snapshots.activate' FROM roles WHERE key='platform_admin'")
        .execute(pool).await?;
    for version in [incompatible, retired] {
        assert_eq!(
            request(identity.clone(), version, csrf, true)
                .await
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(active().await?, Some(bv));
    }

    sqlx::query("CREATE TRIGGER fail_world_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION fail_world_audit()")
        .execute(pool).await?;
    assert_eq!(
        request(identity.clone(), av, csrf, true).await.status(),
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
        request(identity.clone(), av, csrf, true).await.status(),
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
        reader.with_readiness(ready).active_version_id().await?,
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
    Ok(())
}

const AUTHORIZE_ROUTE: &str = "/admin/world/catalog/authorize";
const TRAINING_SWORD: &str = "oteryn:item.training_sword";

async fn html(response: Response) -> String {
    assert_eq!(response.status(), StatusCode::OK);
    String::from_utf8(
        axum::body::to_bytes(response.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

struct CatalogForm {
    cookie: String,
    csrf: String,
    body: String,
}

impl CatalogForm {
    async fn read(response: Response, action: &str) -> Self {
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let page = html(response).await;
        let form = page
            .split("<form")
            .filter_map(|part| part.split_once("</form>"))
            .map(|(form, _)| form)
            .find(|form| form.contains(action))
            .unwrap();
        let fields: Vec<_> = form
            .split("type=\"hidden\" name=\"")
            .skip(1)
            .map(|input| {
                let (name, input) = input.split_once("\" value=\"").unwrap();
                (name, input.split_once('"').unwrap().0)
            })
            .collect();
        let csrf = fields.iter().find(|(name, _)| *name == "_csrf").unwrap().1;
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish();
        Self {
            cookie,
            csrf: csrf.to_owned(),
            body,
        }
    }

    async fn submit(&self, app: Router, route: &str) -> StatusCode {
        post_to(app, route, &self.cookie, &self.csrf, self.body.clone())
            .await
            .status()
    }
}

impl NativeReviewDb {
    fn app(&self, source: &Source, enabled: bool) -> Router {
        native_app(&self.pool, &self.identity, source.clone(), enabled)
    }

    async fn review(&self, source: &Source, lang: &str) -> Response {
        get_localized(
            self.app(source, true),
            &format!("/admin/world?candidate={}", source.fence.snapshot_id),
            lang,
        )
        .await
    }

    async fn rollback_form(&self, source: &Source, version: Uuid) -> CatalogForm {
        CatalogForm::read(
            get(
                self.app(source, true),
                &format!("/admin/world?version={version}"),
            )
            .await,
            "name=\"action\" value=\"rollback\"",
        )
        .await
    }

    async fn worker(
        &self,
        source: &Source,
        enabled: bool,
    ) -> Result<Option<String>, catalog::Error> {
        // Start with a new pool and readiness gate, as serve does on restart.
        let pool = PgPool::connect_with(self.pool.connect_options().as_ref().clone())
            .await
            .unwrap();
        catalog::refresh_source_in_background(
            pool,
            source.clone(),
            enabled,
            catalog::RetryPolicy::new(1, 1, 1).unwrap(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    }

    async fn stage(&self, revision: char, name: &str) -> (Source, tempfile::NamedTempFile) {
        let mut data = catalog_fixture::supported_source();
        data["source_revision"] = revision.to_string().repeat(40).into();
        data["entities"][0]["data"]["name"] = name.into();
        let fixture = catalog_fixture::emit(data);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &fixture.bytes).unwrap();
        let mut source = fixture_source(&fixture);
        source.file = file.path().into();
        self.worker(&source, false).await.unwrap();
        (source, file)
    }

    async fn published_pair(&self) -> (Uuid, Source, Uuid) {
        let (_, av) = publish_fixture(&self.pool, &catalog_fixture::supported())
            .await
            .unwrap();
        let (b, _file) = self.stage('b', "Catalogue B").await;
        let form = CatalogForm::read(self.review(&b, "en").await, AUTHORIZE_ROUTE).await;
        assert_eq!(
            form.submit(self.app(&b, true), AUTHORIZE_ROUTE).await,
            StatusCode::SEE_OTHER
        );
        self.worker(&b, true).await.unwrap();
        let bv = CatalogStore::new(self.pool.clone(), Some(b.clone()))
            .active_version_id()
            .await
            .unwrap()
            .unwrap();
        (av, b, bv)
    }
}

#[tokio::test]
async fn postgres_native_publication_resumes_after_rollback() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = NativeReviewDb::open().await else {
        return;
    };
    let (av, b, _) = db.published_pair().await;
    let (c, file) = db.stage('c', "Catalogue C").await;
    let off_panel = html(get(db.app(&b, false), &format!("/admin/world?version={av}")).await).await;
    assert!(!off_panel.contains("name=\"action\" value=\"rollback\""));
    let rollback = db.rollback_form(&b, av).await;
    assert_eq!(
        rollback.submit(db.app(&b, true), "/admin/world").await,
        StatusCode::SEE_OTHER
    );
    let rolled_back = CatalogStore::new(db.pool.clone(), Some(b.clone()));
    assert_eq!(rolled_back.active_version_id().await.unwrap(), Some(av));
    for (lang, paused) in [
        ("en", "Authorize a new configured candidate"),
        ("pl", "zatwierdź nowego kandydata"),
    ] {
        let status = html(get_localized(db.app(&b, true), "/admin/world", lang).await).await;
        assert!(status.contains(paused));
    }

    let review_uri = format!("/admin/world?candidate={}", c.fence.snapshot_id);
    for lang in ["en", "pl"] {
        let off = html(get_localized(db.app(&c, false), &review_uri, lang).await).await;
        assert!(!off.contains(AUTHORIZE_ROUTE));
        let on = html(db.review(&c, lang).await).await;
        assert!(on.contains(&format!("<html lang=\"{lang}\">")));
        assert!(on.contains(AUTHORIZE_ROUTE));
    }
    let form = CatalogForm::read(db.review(&c, "pl").await, AUTHORIZE_ROUTE).await;
    assert_eq!(
        form.submit(db.app(&c, false), AUTHORIZE_ROUTE).await,
        StatusCode::NOT_FOUND
    );
    let viewer = Identity {
        account: Uuid::now_v7(),
        ..db.identity.clone()
    };
    sqlx::query("WITH viewer_role AS (INSERT INTO roles(key,built_in) VALUES('catalog_viewer',false) RETURNING id)
                 INSERT INTO role_permissions(role_id,permission)
                 SELECT id,unnest(ARRAY['admin.access','game_catalog.access','game_catalog.snapshots.view']) FROM viewer_role")
        .execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='catalog_viewer'")
        .bind(viewer.account).execute(&db.pool).await.unwrap();
    let viewer = native_app(&db.pool, &viewer, c.clone(), true);
    assert!(
        !html(get(viewer.clone(), &review_uri).await)
            .await
            .contains(AUTHORIZE_ROUTE)
    );
    assert_eq!(
        form.submit(viewer, AUTHORIZE_ROUTE).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_to(
            db.app(&c, true),
            AUTHORIZE_ROUTE,
            &form.cookie,
            "wrong",
            form.body.clone()
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        form.submit(db.app(&c, true), AUTHORIZE_ROUTE).await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        form.submit(db.app(&c, true), AUTHORIZE_ROUTE).await,
        StatusCode::SEE_OTHER
    );
    // Review is audited but leaves the rollback serving until a worker commits.
    assert_eq!(rolled_back.active_version_id().await.unwrap(), Some(av));
    assert!(db.worker(&c, false).await.is_ok());
    assert_eq!(rolled_back.active_version_id().await.unwrap(), Some(av));
    file.close().unwrap();
    sqlx::raw_sql(
        "CREATE FUNCTION fail_native_activation() RETURNS trigger LANGUAGE plpgsql AS $$
                   BEGIN RAISE EXCEPTION 'test activation audit failure'; END; $$;
                   CREATE TRIGGER fail_native_activation BEFORE INSERT ON audit_log
                   FOR EACH ROW WHEN (NEW.action='world.catalog.activated')
                   EXECUTE FUNCTION fail_native_activation()",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(db.worker(&c, true).await, Err(catalog::Error::Unavailable));
    assert_eq!(rolled_back.active_version_id().await.unwrap(), Some(av));
    sqlx::query("DROP TRIGGER fail_native_activation ON audit_log")
        .execute(&db.pool)
        .await
        .unwrap();
    let (left, right) = tokio::join!(db.worker(&c, true), db.worker(&c, true));
    for result in [left, right, db.worker(&c, true).await] {
        assert_eq!(result.unwrap(), Some(c.fence.snapshot_id.clone()));
    }
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE a.action='world.catalog.authorized'),
                count(*) FILTER (WHERE a.action='world.catalog.activated' AND r.id IS NOT NULL)
         FROM audit_log a LEFT JOIN audit_log r ON r.id::text=a.after->>'authorization_id'
             AND r.target=a.target AND r.actor=a.actor AND r.action='world.catalog.authorized'
         WHERE a.target=$1 AND a.actor=$2",
    )
    .bind(&c.fence.snapshot_id)
    .bind(db.identity.account)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(counts, (1, 1));
    let (active, configured, paused): (String, String, bool) = sqlx::query_as(
        "SELECT snapshot_id, configured_snapshot_id, rollback_selected FROM world_catalog_publication",
    ).fetch_one(&db.pool).await.unwrap();
    assert_eq!(
        (active, configured, paused),
        (
            c.fence.snapshot_id.clone(),
            c.fence.snapshot_id.clone(),
            false
        )
    );
    assert_eq!(rolled_back.active_version_id().await.unwrap(), None);
    let current = CatalogStore::new(db.pool.clone(), Some(c.clone()));
    let version = current.active_version_id().await.unwrap().unwrap();
    sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES('Item',$1,true) ON CONFLICT(kind,key) DO UPDATE SET allowed=true")
        .bind(TRAINING_SWORD).execute(&db.pool).await.unwrap();
    assert!(current.available("Item").await.unwrap());
    assert_eq!(
        current.list_by_kind("Item", None, 10).await.unwrap()[0].version_id,
        version
    );
    assert_eq!(
        current
            .get_entity("Item", TRAINING_SWORD)
            .await
            .unwrap()
            .unwrap()
            .data["name"],
        "Catalogue C"
    );
    let panel = html(get(db.app(&c, true), "/admin/world").await).await;
    assert!(panel.contains("Selected for publication"));
    assert!(panel.contains(&format!("<a href=\"{review_uri}\">")));
    assert!(panel.contains(&format!("href=\"/admin/world?version={version}\"")));
    assert!(!panel.contains("Automatic Wiki publication is paused"));
    db.close().await;
}

#[tokio::test]
async fn postgres_native_rollback_round_trip_fences_replayed_approval() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = NativeReviewDb::open().await else {
        return;
    };
    let (av, b, bv) = db.published_pair().await;
    let (c, _file) = db.stage('c', "Catalogue C").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut remote = c.clone();
    remote.file.clear();
    remote.url = Some(
        url::Url::parse(&format!(
            "http://{}/catalog",
            listener.local_addr().unwrap()
        ))
        .unwrap(),
    );
    let stale_worker = catalog::refresh_source_in_background(
        db.pool.clone(),
        remote,
        true,
        catalog::RetryPolicy::new(1, 1, 2).unwrap(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    // Wait for the worker to capture the original cut before the first approval.
    let (mut socket, _) =
        tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
    assert!(socket.read(&mut [0; 4096]).await.unwrap() > 0);
    let before = CatalogForm::read(db.review(&c, "en").await, AUTHORIZE_ROUTE).await;
    assert_eq!(
        before.submit(db.app(&c, true), AUTHORIZE_ROUTE).await,
        StatusCode::SEE_OTHER
    );
    let a = db.rollback_form(&b, av).await;
    assert_eq!(
        a.submit(db.app(&b, true), "/admin/world").await,
        StatusCode::SEE_OTHER
    );
    let restore = db.rollback_form(&b, bv).await;
    assert_eq!(
        restore.submit(db.app(&b, true), "/admin/world").await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        before.submit(db.app(&c, true), AUTHORIZE_ROUTE).await,
        StatusCode::CONFLICT
    );

    // A transport retry keeps the original cut. It can load the persisted bytes
    // using the old approval, but must lose under the publication lock.
    socket
        .write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    drop(socket);
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), stale_worker)
            .await
            .unwrap()
            .unwrap(),
        Err(catalog::Error::ProvenanceConflict)
    );

    // The old receipt cannot authorize a new worker after the round trip either.
    assert!(db.worker(&c, true).await.is_ok());
    let reader = CatalogStore::new(db.pool.clone(), Some(b.clone()));
    assert_eq!(reader.active_version_id().await.unwrap(), Some(bv));
    let fresh = CatalogForm::read(db.review(&c, "en").await, AUTHORIZE_ROUTE).await;
    assert_eq!(
        fresh.submit(db.app(&c, true), AUTHORIZE_ROUTE).await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        db.worker(&c, true).await.unwrap(),
        Some(c.fence.snapshot_id)
    );
    assert_eq!(reader.active_version_id().await.unwrap(), None);
    db.close().await;
}

#[tokio::test]
async fn postgres_native_stale_rollback_form_cannot_repeat_after_restore() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = NativeReviewDb::open().await else {
        return;
    };
    let (av, b, bv) = db.published_pair().await;
    let rollback = db.rollback_form(&b, av).await;
    assert_eq!(
        rollback.submit(db.app(&b, true), "/admin/world").await,
        StatusCode::SEE_OTHER
    );
    let restore = db.rollback_form(&b, bv).await;
    assert_eq!(
        restore.submit(db.app(&b, true), "/admin/world").await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        rollback.submit(db.app(&b, true), "/admin/world").await,
        StatusCode::CONFLICT
    );
    let reader = CatalogStore::new(db.pool.clone(), Some(b.clone()));
    assert_eq!(reader.active_version_id().await.unwrap(), Some(bv));
    let audit_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='world.rollback'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(audit_count, 2);
    db.close().await;
}

#[tokio::test]
async fn postgres_native_legacy_rollback_requires_fresh_review_after_upgrade() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = NativeReviewDb::open_at(Some(20261207200220)).await else {
        return;
    };
    let (a, _a_file) = db.stage('a', "Catalogue A").await;
    let (b, _b_file) = db.stage('b', "Catalogue B").await;
    let (c, file) = db.stage('c', "Catalogue C").await;

    // Build the rows a pre-upgrade install leaves when staff have rolled back.
    for source in [&a, &b] {
        sqlx::query(
            "WITH version AS (
             INSERT INTO world_versions(id,source_commit,status)
             VALUES (uuidv7(),$2,'ready') RETURNING id
         )
         INSERT INTO world_catalog_versions(snapshot_id,version_id,capabilities)
         SELECT $1,id,ARRAY['item'] FROM version",
        )
        .bind(&source.fence.snapshot_id)
        .bind(&source.fence.source_revision)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "UPDATE world_catalog_publication SET snapshot_id=$1, configured_snapshot_id=$2,
             authority_epoch=$3, rollback_selected=true WHERE singleton",
    )
    .bind(&a.fence.snapshot_id)
    .bind(&b.fence.snapshot_id)
    .bind(&b.fence.authority_epoch)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
         VALUES ($1,$2,$3,$4,$5,uuidv7())",
    )
    .bind(db.identity.account)
    .bind(review::AUTHORIZE)
    .bind(&c.fence.snapshot_id)
    .bind(json!({"active": a.fence.snapshot_id, "configured": b.fence.snapshot_id}))
    .bind(json!(review::Pin::from(&c)))
    .execute(&db.pool)
    .await
    .unwrap();

    oteryn_db::migrate(&db.pool).await.unwrap();
    assert!(db.worker(&c, true).await.is_ok());
    let old = CatalogStore::new(db.pool.clone(), Some(b));
    assert!(old.active_version_id().await.unwrap().is_some());
    let form = CatalogForm::read(db.review(&c, "en").await, AUTHORIZE_ROUTE).await;
    assert_eq!(
        form.submit(db.app(&c, true), AUTHORIZE_ROUTE).await,
        StatusCode::SEE_OTHER
    );
    file.close().unwrap();
    assert_eq!(
        db.worker(&c, true).await.unwrap(),
        Some(c.fence.snapshot_id)
    );
    assert!(old.active_version_id().await.unwrap().is_none());
    db.close().await;
}
