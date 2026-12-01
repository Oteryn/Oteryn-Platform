#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::Request,
};
use oteryn_admin::rbac::{AccountState, AccountStateReader, AccountStateUnavailable, CheckContext};
use serde_json::json;
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use tower::ServiceExt;
use uuid::Uuid;

#[derive(Debug, Clone)]
struct Active;
impl AccountStateReader for Active {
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
struct Database {
    pool: PgPool,
    root: PgPool,
    schema: String,
    version: Uuid,
    catalog: Option<oteryn_world::catalog::CatalogStore>,
}
impl Database {
    async fn open() -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("Skipping PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let root = PgPool::connect(&url).await.unwrap();
        let version: String = sqlx::query_scalar("SHOW server_version_num")
            .fetch_one(&root)
            .await
            .unwrap();
        assert_eq!(version, "180006");
        let schema = format!("wiki_entities_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await
            .unwrap();
        let path = format!("SET search_path TO {schema}");
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .after_connect(move |c, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(path)).execute(c).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        oteryn_db::migrate(&pool).await.unwrap();
        let version = Uuid::now_v7();
        sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES($1,$2,'ready')")
            .bind(version)
            .bind("a".repeat(40))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE world_active_version SET version_id=$1")
            .bind(version)
            .execute(&pool)
            .await
            .unwrap();
        Some(Self {
            pool,
            root,
            schema,
            version,
            catalog: None,
        })
    }
    fn world(&self) -> WorldStore {
        WorldStore::new(self.pool.clone(), WorldOptions { enabled: true })
    }
    async fn entity(
        &self,
        kind: &str,
        key: &str,
        data: serde_json::Value,
        publishable: bool,
        allowed: bool,
    ) {
        sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES($1,$2,$3,$4,$5)").bind(self.version).bind(world_kind(kind)).bind(key).bind(data).bind(publishable).execute(&self.pool).await.unwrap();
        if allowed {
            self.world().allow(world_kind(kind), key).await.unwrap();
        }
    }
    fn app(&self, enabled: bool) -> Router {
        let mut state = EntityState::new(self.pool.clone(), enabled);
        state.catalog = self.catalog.clone();
        mount(crate::web::public_router(self.pool.clone()), state)
    }
    async fn get(&self, url: &str, enabled: bool) -> (StatusCode, String) {
        let mut request = Request::builder().uri(url).body(Body::empty()).unwrap();
        request.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
        ));
        let response = self.app(enabled).oneshot(request).await.unwrap();
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert!(response.headers().contains_key("content-security-policy"));
        let status = response.status();
        let body = String::from_utf8(
            to_bytes(response.into_body(), 1_000_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        (status, body)
    }
    async fn close(self) {
        self.pool.close().await;
        sqlx::query(AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.root)
        .await
        .unwrap();
        self.root.close().await;
    }
}
#[tokio::test]
async fn legacy_article_slug_reaches_the_site_fallback() -> Result<(), Box<dyn std::error::Error>> {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    for enabled in [false, true] {
        let app = mount(
            crate::web::public_router(pool.clone()),
            EntityState::new(pool.clone(), enabled),
        )
        .fallback(oteryn_web::redirects::redirect);
        let response = app
            .clone()
            .oneshot(
                Request::get("/wiki/getting-started-guide?page=2&secret=hidden")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(
            response.headers()[header::LOCATION],
            "/pl/wiki/articles/getting-started-guide?page=2"
        );
        for path in ["/wiki/bad%2Fslug", "/en/wiki/getting-started-guide"] {
            let response = app
                .clone()
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
    }
    Ok(())
}

#[tokio::test]
async fn entity_editorial_binding_and_markdown_share_a_snapshot()
-> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    db.entity("items", "first", json!({"name":"First"}), true, true)
        .await;
    let guide: Uuid = sqlx::query_scalar("INSERT INTO wiki_guides(id,entity_key,status,published_at) VALUES(uuidv7(),'items:first','published',now()) RETURNING id")
        .fetch_one(&db.pool).await?;
    sqlx::query("INSERT INTO wiki_revisions(id,guide_id,version,locale,title,slug,summary,markdown,editor,change_note)
                 VALUES(uuidv7(),$1,1,'en','Title','same-slug','','First editorial text',uuidv7(),''),
                       (uuidv7(),$1,2,'en','Title','same-slug','','Second editorial text',uuidv7(),'')")
        .bind(guide).execute(&db.pool).await?;
    // Pause the first editorial read inside its PostgreSQL statement snapshot.
    sqlx::raw_sql("ALTER TABLE wiki_revisions RENAME TO fixture_revisions;
        CREATE FUNCTION fixture_editorial_gate(value text) RETURNS text LANGUAGE plpgsql VOLATILE AS $$
        BEGIN
            PERFORM pg_advisory_xact_lock(hashtextextended(current_schema(),180));
            RETURN value;
        END $$;
        CREATE VIEW wiki_revisions AS
        SELECT guide_id, version, locale, title, summary,
               fixture_editorial_gate(slug) AS slug, fixture_editorial_gate(markdown) AS markdown
        FROM fixture_revisions;").execute(&db.pool).await?;
    let mut gate = db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended(current_schema(),180))")
        .execute(&mut *gate)
        .await?;
    let app = db.app(true);
    let mut request = Request::get("/en/wiki/items/first").body(Body::empty())?;
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:12345".parse::<std::net::SocketAddr>()?,
    ));
    let response = tokio::spawn(app.oneshot(request));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype='advisory' AND NOT granted AND $1=ANY(pg_blocking_pids(pid)))")
                .bind(blocker).fetch_one(&db.pool).await?;
            if waiting { return Ok::<_, sqlx::Error>(()); }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await??;
    sqlx::query("UPDATE wiki_guides SET entity_key='items:second',revision_version=2 WHERE id=$1")
        .bind(guide)
        .execute(&db.pool)
        .await?;
    gate.commit().await?;
    let response = response.await??;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(html.contains("First editorial text"));
    assert!(!html.contains("Second editorial text"));
    let (status, html) = db.get("/en/wiki/items/first", true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("editorial text"));
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_entity_editorial_publication_and_locales() {
    let Some(db) = Database::open().await else {
        return;
    };
    db.entity("quests", "oteryn:quest/test", json!({"definition":{"display_name":"Quest <test>","classification":"OTS_HYPOTHESIS_ONLY","health":20,"source_refs":{"private":"DO NOT PUBLISH"}}}), true,true).await;
    let actor = Uuid::now_v7();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(actor).execute(&db.pool).await.unwrap();
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    let repo = crate::repository::Repository::new(db.pool.clone(), Active);
    let translations = ["en", "pl"].map(|locale| domain::Translation {
        locale: locale.into(),
        title: "Description".into(),
        slug: "quest-description".into(),
        summary: "Summary".into(),
        markdown: "**Published prose**".into(),
    });
    let id = repo
        .create(context, &translations, Some("quests:oteryn:quest/test"), "")
        .await
        .unwrap();
    let url = "/pl/wiki/quests/oteryn%3Aquest%2Ftest";
    let (status, body) = db.get(url, true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("Published prose"));
    repo.transition(context, id, 1, domain::Action::Submit)
        .await
        .unwrap();
    repo.transition(context, id, 2, domain::Action::Publish)
        .await
        .unwrap();
    let (status, body) = db.get(url, true).await;
    assert_eq!(status, StatusCode::OK);
    for text in [
        "lang=\"pl\"",
        "Opis redakcyjny",
        "<strong>Published prose</strong>",
        "OTS_HYPOTHESIS_ONLY",
        &db.version.to_string(),
    ] {
        assert!(body.contains(text), "missing {text}");
    }
    assert!(!body.contains("Quest <test>"));
    assert!(!body.contains("DO NOT PUBLISH"));
    let (_, english) = db.get("/en/wiki/quests/oteryn%3Aquest%2Ftest", true).await;
    assert!(english.contains("Editorial description"));
    assert!(
        db.get("/en/wiki/search?q=Description", true)
            .await
            .1
            .contains("quest-description")
    );
    repo.transition(context, id, 3, domain::Action::Unpublish)
        .await
        .unwrap();
    assert!(!db.get(url, true).await.1.contains("Published prose"));
    db.close().await;
}
#[tokio::test]
async fn postgres_editorial_results_survive_cold_and_refused_catalogue_reads() {
    use oteryn_world::catalog::CatalogStore;
    use std::sync::{Arc, atomic::AtomicBool};

    let Some(mut db) = Database::open().await else {
        return;
    };
    db.entity(
        "items",
        "legacy",
        json!({"name":"Harbor legacy item"}),
        true,
        true,
    )
    .await;
    let actor = Uuid::now_v7();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(actor)
        .execute(&db.pool)
        .await
        .unwrap();
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    let repo = crate::repository::Repository::new(db.pool.clone(), Active);
    for state in ["published", "draft", "withdrawn"] {
        let translations = ["en", "pl"].map(|locale| domain::Translation {
            locale: locale.into(),
            title: format!("Harbor {state} guide"),
            slug: format!("harbor-{state}"),
            summary: "Harbor directions".into(),
            markdown: "Follow the coast to the harbor.".into(),
        });
        let id = repo.create(context, &translations, None, "").await.unwrap();
        if state != "draft" {
            repo.transition(context, id, 1, domain::Action::Submit)
                .await
                .unwrap();
            repo.transition(context, id, 2, domain::Action::Publish)
                .await
                .unwrap();
        }
        if state == "withdrawn" {
            repo.transition(context, id, 3, domain::Action::Unpublish)
                .await
                .unwrap();
        }
    }

    for (ready, lang) in [(false, "pl"), (true, "en")] {
        db.catalog = Some(
            CatalogStore::new(db.pool.clone(), None)
                .with_readiness(Arc::new(AtomicBool::new(ready))),
        );
        for path in ["wiki", "wiki/search?q=Harbor"] {
            let (status, body) = db.get(&format!("/{lang}/{path}"), true).await;
            assert_eq!(status, StatusCode::OK, "{path}, catalogue ready = {ready}");
            assert!(body.contains(&format!("/{lang}/wiki/articles/harbor-published")));
            assert!(body.contains(&t(lang, "unavailable")));
            assert!(!body.contains(&t(lang, "version")));
            assert!(!body.contains("id=\"kind\""));
            assert!(!body.contains(&format!("href=\"/{lang}/wiki/items\"")));
            for hidden in ["harbor-draft", "harbor-withdrawn", "Harbor legacy item"] {
                assert!(!body.contains(hidden), "exposed {hidden}");
            }
        }
        for path in [
            "wiki/items",
            "wiki/items/legacy",
            "wiki/search?kind=items&q=Harbor",
        ] {
            let (status, body) = db.get(&format!("/{lang}/{path}"), true).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
            assert!(!body.contains("harbor-published"));
        }
    }

    sqlx::query("DELETE FROM web_rate_limits WHERE limiter_name='wiki-search'")
        .execute(&db.pool)
        .await
        .unwrap();
    for _ in 0..30 {
        assert_eq!(db.get("/en/wiki", true).await.0, StatusCode::OK);
    }
    assert_eq!(
        db.get("/en/wiki/search?q=Harbor", true).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_refuses_hidden_inactive_missing_and_disabled() {
    let Some(db) = Database::open().await else {
        return;
    };
    db.entity(
        "items",
        "denied",
        json!({"name":"Hidden item"}),
        true,
        false,
    )
    .await;
    db.entity(
        "achievements",
        "secret",
        json!({"name":"Secret achievement"}),
        false,
        true,
    )
    .await;
    db.entity(
        "items",
        "visible",
        json!({"name":"Visible item"}),
        true,
        true,
    )
    .await;
    for url in [
        "/en/wiki/items/denied",
        "/en/wiki/achievements/secret",
        "/en/wiki/items/missing",
        "/fr/wiki/items/visible",
        "/en/wiki/unknown/visible",
    ] {
        assert_eq!(db.get(url, true).await.0, StatusCode::NOT_FOUND);
    }
    assert_eq!(
        db.get("/en/wiki/items/visible", false).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        db.get("/en/wiki/items", false).await.0,
        StatusCode::NOT_FOUND
    );
    let (_, body) = db.get("/en/wiki", true).await;
    assert!(body.contains("Visible item"));
    assert!(!body.contains("Hidden item"));
    assert!(!body.contains("Secret achievement"));
    db.world().deny("Item", "visible").await.unwrap();
    assert_eq!(
        db.get("/en/wiki/items/visible", true).await.0,
        StatusCode::NOT_FOUND
    );
    sqlx::query("UPDATE world_active_version SET version_id=NULL")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        db.get("/en/wiki/items", true).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        db.get("/en/wiki/items/visible", true).await.0,
        StatusCode::NOT_FOUND
    );
    db.close().await;
}
#[tokio::test]
async fn postgres_filters_search_pagination_and_invalid_input() {
    let Some(db) = Database::open().await else {
        return;
    };
    for n in 0..25 {
        db.entity(
            "items",
            &format!("item-{n:02}"),
            json!({"name":format!("Sword {n:02}"),"category":"weapon"}),
            true,
            true,
        )
        .await;
    }
    db.entity("quests","quest",json!({"definition":{"display_name":"Sword quest","classification":"SCOPED_EVIDENCE_ONLY"}}),true,true).await;
    let (status, body) = db.get("/en/wiki/items?category=weapon&q=Sword", true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Sword 23"));
    assert!(!body.contains("Sword 24"));
    assert!(body.contains("Next page"));
    let (_, body) = db
        .get("/en/wiki/items?category=weapon&q=Sword&page=2", true)
        .await;
    assert!(body.contains("Sword 24"));
    assert!(!body.contains("Next page"));
    assert!(
        !db.get("/en/wiki/items?category=food", true)
            .await
            .1
            .contains("Sword 00")
    );
    let (status, body) = db
        .get(
            "/en/wiki/search?q=quest&classification=SCOPED_EVIDENCE_ONLY",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Sword quest"));
    assert!(!body.contains("Sword 00"));
    for query in [
        "q=x",
        "page=0",
        "page=1001",
        "page=bad",
        "kind=unknown",
        "q[]=sword",
        "unknown=x",
        "category=%00",
    ] {
        assert_eq!(
            db.get(&format!("/en/wiki/search?{query}"), true).await.0,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{query}"
        );
    }
    assert_eq!(
        db.get("/en/wiki/items?kind=quests", true).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    db.close().await;
}
#[test]
fn projection_and_input_bounds() {
    let entity = Entity {
        version_id: Uuid::now_v7(),
        kind: "items".into(),
        key: "key".into(),
        data: json!({"definition":{"semantics":{"presentation":{"state":"KNOWN","value":{"name":{"state":"KNOWN","value":"Dry grass"}}}}}}),
    };
    assert_eq!(name(&entity, "en"), "Dry grass");
    let mut hidden = entity.clone();
    hidden.data["definition"]["semantics"]["presentation"]["state"] = json!("UNKNOWN");
    assert_eq!(name(&hidden, "en"), "key");
    assert_eq!(segment("oteryn:item/a+b"), "oteryn%3Aitem%2Fa%2Bb");
    for lang in ["pl", "en"] {
        for key in KINDS.into_iter().chain(["editorial", "unknown", "invalid"]) {
            assert!(!t(lang, key).is_empty());
        }
    }
    let mut filters = Filters {
        q: "x".repeat(81),
        ..Filters::default()
    };
    assert!(filters.validate().is_err());
}

#[tokio::test]
async fn postgres_ambiguous_editorial_binding_denies() {
    let Some(db) = Database::open().await else {
        return;
    };
    db.entity("items", "test", json!({"name":"Test item"}), true, true)
        .await;
    let actor = Uuid::now_v7();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(actor).execute(&db.pool).await.unwrap();
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    let repo = crate::repository::Repository::new(db.pool.clone(), Active);
    for n in 0..2 {
        let translations = ["en", "pl"].map(|locale| domain::Translation {
            locale: locale.into(),
            title: "Ambiguous description".into(),
            slug: format!("description-{n}"),
            summary: "Summary".into(),
            markdown: "Uncertain prose".into(),
        });
        let id = repo
            .create(context, &translations, Some("items:test"), "")
            .await
            .unwrap();
        repo.transition(context, id, 1, domain::Action::Submit)
            .await
            .unwrap();
        repo.transition(context, id, 2, domain::Action::Publish)
            .await
            .unwrap();
    }
    let (status, body) = db.get("/en/wiki/items/test", true).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!body.contains("Uncertain prose"));
    db.close().await;
}

#[tokio::test]
async fn entity_refusals_are_localized_documents_with_unchanged_status() {
    for lang in ["pl", "en"] {
        for status in [
            StatusCode::NOT_FOUND,
            StatusCode::UNPROCESSABLE_ENTITY,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let response = error(status, lang);
            assert_eq!(response.status(), status);
            assert!(
                response.headers()["content-type"]
                    .to_str()
                    .unwrap()
                    .starts_with("text/html")
            );
            let body = String::from_utf8(
                axum::body::to_bytes(response.into_body(), 100_000)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(body.starts_with("<!doctype html>"));
            assert!(body.contains(&format!("<html lang=\"{lang}\">")));
            assert!(body.contains("<title>Wiki · Oteryn</title>"));
            assert!(body.contains("<main"));
            let key = if status == StatusCode::NOT_FOUND {
                "missing"
            } else if status == StatusCode::UNPROCESSABLE_ENTITY {
                "invalid"
            } else {
                "unavailable"
            };
            assert!(body.contains(&t(lang, key)));
        }
    }
}

// Synthetic input only; publication below calls the production API unchanged.
#[tokio::test]
async fn postgres_native_export_cache_refuses_unknown_and_proves_synthetic_200() {
    use oteryn_world::catalog::{CatalogStore, Fence, Source};
    let Some(mut db) = Database::open().await else {
        return;
    };
    let source = |fixture: &catalog_fixture::Fixture| {
        Source::local(
            std::path::PathBuf::from("test-only.json"),
            Fence {
                source_revision: fixture.text("source_revision"),
                authority_epoch: fixture.text("authority_epoch"),
                ruleset_id: fixture.text("ruleset_id"),
                content_profile_id: fixture.text("content_profile_id"),
                snapshot_id: fixture.text("snapshot_id"),
            },
            fixture.sha256(),
        )
    };
    let candidate = |fixture: &catalog_fixture::Fixture| {
        oteryn_world::catalog::verify(&fixture.bytes, &fixture.sidecar, &source(fixture).fence)
            .unwrap()
    };
    // No configured source may fall back to the legacy pointer initialized by setup.
    db.catalog = Some(CatalogStore::new(db.pool.clone(), None));
    assert_eq!(
        db.get("/en/wiki", true).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let negative = catalog_fixture::negative();
    let unavailable = candidate(&negative);
    unavailable.persist_inactive(&db.pool).await.unwrap();
    unavailable.publish(&db.pool).await.unwrap();
    db.catalog = Some(CatalogStore::new(db.pool.clone(), Some(source(&negative))));
    for lang in ["pl", "en"] {
        for path in ["wiki", "wiki/search", "wiki/items"] {
            assert_eq!(
                db.get(&format!("/{lang}/{path}"), true).await.0,
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }
    let fixture = catalog_fixture::supported();
    let supported = candidate(&fixture);
    supported.persist_inactive(&db.pool).await.unwrap();
    // Intake never grants publication or independent visibility.
    db.catalog = Some(CatalogStore::new(db.pool.clone(), Some(source(&fixture))));
    assert_eq!(
        db.get("/en/wiki/items", true).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    supported.publish(&db.pool).await.unwrap();
    let version = db
        .catalog
        .as_ref()
        .unwrap()
        .active_version_id()
        .await
        .unwrap();
    supported.publish(&db.pool).await.unwrap();
    assert_eq!(
        db.catalog
            .as_ref()
            .unwrap()
            .active_version_id()
            .await
            .unwrap(),
        version
    );
    assert_ne!(version, Some(db.version));
    assert_eq!(
        db.world().active_version_id().await.unwrap(),
        Some(db.version)
    );
    let key = "oteryn:item.training_sword";
    let detail = format!("/en/wiki/items/{}", segment(key));
    assert_eq!(db.get(&detail, true).await.0, StatusCode::NOT_FOUND);
    assert!(
        !db.get("/en/wiki/items", true)
            .await
            .1
            .contains("Training Sword")
    );
    for lang in ["pl", "en"] {
        for path in ["npcs", "creatures", "areas"] {
            assert_eq!(
                db.get(&format!("/{lang}/wiki/{path}"), true).await.0,
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }
    db.world().allow("Item", key).await.unwrap();
    for lang in ["pl", "en"] {
        for path in [
            "wiki".to_owned(),
            "wiki/items".into(),
            "wiki/search?q=Training".into(),
            format!("wiki/items/{}", segment(key)),
        ] {
            let (status, body) = db.get(&format!("/{lang}/{path}"), true).await;
            assert_eq!(status, StatusCode::OK);
            assert!(body.contains("Training Sword"));
        }
    }
    // Even the same visible key in an unrelated Atlas publication cannot
    // establish a delivery link for the native entity.
    db.entity("items", key, json!({"name":"Legacy sword"}), true, false)
        .await;
    let mut state = EntityState::new(db.pool.clone(), true);
    state.catalog = db.catalog.clone();
    state.delivery = true;
    let app = mount(crate::web::public_router(db.pool.clone()), state);
    for legacy_version in [Some(db.version), None] {
        sqlx::query("UPDATE world_active_version SET version_id=$1")
            .bind(legacy_version)
            .execute(&db.pool)
            .await
            .unwrap();
        let response = app
            .clone()
            .oneshot(
                Request::get(&detail)
                    .extension(ConnectInfo(
                        "127.0.0.2:12345".parse::<std::net::SocketAddr>().unwrap(),
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let html = to_bytes(response.into_body(), 1_000_000).await.unwrap();
        let html = std::str::from_utf8(&html).unwrap();
        assert!(html.contains("Training Sword"));
        assert!(!html.contains("/atlas/delivery?"));
    }
    sqlx::query("UPDATE world_active_version SET version_id=$1")
        .bind(db.version)
        .execute(&db.pool)
        .await
        .unwrap();
    db.world().deny("Item", key).await.unwrap();
    assert_eq!(db.get(&detail, true).await.0, StatusCode::NOT_FOUND);
    assert!(
        !db.get("/en/wiki/search?q=Training", true)
            .await
            .1
            .contains("Training Sword")
    );
    // Exact independent source selection: neither wrong revision nor wrong hash can read it.
    let mut wrong = source(&fixture);
    wrong.expected_sha256 = "0".repeat(64);
    db.catalog = Some(CatalogStore::new(db.pool.clone(), Some(wrong)));
    assert_eq!(
        db.get("/en/wiki", true).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let mut wrong = source(&fixture);
    wrong.fence.source_revision = "b".repeat(40);
    db.catalog = Some(CatalogStore::new(db.pool.clone(), Some(wrong)));
    assert_eq!(
        db.get("/en/wiki", true).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    // Partial and unknown inventory cannot serve an apparently complete empty list.
    for completeness in ["partial", "unknown"] {
        let mut value = catalog_fixture::supported_source();
        value["completeness_manifest"][0]["state"] = completeness.into();
        let partial = catalog_fixture::emit(value);
        let c = candidate(&partial);
        c.persist_inactive(&db.pool).await.unwrap();
        c.publish(&db.pool).await.unwrap();
        db.catalog = Some(CatalogStore::new(db.pool.clone(), Some(source(&partial))));
        assert_eq!(
            db.get("/en/wiki/items", true).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    // A supported/complete carrier missing the UI's required name is not an empty 200.
    let mut nameless = catalog_fixture::supported_source();
    nameless["entities"][0]["data"] = json!({});
    let nameless = catalog_fixture::emit(nameless);
    let c = candidate(&nameless);
    c.persist_inactive(&db.pool).await.unwrap();
    c.publish(&db.pool).await.unwrap();
    db.catalog = Some(CatalogStore::new(db.pool.clone(), Some(source(&nameless))));
    assert_eq!(
        db.get("/en/wiki/items", true).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    // Every current wiki capability uses the same production publisher and admin gate.
    let categories = [
        ("achievement", "achievements", "Achievement"),
        ("creature", "creatures", "Creature"),
        ("creature_loot", "loot", "Loot"),
        ("item", "items", "Item"),
        ("npc", "npcs", "NPC"),
        ("quest", "quests", "Quest"),
        ("spell", "spells", "Spell"),
    ];
    let mut value = catalog_fixture::supported_source();
    value["capability_manifest"] = categories
        .iter()
        .map(|(c, _, _)| json!({"capability_id":c,"support":"supported"}))
        .collect();
    value["completeness_manifest"] = categories
        .iter()
        .map(|(c, _, _)| json!({"capability_id":c,"state":"complete"}))
        .collect();
    value["entities"]=categories.iter().map(|(c,_,_)|json!({"type":c,"content_key":format!("oteryn:{c}.synthetic"),"capability_id":c,"data":{"name":format!("Synthetic {c}"),"visibility":"public","classification":"synthetic"}})).collect();
    value["entities"]
        .as_array_mut()
        .unwrap()
        .retain(|e| e["capability_id"] != "creature_loot");
    value["relations"] = json!([{"type":"drop","relation_key":"oteryn:creature_loot.synthetic","capability_id":"creature_loot","source":"oteryn:creature.synthetic","target":"oteryn:item.synthetic","data":{"name":"Synthetic creature_loot","visibility":"public"}}]);
    let fixture = catalog_fixture::emit(value);
    let all = candidate(&fixture);
    all.persist_inactive(&db.pool).await.unwrap();
    all.publish(&db.pool).await.unwrap();
    let ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    db.catalog = Some(
        CatalogStore::new(db.pool.clone(), Some(source(&fixture))).with_readiness(ready.clone()),
    );
    assert_eq!(
        db.get("/en/wiki", true).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    ready.store(true, std::sync::atomic::Ordering::Release);
    for (cap, route, kind) in categories {
        sqlx::query("DELETE FROM web_rate_limits WHERE limiter_name='wiki-search'")
            .execute(&db.pool)
            .await
            .unwrap();
        let key = format!("oteryn:{cap}.synthetic");
        db.world().allow(kind, &key).await.unwrap();
        for lang in ["pl", "en"] {
            for path in [
                format!("wiki/{route}"),
                format!("wiki/{route}/{}", segment(&key)),
                format!("wiki/search?kind={route}&q=Synthetic"),
            ] {
                let (status, body) = db.get(&format!("/{lang}/{path}"), true).await;
                assert_eq!(status, StatusCode::OK, "{path}");
                assert!(body.contains(&format!("Synthetic {cap}")));
            }
        }
    }
    // Mixed coverage must not let complete NPCs mask a partial Item category.
    let mut mixed = fixture.value.clone();
    mixed.as_object_mut().unwrap().remove("snapshot_id");
    mixed.as_object_mut().unwrap().remove("payload_digest");
    mixed["completeness_manifest"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|c| c["capability_id"] == "item")
        .unwrap()["state"] = "partial".into();
    let mixed = catalog_fixture::emit(mixed);
    let mixed_candidate = candidate(&mixed);
    mixed_candidate.persist_inactive(&db.pool).await.unwrap();
    mixed_candidate.publish(&db.pool).await.unwrap();
    db.catalog = Some(CatalogStore::new(db.pool.clone(), Some(source(&mixed))));
    for path in [
        "wiki/items",
        "wiki/search?kind=items&q=Synthetic",
        "wiki/areas",
    ] {
        assert_eq!(
            db.get(&format!("/en/{path}"), true).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert_eq!(db.get("/en/wiki/npcs", true).await.0, StatusCode::OK);
    // A failed projection must retain the predecessor pointer and roll back all rows.
    let before = db
        .catalog
        .as_ref()
        .unwrap()
        .active_version_id()
        .await
        .unwrap();
    sqlx::raw_sql("CREATE FUNCTION refuse_catalog_projection() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'test projection refusal'; END; $$; CREATE TRIGGER refuse_catalog_projection BEFORE INSERT ON world_entities FOR EACH ROW EXECUTE FUNCTION refuse_catalog_projection();").execute(&db.pool).await.unwrap();
    assert!(all.publish(&db.pool).await.is_err());
    assert_eq!(
        db.catalog
            .as_ref()
            .unwrap()
            .active_version_id()
            .await
            .unwrap(),
        before
    );
    sqlx::raw_sql("DROP TRIGGER refuse_catalog_projection ON world_entities; DROP FUNCTION refuse_catalog_projection();").execute(&db.pool).await.unwrap();
    // Complete replacement removes old identities despite retained approvals.
    let mut empty = catalog_fixture::supported_source();
    empty["entities"] = json!([]);
    let fixture = catalog_fixture::emit(empty);
    let empty = candidate(&fixture);
    empty.persist_inactive(&db.pool).await.unwrap();
    empty.publish(&db.pool).await.unwrap();
    db.catalog = Some(CatalogStore::new(db.pool.clone(), Some(source(&fixture))));
    assert_eq!(db.get("/en/wiki/items", true).await.0, StatusCode::OK);
    assert_eq!(db.get(&detail, true).await.0, StatusCode::NOT_FOUND);
    db.close().await;
}

#[path = "../../../world/tests/support/catalog.rs"]
mod catalog_fixture;

async fn publish_category_fixture(
    db: &Database,
    creatures_complete: bool,
) -> (oteryn_world::catalog::Source, String) {
    use oteryn_world::catalog::{Fence, Source, verify};

    let mut value = catalog_fixture::supported_source();
    value["required_capabilities"] = json!(["npc"]);
    value["capability_manifest"] = json!([
        {"capability_id":"creature","support":"supported"},
        {"capability_id":"item","support":"supported"},
        {"capability_id":"npc","support":"supported"}
    ]);
    let creature_state = if creatures_complete {
        "complete"
    } else {
        "partial"
    };
    value["completeness_manifest"] = json!([
        {"capability_id":"creature","state":creature_state},
        {"capability_id":"item","state":"partial"},
        {"capability_id":"npc","state":"complete"}
    ]);
    value["entities"].as_array_mut().unwrap().push(json!({
        "type":"npc","content_key":"oteryn:npc.guide","capability_id":"npc",
        "data":{"name":"Harbor Guide","visibility":"public"}
    }));
    let fixture = catalog_fixture::emit(value);
    let snapshot = fixture.text("snapshot_id");
    let source = Source::local(
        "test-only.json".into(),
        Fence {
            source_revision: fixture.text("source_revision"),
            authority_epoch: fixture.text("authority_epoch"),
            ruleset_id: fixture.text("ruleset_id"),
            content_profile_id: fixture.text("content_profile_id"),
            snapshot_id: snapshot.clone(),
        },
        fixture.sha256(),
    );
    let candidate = verify(&fixture.bytes, &fixture.sidecar, &source.fence).unwrap();
    candidate.persist_inactive(&db.pool).await.unwrap();
    candidate.publish(&db.pool).await.unwrap();
    db.world().allow("NPC", "oteryn:npc.guide").await.unwrap();
    (source, snapshot)
}

#[tokio::test]
async fn postgres_wiki_category_links_follow_selected_capabilities() {
    let mut db = Database::open().await.expect("PostgreSQL required");
    let (source, _) = publish_category_fixture(&db, false).await;
    db.catalog = Some(oteryn_world::catalog::CatalogStore::new(
        db.pool.clone(),
        Some(source),
    ));
    for lang in ["pl", "en"] {
        let wiki = format!("/{lang}/wiki");
        for path in ["", "/npcs", "/search"] {
            let (status, html) = db.get(&format!("{wiki}{path}"), true).await;
            assert_eq!(status, StatusCode::OK);
            assert!(html.contains(&format!("href=\"{wiki}/npcs\"")));
            for kind in ["items", "areas", "creatures"] {
                assert!(
                    !html.contains(&format!("href=\"{wiki}/{kind}\"")),
                    "{path} links {kind}"
                );
            }
        }
        let (status, html) = db
            .get(&format!("{wiki}/npcs/oteryn%3Anpc.guide"), true)
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&format!("href=\"{wiki}/npcs\"")));
        for kind in ["items", "areas", "creatures"] {
            assert_eq!(
                db.get(&format!("{wiki}/{kind}"), true).await.0,
                StatusCode::SERVICE_UNAVAILABLE
            );
        }

        let (status, html) = db.get(&wiki, false).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains(&format!("href=\"{wiki}/npcs\"")));
        assert_eq!(
            db.get(&format!("{wiki}/npcs"), false).await.0,
            StatusCode::NOT_FOUND
        );
    }
    db.catalog = None;
    for lang in ["pl", "en"] {
        let (status, html) = db.get(&format!("/{lang}/wiki"), true).await;
        assert_eq!(status, StatusCode::OK);
        for kind in KINDS {
            assert!(html.contains(&format!("href=\"/{lang}/wiki/{kind}\"")));
        }
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_wiki_category_picker_follows_selected_capabilities() {
    let mut db = Database::open().await.expect("PostgreSQL required");
    let (source, _) = publish_category_fixture(&db, false).await;
    db.catalog = Some(oteryn_world::catalog::CatalogStore::new(
        db.pool.clone(),
        Some(source),
    ));
    for lang in ["pl", "en"] {
        let search = format!("/{lang}/wiki/search");
        for query in ["", "?q=Harbor", "?kind=npcs&q=Harbor"] {
            let (status, html) = db.get(&format!("{search}{query}"), true).await;
            assert_eq!(status, StatusCode::OK);
            assert!(html.contains(&format!(
                "<option value=\"npcs\"{}>",
                if query.contains("kind=npcs") {
                    " selected"
                } else {
                    ""
                }
            )));
            for kind in ["items", "areas", "creatures"] {
                assert!(!html.contains(&format!("<option value=\"{kind}\"")));
            }
            if !query.is_empty() {
                assert!(html.contains("Harbor Guide"));
            }
        }
        for (kind, expected) in [
            ("items", StatusCode::SERVICE_UNAVAILABLE),
            ("areas", StatusCode::SERVICE_UNAVAILABLE),
            ("typo", StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            assert_eq!(
                db.get(&format!("{search}?kind={kind}&q=Harbor"), true)
                    .await
                    .0,
                expected
            );
        }
        let (status, html) = db.get(&search, false).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains("<option value=\"npcs\""));
    }
    db.close().await;
}

fn bestiary_app(db: &Database, enabled: bool) -> Router {
    let mut entities = EntityState::new(db.pool.clone(), enabled);
    entities.catalog = db.catalog.clone();
    let mut registry = oteryn_ui::Registry::default();
    registry.login = true;
    crate::navigation::register(&mut registry);
    let shell = oteryn_web::chrome::Shell {
        registry,
        sessions: oteryn_web::session::SessionLayer::new(db.pool.clone()),
    };
    mount(
        oteryn_web::router(
            oteryn_web::AppState {
                db: db.pool.clone(),
            },
            "static",
        )
        .merge(crate::web::public_router(db.pool.clone())),
        entities.clone(),
    )
    .layer(axum::middleware::from_fn_with_state(
        (shell, entities),
        |State((mut shell, entities)): State<(oteryn_web::chrome::Shell, EntityState)>,
         request: axum::extract::Request,
         next| async move {
            crate::navigation::register_catalogue(&mut shell.registry, &entities).await;
            oteryn_web::chrome::middleware(State(shell), request, next).await
        },
    ))
}

async fn browse(app: &Router, url: &str) -> (StatusCode, String) {
    browse_as(app, url, None).await
}

async fn browse_as(app: &Router, url: &str, cookie: Option<&str>) -> (StatusCode, String) {
    let mut request = Request::get(url)
        .header(header::ACCEPT, "text/html")
        .extension(ConnectInfo(
            "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
        ));
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    let request = request.body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let html = String::from_utf8(
        to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    (status, html)
}

#[tokio::test]
async fn postgres_homepage_bestiary_follows_readiness_and_rollback() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let mut db = Database::open().await.expect("PostgreSQL required");
    let (_, partial) = publish_category_fixture(&db, false).await;
    let (source, complete) = publish_category_fixture(&db, true).await;
    let ready = Arc::new(AtomicBool::new(false));
    db.catalog = Some(
        oteryn_world::catalog::CatalogStore::new(db.pool.clone(), Some(source))
            .with_readiness(ready.clone()),
    );
    let app = bestiary_app(&db, true);
    for lang in ["pl", "en"] {
        let (status, html) = browse(&app, &format!("/{lang}/")).await;
        assert_eq!(status, StatusCode::OK);
        let feature = html
            .split_once("id=\"bestiariusz\"")
            .unwrap()
            .1
            .split_once("</section>")
            .unwrap()
            .0;
        assert!(!feature.contains(&format!("/{lang}/wiki/creatures")));
        assert!(feature.contains(&format!("href=\"/{lang}/wiki\"")));
    }
    ready.store(true, Ordering::Release);
    for lang in ["pl", "en"] {
        let (status, html) = browse(&app, &format!("/{lang}/")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&format!("href=\"/{lang}/wiki/creatures\"")));
        assert_eq!(
            browse(&app, &format!("/{lang}/wiki/creatures")).await.0,
            StatusCode::OK
        );

        let (status, html) = browse(&bestiary_app(&db, false), &format!("/{lang}/")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains(&format!("/{lang}/wiki/creatures")));
    }

    // Another connection changes the durable selection while the web router keeps
    // its original source pin. Exercise rollback, followed by restoration.
    for (snapshot, rollback) in [(&partial, true), (&complete, false)] {
        sqlx::query("UPDATE world_catalog_publication SET snapshot_id=$1, configured_snapshot_id=$2, rollback_selected=$3 WHERE singleton")
            .bind(snapshot).bind(&complete).bind(rollback).execute(&db.pool).await.unwrap();
        for lang in ["pl", "en"] {
            let target = format!("/{lang}/wiki/creatures");
            let (_, html) = browse(&app, &format!("/{lang}/")).await;
            assert_eq!(html.contains(&format!("href=\"{target}\"")), !rollback);
            let (status, html) = browse(&app, &format!("/{lang}/wiki")).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(html.contains(&format!("href=\"{target}\"")), !rollback);
            assert_eq!(html.contains("<option value=\"creatures\""), !rollback);
        }
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_shared_header_bestiary_follows_selected_capabilities() {
    let mut db = Database::open().await.expect("PostgreSQL required");
    use sha2::{Digest, Sha256};
    let token = "ab".repeat(32);
    let csrf = "cd".repeat(32);
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
        VALUES('wiki-header@staging.invalid','synthetic','en','active',now()) RETURNING id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(account).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO web_sessions (id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
        VALUES($1,$2,$3,'wiki test',now()+interval '1 hour',now()+interval '2 hours')")
        .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account).bind(&csrf)
        .execute(&db.pool).await.unwrap();
    let cookie = format!("{}={token}", oteryn_web::session::COOKIE_NAME);
    for complete in [false, true] {
        let (source, _) = publish_category_fixture(&db, complete).await;
        db.catalog = Some(oteryn_world::catalog::CatalogStore::new(
            db.pool.clone(),
            Some(source),
        ));
        let app = bestiary_app(&db, true);
        for lang in ["pl", "en"] {
            for viewer in [None, Some(cookie.as_str())] {
                let (status, html) = browse_as(
                    &app,
                    &format!("/{lang}/wiki/npcs/oteryn%3Anpc.guide"),
                    viewer,
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                let header = html
                    .split_once("id=\"portal-header\"")
                    .unwrap()
                    .1
                    .split_once("</header>")
                    .unwrap()
                    .0;
                assert_eq!(
                    header.contains(&format!("href=\"/{lang}/wiki/creatures\"")),
                    complete
                );
                assert_eq!(
                    header.contains(&format!("href=\"/{lang}/#bestiariusz\"")),
                    !complete
                );
                assert_eq!(
                    header.contains(&format!("value=\"{csrf}\"")),
                    viewer.is_some()
                );
            }
        }
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_wiki_category_controls_refuse_a_switch_during_editorial_read() {
    let mut db = Database::open().await.expect("PostgreSQL required");
    let (_, partial) = publish_category_fixture(&db, false).await;
    let (source, complete) = publish_category_fixture(&db, true).await;
    db.catalog = Some(oteryn_world::catalog::CatalogStore::new(
        db.pool.clone(),
        Some(source),
    ));

    let id: Uuid = sqlx::query_scalar("INSERT INTO wiki_guides(id,status,published_at) VALUES(uuidv7(),'published',now()) RETURNING id")
        .fetch_one(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO wiki_revisions(id,guide_id,version,locale,title,slug,summary,markdown,editor,change_note)
        VALUES(uuidv7(),$1,1,'en','Harbor guide','harbor-guide','Harbor','Harbor',uuidv7(),'')")
        .bind(id).execute(&db.pool).await.unwrap();

    let mut lock = db.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE wiki_revisions IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let app = db.app(true);
    let request = tokio::spawn(async move { browse(&app, "/en/wiki/search?q=Harbor").await });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks
                WHERE relation='wiki_revisions'::regclass AND NOT granted)",
            )
            .fetch_one(&db.pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    sqlx::query("UPDATE world_catalog_publication SET snapshot_id=$1, configured_snapshot_id=$2, rollback_selected=true WHERE singleton")
        .bind(partial).bind(complete).execute(&db.pool).await.unwrap();
    lock.rollback().await.unwrap();

    let (status, html) = request.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("/en/wiki/articles/harbor-guide"));
    assert!(!html.contains("id=\"kind\""));
    assert!(!html.contains("href=\"/en/wiki/creatures\""));

    let (status, html) = db.get("/en/wiki/search", true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<option value=\"npcs\">"));
    assert!(!html.contains("<option value=\"creatures\""));
    db.close().await;
}

#[tokio::test]
async fn entity_router_exact_twelve_guides_has_no_next_page() {
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await else {
        return;
    };
    for i in 0..12 {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO wiki_guides(id,status,published_at) VALUES($1,'published',now())")
            .bind(id)
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO wiki_revisions(id,guide_id,version,locale,title,slug,summary,markdown,editor,change_note) VALUES($1,$2,1,'en','Matching guide',$3,'Matching','Matching',$4,'')").bind(Uuid::now_v7()).bind(id).bind(format!("guide-{i}")).bind(Uuid::now_v7()).execute(&db.pool).await.unwrap();
    }
    for uri in ["/en/wiki", "/en/wiki/search?q=Matching"] {
        let (status, html) = db.get(uri, true).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !html.contains("name=\"page\" value=\"2\""),
            "{uri} advertises an empty page"
        );
        assert!(html.contains("guide-11"));
    }
    db.close().await;
    eprintln!(
        "entity_router_exact_twelve_guides_has_no_next_page: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn wiki_item_creature_map_actions_follow_delivery_selectors() {
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await else {
        return;
    };
    for (kind, key, encoded_key, selector) in [
        ("items", "oteryn:item.ore", "oteryn%3Aitem.ore", "item"),
        (
            "creatures",
            "test:key/with space",
            "test%3Akey%2Fwith%20space",
            "creature",
        ),
    ] {
        db.entity(kind, key, json!({"name":"Visible entity"}), true, true)
            .await;
        let mut state = EntityState::new(db.pool.clone(), true);
        state.delivery = true;
        let app = mount(crate::web::public_router(db.pool.clone()), state).merge(
            oteryn_atlas::delivery::router(
                db.pool.clone(),
                oteryn_atlas::delivery::Options { enabled: true },
                WorldOptions { enabled: true },
            ),
        );
        let uri = format!("/en/wiki/{kind}/{encoded_key}");
        let response = app
            .clone()
            .oneshot(
                Request::get(&uri)
                    .extension(ConnectInfo(
                        "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(
            to_bytes(response.into_body(), 1_000_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let link = format!(
            "/en/atlas/delivery?{selector}={encoded_key}&version={}",
            db.version
        );
        let escaped = link.replace('&', "&#38;");
        let label = if kind == "creatures" {
            "Look up creature loot"
        } else {
            "Find item sources"
        };
        assert!(html.contains(&format!(">{label}</a>")));
        assert!(
            html.contains(&format!("href=\"{escaped}\"")),
            "missing delivery action"
        );
        let response = app
            .oneshot(Request::get(link).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(
            to_bytes(response.into_body(), 1_000_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains(&format!("name=\"{selector}\"")));
        assert!(html.contains(&format!("value=\"{key}\"")));
        // Default-off state does not expose a map action.
        let (_, html) = db.get(&uri, true).await;
        assert!(!html.contains(&format!(">{label}</a>")));
    }
    db.close().await;
    eprintln!(
        "wiki_item_creature_map_actions_follow_delivery_selectors: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn canonical_atlas_markers_follow_wiki_through_merged_router() {
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await else {
        return;
    };
    db.entity("creatures", "rat", json!({"name":"Rat"}), true, true)
        .await;
    db.entity("npcs", "guide", json!({"name":"Guide"}), true, true)
        .await;
    sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES($1,'Spawn.Source','spawn',$2,true),($1,'npc-placements','placement',$3,true)")
        .bind(db.version)
        .bind(json!({"declaration":{"points":[{"cell":{"x":100,"y":200,"floor":7},"creature":"rat","respawn_ms":1000}]}}))
        .bind(json!({"declaration":{"npc":"guide","cell":{"x":100,"y":200,"floor":7}}}))
        .execute(&db.pool).await.unwrap();
    db.world().allow("Spawn.Source", "spawn").await.unwrap();
    db.world()
        .allow("npc-placements", "placement")
        .await
        .unwrap();
    let directory = std::env::temp_dir().join(format!("wiki_atlas_{}", Uuid::now_v7()));
    let version = "a".repeat(40);
    let floor = directory.join(&version).join("7");
    std::fs::create_dir_all(&floor).unwrap();
    std::fs::write(
        floor.join("manifest.json"),
        serde_json::to_vec(&json!({
            "format_version":1,"world_version":version,"floor":7,"tile_size":256,
            "bounds":{"min_x":100,"min_y":200,"max_x":356,"max_y":456},
            "levels":[{"z":0,"width":256,"height":256,"columns":1,"rows":1}],"tiles":[]
        }))
        .unwrap(),
    )
    .unwrap();
    let app = db
        .app(true)
        .merge(oteryn_atlas::spawns::router(db.pool.clone(), true, true))
        .merge(oteryn_atlas::web::router(oteryn_atlas::web::Viewer {
            enabled: true,
            directory: directory.clone(),
            world: db.world(),
        }));
    for (uri, marker) in [
        (
            format!(
                "/atlas/spawns?version={version}&floor=7&min_x=100&min_y=200&max_x=101&max_y=201"
            ),
            "rat",
        ),
        ("/en/atlas?x=100&y=200&z=7&zoom=0".into(), "guide"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(uri)
                    .extension(ConnectInfo(
                        "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(
            to_bytes(response.into_body(), 1_000_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            html.contains(marker),
            "missing canonical marker {marker}: {html}"
        );
    }
    for uri in ["/en/wiki/creatures/rat", "/en/wiki/npcs/guide"] {
        let response = app
            .clone()
            .oneshot(
                Request::get(uri)
                    .extension(ConnectInfo(
                        "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    std::fs::remove_dir_all(directory).unwrap();
    db.close().await;
    eprintln!(
        "canonical_atlas_markers_follow_wiki_through_merged_router: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn encoded_entity_kind_shares_page_budget() {
    let Some(db) = Database::open().await else {
        return;
    };
    db.entity("creatures", "x", json!({"name":"Creature"}), true, true)
        .await;
    let plain = "/en/wiki/creatures/x";
    for _ in 0..30 {
        assert_eq!(db.get(plain, true).await.0, StatusCode::OK);
    }
    for path in [plain, "/en/wiki/%63reatures/x"] {
        assert_eq!(db.get(path, true).await.0, StatusCode::TOO_MANY_REQUESTS);
    }
    db.close().await;
}
