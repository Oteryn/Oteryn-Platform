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
    use tower::ServiceExt;
    app.oneshot(
        Request::get(uri)
            .header("host", "staff.test")
            .header("accept-language", "en")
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
    native_review_authorizes_only_current_pin(&pool, &identity, &fixture).await;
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
