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
        Self::get_from(&self.app(enabled), url).await
    }
    async fn get_from(app: &Router, url: &str) -> (StatusCode, String) {
        let mut request = Request::builder().uri(url).body(Body::empty()).unwrap();
        request.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
        ));
        let response = app.clone().oneshot(request).await.unwrap();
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
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema)
            .await
            .unwrap();
        self.root.close().await;
    }
}
#[tokio::test]
async fn legacy_article_rejects_invalid_and_localized_aliases()
-> Result<(), Box<dyn std::error::Error>> {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    for enabled in [false, true] {
        let app = mount(
            crate::web::public_router(pool.clone()),
            EntityState::new(pool.clone(), enabled),
        )
        .fallback(oteryn_web::redirects::redirect);
        for path in ["/wiki/bad%2Fslug", "/en/wiki/getting-started-guide"] {
            let response = app
                .clone()
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert!(!response.headers().contains_key(header::LOCATION));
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
    repo.transition_with_reason(context, id, 1, domain::Action::Submit, "Review wiki change")
        .await
        .unwrap();
    repo.transition_with_reason(
        context,
        id,
        2,
        domain::Action::Publish,
        "Review wiki change",
    )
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
    repo.transition_with_reason(
        context,
        id,
        3,
        domain::Action::Unpublish,
        "Review wiki change",
    )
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
            repo.transition_with_reason(
                context,
                id,
                1,
                domain::Action::Submit,
                "Review wiki change",
            )
            .await
            .unwrap();
            repo.transition_with_reason(
                context,
                id,
                2,
                domain::Action::Publish,
                "Review wiki change",
            )
            .await
            .unwrap();
        }
        if state == "withdrawn" {
            repo.transition_with_reason(
                context,
                id,
                3,
                domain::Action::Unpublish,
                "Review wiki change",
            )
            .await
            .unwrap();
        }
    }

    for facet in ["kind=items", "category=tools", "classification=crafting"] {
        let (status, html) = db
            .get(&format!("/en/wiki/search?q=Harbor&{facet}"), true)
            .await;
        assert_eq!(status, StatusCode::OK, "{facet}");
        assert!(!html.contains("harbor-published"), "{facet}");
    }

    let key = "item:craft:harbor";
    db.entity(
        "items",
        key,
        json!({"definition":{"name":"Hammer","category":"tools","classification":"crafting"}}),
        true,
        true,
    )
    .await;
    let bound = ["en", "pl"].map(|locale| domain::Translation {
        locale: locale.into(),
        title: "Harbor crafting".into(),
        slug: "harbor-crafting".into(),
        summary: "Harbor workshop".into(),
        markdown: "Harbor guide to a hammer.".into(),
    });
    let id = repo
        .create(context, &bound, Some(&format!("items:{key}")), "")
        .await
        .unwrap();
    repo.transition_with_reason(context, id, 1, domain::Action::Submit, "Review wiki change")
        .await
        .unwrap();
    repo.transition_with_reason(
        context,
        id,
        2,
        domain::Action::Publish,
        "Review wiki change",
    )
    .await
    .unwrap();
    for (facets, matches) in [
        ("kind=items&category=tools&classification=crafting", true),
        ("kind=creatures&category=tools", false),
        ("category=weapons", false),
        ("classification=combat", false),
    ] {
        let (status, html) = db
            .get(&format!("/en/wiki/search?q=Harbor&{facets}"), true)
            .await;
        assert_eq!(status, StatusCode::OK, "{facets}");
        assert_eq!(html.contains("harbor-crafting"), matches, "{facets}");
        assert!(!html.contains("harbor-published"), "{facets}");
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
            for hidden in ["harbor-draft", "harbor-withdrawn", "Harbor legacy item"] {
                assert!(!body.contains(hidden), "exposed {hidden}");
            }
        }
        for path in [
            "wiki/items",
            "wiki/items/legacy",
            "wiki/search?kind=items&q=Harbor",
            "wiki/search?category=tools&q=Harbor",
            "wiki/search?classification=crafting&q=Harbor",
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
    oteryn_db::test_support::wait_for_rate_window(
        &db.pool,
        oteryn_web::ratelimit::NamedPolicy::WikiSearch.window_seconds(),
        45,
    )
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
    assert!(body.contains(r##"class="op-skip" href="#main""##));
    assert!(body.contains(r#"<nav class="op-card" aria-label="World wiki""#));
    assert!(!body.contains("<header"));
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
            StatusCode::BAD_REQUEST,
            "{query}"
        );
    }
    assert_eq!(
        db.get("/en/wiki/items?kind=quests", true).await.0,
        StatusCode::BAD_REQUEST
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
async fn postgres_entity_language_and_search_switch_preserve_browser_context() {
    use oteryn_web::chrome::{AlternateUrl, Shell, middleware};

    let Some(db) = Database::open().await else {
        return;
    };
    db.entity(
        "creatures",
        "dragon",
        json!({"names":{"pl":"Smok","en":"Dragon"},"category":"boss","classification":"reptile"}),
        true,
        true,
    )
    .await;
    let app = db.app(true).layer(axum::middleware::from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: oteryn_web::session::SessionLayer::new(db.pool.clone()),
        },
        middleware,
    ));
    let request = |path: &str| {
        Request::get(path)
            .header(header::COOKIE, "portal_language=en")
            .header(header::ACCEPT_LANGUAGE, "pl")
            .extension(ConnectInfo(
                "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(Body::empty())
            .unwrap()
    };
    for path in [
        "/wiki",
        "/wiki/creatures",
        "/wiki/creatures/dragon",
        "/wiki/search?q=dragon",
    ] {
        let response = app.clone().oneshot(request(path)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert!(
            response.headers()[header::VARY]
                .to_str()
                .unwrap()
                .contains("Cookie")
        );
        assert_eq!(response.headers()[header::CONTENT_LANGUAGE], "en");
        let body = to_bytes(response.into_body(), 1_000_000).await.unwrap();
        assert!(
            std::str::from_utf8(&body)
                .unwrap()
                .contains(r#"<html lang="en""#)
        );
    }
    let query = "q=dragon&kind=creatures&category=boss&classification=reptile&page=1";
    let response = app
        .clone()
        .oneshot(request(&format!("/en/wiki/search?{query}")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let alternate = format!("/pl/wiki/search?{query}");
    assert_eq!(
        response.extensions().get::<AlternateUrl>().unwrap().0,
        alternate
    );
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    let html = std::str::from_utf8(&bytes)
        .unwrap()
        .replace("&#38;", "&")
        .replace("&amp;", "&");
    assert!(html.contains(&format!(
        r#"class="op-button op-button--secondary" href="{alternate}" lang="pl" hreflang="pl""#
    )));
    assert!(html.contains(&format!(
        r#"href="{alternate}" lang="pl" hreflang="pl" aria-label="Polski""#
    )));
    let translated = app.clone().oneshot(request(&alternate)).await.unwrap();
    assert_eq!(translated.status(), StatusCode::OK);
    assert_eq!(translated.headers()[header::CONTENT_LANGUAGE], "pl");
    let bytes = to_bytes(translated.into_body(), 1_000_000).await.unwrap();
    let html = std::str::from_utf8(&bytes).unwrap();
    assert!(html.contains(r#"<html lang="pl""#));
    assert!(html.contains("Smok"));
    let invalid = app
        .oneshot(request("/en/wiki/search?q=dragon&kind=unknown"))
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert!(invalid.extensions().get::<AlternateUrl>().is_none());
    db.close().await;
}

#[tokio::test]
async fn postgres_wiki_language_switches_keep_kind_and_guide_filters() {
    use oteryn_web::chrome::{AlternateUrl, Shell, middleware};

    let Some(db) = Database::open().await else {
        return;
    };
    db.entity(
        "items",
        "rune",
        json!({"name":"Rune & stone","category":"magic & gems","classification":"rare"}),
        true,
        true,
    )
    .await;
    let request = |path: &str| {
        Request::get(path)
            .extension(ConnectInfo(
                "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(Body::empty())
            .unwrap()
    };
    let entity_query = "q=Rune+%26&category=magic+%26+gems&classification=rare&page=1";
    let guide_query = "q=Rune&page=2";
    for (enabled, route, query) in [
        (true, "/wiki/items", entity_query),
        (true, "/wiki", entity_query),
        (false, "/wiki", guide_query),
        (false, "/wiki/search", guide_query),
    ] {
        let app = db.app(enabled).layer(axum::middleware::from_fn_with_state(
            Shell {
                registry: oteryn_ui::Registry::default(),
                sessions: oteryn_web::session::SessionLayer::new(db.pool.clone()),
            },
            middleware,
        ));
        for (lang, other, label) in [("en", "pl", "Polski"), ("pl", "en", "English")] {
            let path = format!("/{lang}{route}?{query}");
            let response = app.clone().oneshot(request(&path)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let alternate = format!("/{other}{route}?{query}");
            assert_eq!(
                response.extensions().get::<AlternateUrl>().unwrap().0,
                alternate,
                "{path}"
            );
            let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
            let html = std::str::from_utf8(&bytes)
                .unwrap()
                .replace("&#38;", "&")
                .replace("&amp;", "&");
            assert!(
                html.contains(&format!(
                    r#"href="{alternate}" lang="{other}" hreflang="{other}">{label}</a>"#
                )) || html.contains(&format!(
                    r#"href="{alternate}" lang="{other}" hreflang="{other}" aria-label="{label}""#
                )),
                "{path}"
            );
        }
    }
    db.close().await;
}

async fn ambiguous_editorial_binding() -> Option<Database> {
    let db = Database::open().await?;
    db.entity(
        "items",
        "test",
        json!({"names":{"en":"Test item","pl":"Przedmiot testowy"},"weight":47}),
        true,
        true,
    )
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
    let another_actor = Uuid::now_v7();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(another_actor).execute(&db.pool).await.unwrap();
    let second = CheckContext {
        account: another_actor,
        ..context
    };
    let mut ids = Vec::new();
    for n in 0..2 {
        let translations = ["en", "pl"].map(|locale| domain::Translation {
            locale: locale.into(),
            title: "Ambiguous description".into(),
            slug: format!("description-{n}"),
            summary: "Summary".into(),
            markdown: format!("Uncertain prose {n} in {locale}"),
        });
        let id = repo
            .create(context, &translations, Some("items:test"), "")
            .await
            .unwrap();
        repo.transition_with_reason(context, id, 1, domain::Action::Submit, "Review wiki change")
            .await
            .unwrap();
        ids.push(id);
    }
    let (left, right) = tokio::join!(
        repo.transition_with_reason(
            context,
            ids[0],
            2,
            domain::Action::Publish,
            "Review wiki change"
        ),
        repo.transition_with_reason(
            second,
            ids[1],
            2,
            domain::Action::Publish,
            "Review wiki change"
        ),
    );
    let winner = match (left, right) {
        (Ok(()), Err(domain::Error::BindingConflict)) => 0,
        (Err(domain::Error::BindingConflict), Ok(())) => 1,
        other => panic!("expected one publication and one conflict, got {other:?}"),
    };
    let loser = ids[1 - winner];
    let (guide, _) = repo.get(context, loser).await.unwrap();
    assert_eq!((guide.status.as_str(), guide.version), ("in_review", 2));
    for lang in ["en", "pl"] {
        let (status, body) = db.get(&format!("/{lang}/wiki/items/test"), true).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(&format!("Uncertain prose {winner} in {lang}")));
    }

    // Model a second binding published before the conflict check existed.
    sqlx::query("UPDATE wiki_guides SET status='published',published_at=now() WHERE id=$1")
        .bind(loser)
        .execute(&db.pool)
        .await
        .unwrap();
    Some(db)
}

#[tokio::test]
async fn postgres_ambiguous_editorial_binding_denies() {
    let Some(db) = ambiguous_editorial_binding().await else {
        return;
    };
    for lang in ["en", "pl"] {
        let pinned = format!("/{lang}/wiki/items/test?version={}", db.version);
        let (status, body) = db.get(&pinned, true).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{pinned}");
        assert!(!body.contains("Uncertain prose"));
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_ambiguous_editorial_binding_preserves_entity_facts() {
    let Some(db) = ambiguous_editorial_binding().await else {
        return;
    };
    for (lang, title) in [("en", "Test item"), ("pl", "Przedmiot testowy")] {
        let path = format!("/{lang}/wiki/items/test");
        let (status, body) = db.get(&path, true).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(body.contains(&format!("<h1>{title}</h1>")));
        assert!(body.contains(&format!("<dt>{}</dt><dd>47</dd>", t(lang, "weight"))));
        assert!(body.contains(&db.version.to_string()));
        assert!(body.contains(&t(lang, "no-editorial")));
        assert!(!body.contains("Uncertain prose"));

        for listing in ["", "/items", "/search?kind=items"] {
            let (status, body) = db.get(&format!("/{lang}/wiki{listing}"), true).await;
            assert_eq!(status, StatusCode::OK);
            assert!(body.contains(&format!("href=\"{path}\"")));
        }
        let (status, body) = db.get(&path, false).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!body.contains(title));
        for listing in ["", "/search?q=description"] {
            let (status, body) = db.get(&format!("/{lang}/wiki{listing}"), false).await;
            assert_eq!(status, StatusCode::OK);
            assert!(!body.contains(&format!("href=\"{path}\"")));
            assert!(!body.contains(&format!("href=\"/{lang}/wiki/items\"")));
            assert!(body.contains("description-0") && body.contains("description-1"));
        }
        assert_eq!(
            db.get(&format!("/{lang}/wiki/items"), false).await.0,
            StatusCode::NOT_FOUND
        );
        for n in 0..2 {
            let (status, body) = db
                .get(&format!("/{lang}/wiki/articles/description-{n}"), false)
                .await;
            assert_eq!(status, StatusCode::OK);
            assert!(body.contains(&format!("Uncertain prose {n} in {lang}")));
        }
        let (status, body) = db.get(&format!("/{lang}/wiki/items/bad%2Fkey"), true).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!body.contains("Uncertain prose"));
    }
    db.world().deny(world_kind("items"), "test").await.unwrap();
    for lang in ["en", "pl"] {
        let (status, body) = db.get(&format!("/{lang}/wiki/items/test"), true).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!body.contains("Uncertain prose"));
    }
    db.close().await;
}

#[tokio::test]
async fn entity_refusals_are_localized_documents_with_unchanged_status() {
    for lang in ["pl", "en"] {
        for status in [
            StatusCode::NOT_FOUND,
            StatusCode::BAD_REQUEST,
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
            assert!(body.contains(r#"<nav class="op-card" aria-label="Oteryn Wiki""#));
            assert!(!body.contains("<header"));
            assert!(body.contains("<main"));
            let key = if status == StatusCode::NOT_FOUND {
                "missing"
            } else if status == StatusCode::BAD_REQUEST {
                "invalid"
            } else {
                "unavailable"
            };
            assert!(body.contains(&t(lang, key)));
        }
    }
}

// Synthetic input only; publication below calls the production API unchanged.
fn fixture_source(fixture: &catalog_fixture::Fixture) -> oteryn_world::catalog::Source {
    use oteryn_world::catalog::{Fence, Source};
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
}

#[tokio::test]
async fn postgres_native_export_cache_refuses_unknown_and_proves_synthetic_200() {
    use oteryn_world::catalog::CatalogStore;
    let Some(mut db) = Database::open().await else {
        return;
    };
    let source = fixture_source;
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
    for lang in ["pl", "en"] {
        let (status, html) = db.get(&format!("/{lang}/wiki/search?q=Dragon"), true).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&t(lang, "partial")));
        assert!(html.contains(&t(lang, "partial-empty")));
        assert!(!html.contains(&t(lang, "empty")));
        assert!(html.contains(&format!("href=\"/{lang}/wiki/items\"")));
        for missing in ["areas", "creatures"] {
            assert!(!html.contains(&format!("href=\"/{lang}/wiki/{missing}\"")));
            assert!(!html.contains(&format!("value=\"{missing}\"")));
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
    let mut atlas_state = EntityState::new(db.pool.clone(), true);
    atlas_state.delivery = true;
    let atlas_app = mount(crate::web::public_router(db.pool.clone()), atlas_state);
    let link = oteryn_atlas::delivery::wiki_map_link("en", "items", key).unwrap();
    let (_, native) = Database::get_from(&app, &detail).await;
    assert!(!native.contains("/atlas/delivery?"));
    let (status, atlas) = Database::get_from(&atlas_app, &detail).await;
    assert_eq!(status, StatusCode::OK);
    assert!(atlas.contains(&format!(r#"href="{link}&#38;version={}""#, db.version)));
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

/// Platform-owned public-view vector with one spell of each carrier.
fn spell_snapshot(spells: bool) -> catalog_fixture::Fixture {
    let capabilities = [
        "achievement",
        "creature",
        "creature_loot",
        "item",
        "npc",
        "npc_shop",
        "quest",
        "spell",
    ];
    let mut value = catalog_fixture::supported_source();
    value["authority_epoch"] = "preproduction-unallocated".into();
    value["content_profile_id"] = "oteryn:profile.public-content-view-v1".into();
    value["required_capabilities"] = json!([]);
    let used = |c: &str| c == "item" || (spells && c == "spell");
    value["capability_manifest"] = capabilities
        .iter()
        .map(|c| json!({"capability_id":c,"support":if used(c) {"supported"} else {"unsupported"}}))
        .collect();
    value["completeness_manifest"] = capabilities
        .iter()
        .map(|c| json!({"capability_id":c,"state":if used(c) {"complete"} else {"unknown"}}))
        .collect();
    let mut entities = vec![
        json!({"type":"item","capability_id":"item","content_key":"oteryn:item.vector",
        "data":{"payload_revision":1,"definition_revision":"definition-r1",
            "materializable":false,"stack_class":"Unknown","name":"Vector item"}}),
    ];
    if spells {
        entities.push(json!({"type":"spell","capability_id":"spell",
            "content_key":"oteryn:spell.light_healing",
            "data":{"payload_revision":1,"definition_revision":"definition-r1",
                "name":"Light Healing","carrier":"instant","words":"exura",
                "vocations":["druid","paladin"],"level":8,"mana":20,"soul":0,
                "cooldown_ms":1000,"premium":false,"wheel_unlock":true,
                "groups":[{"group":"healing","cooldown_ms":1000}]}}));
        entities.push(json!({"type":"spell","capability_id":"spell",
            "content_key":"oteryn:spell.rune.sudden_death",
            "data":{"payload_revision":1,"definition_revision":"definition-r1",
                "name":"Sudden Death","carrier":"rune","magic_level":15,
                "vocations":["sorcerer"],"level":45,"soul":5,"cooldown_ms":2000,
                "premium":true,"wheel_unlock":false,
                "groups":[{"group":"attack","cooldown_ms":2000}]}}));
    }
    value["entities"] = entities.into();
    catalog_fixture::emit(value)
}

#[tokio::test]
async fn published_spells_show_on_list_and_detail_only_when_allowed() {
    use oteryn_world::catalog::CatalogStore;
    let Some(mut db) = Database::open().await else {
        return;
    };
    let candidate = |fixture: &catalog_fixture::Fixture| {
        oteryn_world::catalog::verify(
            &fixture.bytes,
            &fixture.sidecar,
            &fixture_source(fixture).fence,
        )
        .unwrap()
    };
    let without = spell_snapshot(false);
    let first = candidate(&without);
    first.persist_inactive(&db.pool).await.unwrap();
    first.publish(&db.pool).await.unwrap();
    db.catalog = Some(CatalogStore::new(
        db.pool.clone(),
        Some(fixture_source(&without)),
    ));
    for lang in ["pl", "en"] {
        assert_eq!(
            db.get(&format!("/{lang}/wiki/spells"), true).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    let with = spell_snapshot(true);
    let next = candidate(&with);
    next.persist_inactive(&db.pool).await.unwrap();
    next.publish(&db.pool).await.unwrap();
    db.catalog = Some(CatalogStore::new(
        db.pool.clone(),
        Some(fixture_source(&with)),
    ));
    let instant = "oteryn:spell.light_healing";
    let rune = "oteryn:spell.rune.sudden_death";
    for lang in ["pl", "en"] {
        let (status, list) = db.get(&format!("/{lang}/wiki/spells"), true).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!list.contains("Light Healing") && !list.contains("Sudden Death"));
        let detail = format!("/{lang}/wiki/spells/{}", segment(instant));
        assert_eq!(db.get(&detail, true).await.0, StatusCode::NOT_FOUND);
    }
    for key in [instant, rune] {
        db.world().allow("Spell", key).await.unwrap();
    }
    for lang in ["pl", "en"] {
        let (status, list) = db.get(&format!("/{lang}/wiki/spells"), true).await;
        assert_eq!(status, StatusCode::OK);
        assert!(list.contains("Light Healing") && list.contains("Sudden Death"));
        let row = |label: &str, value: &str| {
            let label = t(lang, label);
            assert!(!label.is_empty());
            format!("<dt>{label}</dt><dd>{value}</dd>")
        };
        let (carrier_instant, carrier_rune) = (t(lang, "carrier-instant"), t(lang, "carrier-rune"));
        let (yes, no) = (t(lang, "yes"), t(lang, "no"));
        assert!(!carrier_instant.is_empty() && !carrier_rune.is_empty());
        assert!(!yes.is_empty() && !no.is_empty());
        for (key, rows, absent) in [
            (
                instant,
                vec![
                    row("carrier", &carrier_instant),
                    row("words", "exura"),
                    row("vocations", "druid, paladin"),
                    row("level", "8"),
                    row("mana", "20"),
                    row("soul", "0"),
                    row("cooldown_ms", "1000"),
                    row("premium", &no),
                    row("wheel_unlock", &yes),
                    row("groups", "healing (1000 ms)"),
                ],
                vec!["magic_level"],
            ),
            (
                rune,
                vec![
                    row("carrier", &carrier_rune),
                    row("magic_level", "15"),
                    row("soul", "5"),
                    row("premium", &yes),
                ],
                vec!["words", "mana"],
            ),
        ] {
            let (status, html) = db
                .get(&format!("/{lang}/wiki/spells/{}", segment(key)), true)
                .await;
            assert_eq!(status, StatusCode::OK);
            for expected in rows {
                assert!(html.contains(&expected), "{lang} {key} {expected}");
            }
            for label in absent {
                assert!(!html.contains(&format!("<dt>{}</dt>", t(lang, label))));
            }
        }
    }
    db.world().deny("Spell", rune).await.unwrap();
    let detail = format!("/en/wiki/spells/{}", segment(rune));
    assert_eq!(db.get(&detail, true).await.0, StatusCode::NOT_FOUND);
    assert!(
        !db.get("/en/wiki/spells", true)
            .await
            .1
            .contains("Sudden Death")
    );
    db.close().await;
}

#[path = "../../../world/tests/support/catalog.rs"]
mod catalog_fixture;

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
    db.entity(
        "creatures",
        "rat",
        json!({"definition":{"name":"Rat","loot":{"key":"rat-loot"}}}),
        true,
        true,
    )
    .await;
    db.entity("items", "ore", json!({"definition":{}}), true, true)
        .await;
    db.entity(
        "loot",
        "rat-loot",
        json!({"definition":{"algorithm":"IndependentBernoulliPpm","entries":[
            {"item":{"key":"ore"},"probability_ppm":125000,"min_count":1,"max_count":1}
        ]}}),
        true,
        true,
    )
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
    let app = |state: EntityState| {
        let wiki: std::sync::Arc<dyn oteryn_atlas::web::WikiLinks> =
            std::sync::Arc::new(state.clone());
        mount(crate::web::public_router(db.pool.clone()), state)
            .merge(oteryn_atlas::spawns::router(db.pool.clone(), true, true))
            .merge(oteryn_atlas::web::router(oteryn_atlas::web::Viewer {
                enabled: true,
                directory: directory.clone(),
                world: db.world(),
            }))
            .merge(oteryn_atlas::delivery::router(
                db.pool.clone(),
                oteryn_atlas::delivery::Options { enabled: true },
                WorldOptions { enabled: true },
            ))
            .layer(axum::Extension(wiki))
    };
    let state = EntityState::new(db.pool.clone(), true);
    let legacy = app(state.clone());
    let fixture = catalog_fixture::supported();
    let source = fixture_source(&fixture);
    let publication =
        oteryn_world::catalog::verify(&fixture.bytes, &fixture.sidecar, &source.fence).unwrap();
    publication.persist_inactive(&db.pool).await.unwrap();
    publication.publish(&db.pool).await.unwrap();
    let mut native_state = state;
    native_state.catalog = Some(oteryn_world::catalog::CatalogStore::new(
        db.pool.clone(),
        Some(source),
    ));
    let native = app(native_state);
    for (uri, marker, linked, unlinked) in [
        (
            format!(
                "/atlas/spawns?version={version}&floor=7&min_x=100&min_y=200&max_x=101&max_y=201"
            ),
            "rat",
            r#""wiki_link":true"#,
            r#""wiki_link":false"#,
        ),
        (
            "/en/atlas?x=100&y=200&z=7&zoom=0".into(),
            "guide",
            r#""wiki_npcs":["guide"]"#,
            r#""wiki_npcs":[]"#,
        ),
    ] {
        for (router, expected, links_visible) in
            [(&legacy, linked, true), (&native, unlinked, false)]
        {
            let response = router
                .clone()
                .oneshot(Request::get(&uri).body(Body::empty()).unwrap())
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
            assert!(
                html.replace("&#34;", "\"").contains(expected),
                "missing {expected}: {html}"
            );
            if marker == "guide" {
                let href = format!("/en/wiki/npcs/guide?version={}", db.version);
                assert_eq!(html.contains(&href), links_visible);
            }
        }
    }
    let stale = Uuid::now_v7();
    for (uri, status) in [
        (
            format!("/en/wiki/creatures/rat?version={}", db.version),
            StatusCode::OK,
        ),
        (
            format!("/en/wiki/npcs/guide?version={}", db.version),
            StatusCode::OK,
        ),
        (
            format!("/en/wiki/creatures/rat?version={stale}"),
            StatusCode::NOT_FOUND,
        ),
        (
            "/en/wiki/npcs/guide?version=invalid".into(),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("/en/wiki/npcs/guide?version={0}&version={0}", db.version),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let response = legacy
            .clone()
            .oneshot(
                Request::get(uri.as_str())
                    .extension(ConnectInfo(
                        "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        if status == StatusCode::OK {
            let (path, query) = uri.split_once('?').unwrap();
            let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
            let html = std::str::from_utf8(&bytes).unwrap();
            assert!(html.contains(&format!(r#"<link rel="canonical" href="{path}">"#)));
            assert!(html.contains(&format!(
                r#"<link rel="alternate" hreflang="pl" href="/pl{}?{query}">"#,
                &path[3..]
            )));
        }
    }
    let uri = format!(
        "/atlas/spawns?version={version}&publication={stale}&floor=7&min_x=100&min_y=200&max_x=101&max_y=201"
    );
    let response = legacy
        .clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let invalid_locale = format!(
        "/atlas/spawns?version={version}&lang=fr&floor=7&min_x=100&min_y=200&max_x=101&max_y=201"
    );
    let response = legacy
        .clone()
        .oneshot(Request::get(invalid_locale).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    for i in 0..2 {
        let guide: Uuid = sqlx::query_scalar(
            "INSERT INTO wiki_guides(id,entity_key,status,published_at) VALUES(uuidv7(),'creatures:rat','published',now()) RETURNING id"
        ).fetch_one(&db.pool).await.unwrap();
        sqlx::query(
            "INSERT INTO wiki_revisions(id,guide_id,version,locale,title,slug,summary,markdown,editor,change_note)
             VALUES(uuidv7(),$1,1,'pl','Guide',$2,'Summary','Text',uuidv7(),'')"
        ).bind(guide).bind(format!("bound-rat-{i}")).execute(&db.pool).await.unwrap();
    }
    for (lang, link) in [("en", true), ("pl", false)] {
        let uri = format!(
            "/atlas/spawns?version={version}&lang={lang}&floor=7&min_x=100&min_y=200&max_x=101&max_y=201"
        );
        let response = legacy
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1_000_000).await.unwrap())
                .unwrap();
        assert_eq!(json[0]["wiki_link"], link);
        let href = link.then(|| format!("/{lang}/wiki/creatures/rat?version={}", db.version));
        assert_eq!(json[0]["wiki_url"].as_str(), href.as_deref());
        let response = legacy
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/atlas/delivery?item=ore"))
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
        assert!(html.contains("rat</"));
        assert_eq!(
            html.contains(&format!(
                r#"href="/{lang}/wiki/creatures/rat?version={}""#,
                db.version
            )),
            link
        );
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
    oteryn_db::test_support::wait_for_rate_window(
        &db.pool,
        oteryn_web::ratelimit::NamedPolicy::WikiSearch.window_seconds(),
        45,
    )
    .await
    .unwrap();
    for _ in 0..30 {
        assert_eq!(db.get(plain, true).await.0, StatusCode::OK);
    }
    for path in [plain, "/en/wiki/%63reatures/x"] {
        assert_eq!(db.get(path, true).await.0, StatusCode::TOO_MANY_REQUESTS);
    }
    db.close().await;
}

async fn insert_legacy_article(pool: &PgPool, slug: &str) -> Result<(), sqlx::Error> {
    let guide: Uuid = sqlx::query_scalar(
        "INSERT INTO wiki_guides(id,status,published_at,revision_version)
         VALUES(uuidv7(),'published',now(),1) RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query("INSERT INTO wiki_revisions(id,guide_id,version,locale,title,slug,summary,markdown,editor,change_note)
                 VALUES(uuidv7(),$1,1,'pl','Guide',$2,'','Guide text',uuidv7(),'')")
        .bind(guide)
        .bind(slug)
        .execute(pool)
        .await?;
    Ok(())
}

#[tokio::test]
async fn unlocalized_article_alias_uses_the_legacy_redirect()
-> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let pool = db.pool.clone();
    insert_legacy_article(&pool, "beginner-guide").await?;
    let state = EntityState::new(pool.clone(), true);
    let router = mount(crate::web::public_router(pool), state);
    for method in [axum::http::Method::GET, axum::http::Method::HEAD] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/wiki/beginner-guide?page=2&next=ignored")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(
            response.headers()[header::LOCATION],
            "/pl/wiki/articles/beginner-guide?page=2"
        );
    }
    let localized = router
        .oneshot(Request::get("/en/wiki/beginner-guide").body(Body::empty())?)
        .await?;
    assert_eq!(localized.status(), StatusCode::NOT_FOUND);
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn legacy_article_slug_reaches_the_site_fallback_with_or_without_catalogue()
-> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let pool = db.pool.clone();
    insert_legacy_article(&pool, "getting-started-guide").await?;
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
    db.close().await;
    Ok(())
}

#[test]
fn t42_thumbnail_entity_card_renders_image_or_unavailable() -> Result<(), askama::Error> {
    let entity = Entity {
        version_id: Uuid::now_v7(),
        kind: "Item".into(),
        key: "lantern".into(),
        data: json!({"name": "Lantern"}),
    };
    let mut page = Listing {
        lang: "en",
        filters: Filters::default(),
        rows: vec![row(&entity, "en")],
        guides: Vec::new(),
        version: Some(entity.version_id.to_string()),
        kinds: vec!["items"],
        missing_kinds: Vec::new(),
        partial: false,
        suffix: String::new(),
        next: 0,
        title: "Items".into(),
        route: "/wiki/items".into(),
        per_type: true,
    };
    let url = "/static/world-sprites/validated-lantern.webp";
    apply_thumbnails(
        &mut page.rows,
        "Item",
        &HashMap::from([(entity.key, url.into())]),
    );
    let present = page.render()?;
    assert!(present.contains(&format!("<img src=\"{url}\"")));
    assert!(!present.contains("Thumbnail unavailable."));
    assert!(!present.contains(&t("en", "unavailable")));

    apply_thumbnails(&mut page.rows, "Item", &HashMap::new());
    let missing = page.render()?;
    assert!(missing.contains("Thumbnail unavailable."));
    assert!(!missing.contains(&t("en", "unavailable")));
    assert!(!missing.contains("<img"));
    Ok(())
}

#[tokio::test]
async fn t43_wiki_alias_inventory_on_composed_router() -> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    insert_legacy_article(&db.pool, "t43-guide").await?;
    insert_legacy_article(&db.pool, "creatures").await?;
    assert_eq!(
        db.get("/pl/wiki/articles/creatures", true).await.0,
        StatusCode::OK
    );
    assert_eq!(db.get("/pl/wiki/creatures", true).await.0, StatusCode::OK);
    db.entity("items", "t43-sword", json!({"name":"Sword"}), true, true)
        .await;
    db.entity(
        "creatures",
        "t43-dragon",
        json!({"name":"Dragon"}),
        true,
        true,
    )
    .await;
    let app = oteryn_web::redirects::with_wiki_entity_aliases(mount(
        oteryn_web::router(
            oteryn_web::AppState {
                db: db.pool.clone(),
            },
            "static",
        )
        .merge(crate::web::public_router(db.pool.clone())),
        EntityState::new(db.pool.clone(), true),
    ));
    for (alias, target) in [
        ("/wiki/t43-guide", "/pl/wiki/articles/t43-guide"),
        (
            "/wiki/creatures?page=2",
            "/pl/wiki/articles/creatures?page=2",
        ),
        ("/wiki/items/t43-sword", "/pl/wiki/items/t43-sword"),
        (
            "/wiki/creatures/t43-dragon",
            "/pl/wiki/creatures/t43-dragon",
        ),
    ] {
        let mut request = Request::get(alias)
            .header(header::ACCEPT_LANGUAGE, "pl")
            .body(Body::empty())?;
        request.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:12345".parse::<std::net::SocketAddr>()?,
        ));
        let response = app.clone().oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY, "{alias}");
        assert_eq!(response.headers()[header::LOCATION], target);
    }
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn t43_wiki_sitemap_respects_publication_and_visibility()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_web::seo::EditorialSitemap;
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    insert_legacy_article(&db.pool, "sitemap-guide").await?;
    insert_legacy_article(&db.pool, "sitemap-draft").await?;
    sqlx::query(
        "UPDATE wiki_guides SET status='draft',published_at=NULL
                 WHERE id=(SELECT guide_id FROM wiki_revisions WHERE slug='sitemap-draft')",
    )
    .execute(&db.pool)
    .await?;
    db.entity(
        "items",
        "visible sword",
        json!({"name":"Sword"}),
        true,
        true,
    )
    .await;
    db.entity(
        "items",
        "hidden-sword",
        json!({"name":"Sword"}),
        true,
        false,
    )
    .await;
    db.entity(
        "creatures",
        "draft-dragon",
        json!({"name":"Dragon"}),
        false,
        true,
    )
    .await;
    for enabled in [false, true] {
        let state = EntityState::new(db.pool.clone(), enabled);
        let Ok(EditorialSitemap::Pages { rows, .. }) = state.sitemap(None).await else {
            return Err("expected wiki sitemap rows".into());
        };
        let paths: Vec<_> = rows
            .iter()
            .flat_map(|row| [row.pl.as_deref(), row.en.as_deref()])
            .flatten()
            .collect();
        assert!(paths.contains(&"/pl/wiki/articles/sitemap-guide"));
        assert_eq!(paths.contains(&"/en/wiki/items/visible%20sword"), enabled);
        assert_eq!(paths.contains(&"/pl/wiki/items/visible%20sword"), enabled);
        assert_eq!(paths.contains(&"/en/wiki/creatures"), enabled);
        assert_eq!(paths.len(), if enabled { 7 } else { 3 });
    }
    let fixture = catalog_fixture::supported();
    let source = fixture_source(&fixture);
    let publication =
        oteryn_world::catalog::verify(&fixture.bytes, &fixture.sidecar, &source.fence)?;
    publication.persist_inactive(&db.pool).await?;
    publication.publish(&db.pool).await?;
    let mut native = EntityState::new(db.pool.clone(), true);
    native.catalog = Some(oteryn_world::catalog::CatalogStore::new(
        db.pool.clone(),
        Some(source),
    ));
    let Ok(EditorialSitemap::Pages { rows, .. }) = native.sitemap(None).await else {
        return Err("expected native wiki sitemap rows".into());
    };
    assert!(
        rows.iter()
            .any(|row| row.pl.as_deref() == Some("/pl/wiki/articles/sitemap-guide"))
    );
    assert!(
        rows.iter()
            .all(|row| row.en.as_deref() != Some("/en/wiki/creatures"))
    );

    sqlx::query("ALTER TABLE world_active_version RENAME TO unavailable_world_active_version")
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        EntityState::new(db.pool.clone(), true).sitemap(None).await,
        Err(StatusCode::SERVICE_UNAVAILABLE)
    ));
    db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_wiki_sitemap_landing_pages_follow_route_availability()
-> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    let mut state = EntityState::new(db.pool.clone(), true);
    sqlx::query("UPDATE world_active_version SET version_id=NULL")
        .execute(&db.pool)
        .await?;

    async fn paths(state: &EntityState) -> Result<Vec<String>, StatusCode> {
        match state.sitemap(Some(1)).await? {
            oteryn_web::seo::EditorialSitemap::Pages { rows, .. } => Ok(rows
                .into_iter()
                .flat_map(|row| [row.pl, row.en])
                .flatten()
                .collect()),
            _ => Err(StatusCode::INTERNAL_SERVER_ERROR),
        }
    }

    assert!(
        paths(&state)
            .await
            .map_err(|status| status.to_string())?
            .is_empty()
    );
    insert_legacy_article(&db.pool, "sitemap-polish-guide").await?;
    let cold = paths(&state).await.map_err(|status| status.to_string())?;
    assert!(cold.contains(&"/pl/wiki".into()));
    assert!(!cold.contains(&"/en/wiki".into()));
    assert!(!cold.iter().any(|path| path.ends_with("/creatures")));

    let fixture = catalog_fixture::supported();
    let source = fixture_source(&fixture);
    let candidate = oteryn_world::catalog::verify(&fixture.bytes, &fixture.sidecar, &source.fence)?;
    candidate.persist_inactive(&db.pool).await?;
    candidate.publish(&db.pool).await?;
    state.catalog = Some(oteryn_world::catalog::CatalogStore::new(
        db.pool.clone(),
        Some(source),
    ));
    let app = mount(crate::web::public_router(db.pool.clone()), state.clone());
    let native = paths(&state).await.map_err(|status| status.to_string())?;
    for locale in ["pl", "en"] {
        let home = format!("/{locale}/wiki");
        assert_eq!(Database::get_from(&app, &home).await.0, StatusCode::OK);
        assert!(native.contains(&home));
        let creatures = format!("/{locale}/wiki/creatures");
        assert_eq!(
            Database::get_from(&app, &creatures).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(!native.contains(&creatures));
    }

    db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_wiki_sitemap_surfaces_publication_read_failure()
-> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open().await.ok_or("PostgreSQL required")?;
    insert_legacy_article(&db.pool, "sitemap-guide").await?;
    let fixture = catalog_fixture::supported();
    let source = fixture_source(&fixture);
    let candidate = oteryn_world::catalog::verify(&fixture.bytes, &fixture.sidecar, &source.fence)?;
    candidate.persist_inactive(&db.pool).await?;
    candidate.publish(&db.pool).await?;
    let mut state = EntityState::new(db.pool.clone(), true);
    state.catalog = Some(oteryn_world::catalog::CatalogStore::new(
        db.pool.clone(),
        Some(source),
    ));

    let key = "oteryn:item.training_sword";
    db.world().allow("Item", key).await?;
    let sitemap = state
        .sitemap(None)
        .await
        .map_err(|status| status.to_string())?;
    let oteryn_web::seo::EditorialSitemap::Pages { rows, .. } = sitemap else {
        return Err("expected wiki sitemap rows".into());
    };
    let item = format!("/en/wiki/items/{}", segment(key));
    assert!(
        rows.iter()
            .any(|row| row.en.as_deref() == Some(item.as_str()))
    );

    // The public catalogue selection uses this table. The sitemap document query
    // can still read guides and the catalogue publication/version tables.
    sqlx::query("ALTER TABLE world_catalog_candidates RENAME TO unavailable_candidates")
        .execute(&db.pool)
        .await?;
    let seo = oteryn_web::seo::Seo::new("https://portal.example", true)?;
    let app = oteryn_web::seo::router_with_wiki(seo, move |page| {
        let state = state.clone();
        async move { state.sitemap(page).await }
    });
    for url in ["/sitemap.xml", "/sitemap-wiki.xml?page=1"] {
        let response = app
            .clone()
            .oneshot(Request::get(url).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{url}");
    }
    db.close().await;
    Ok(())
}
