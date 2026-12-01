use super::*;
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, header},
};
use oteryn_world::catalog::{self, Fence, RetryPolicy, Source};
use tower::ServiceExt;
use uuid::Uuid;

#[path = "../../../../crates/world/tests/support/catalog.rs"]
mod catalog_fixture;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn with_database<F>(test: impl FnOnce(PgPool) -> F) -> TestResult
where
    F: Future<Output = TestResult>,
{
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("search_routes_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let pool = PgPool::connect_with(
        root.connect_options()
            .as_ref()
            .clone()
            .options([("search_path", schema.as_str())]),
    )
    .await?;
    let result = async {
        oteryn_db::migrate(&pool).await?;
        test(pool.clone()).await
    }
    .await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}

async fn get(app: &Router, path: &str) -> TestResult<(StatusCode, String)> {
    let mut request = Request::get(path).body(Body::empty())?;
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:42148".parse::<std::net::SocketAddr>()?,
    ));
    let response = app.clone().oneshot(request).await?;
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let status = response.status();
    let html = String::from_utf8(to_bytes(response.into_body(), 1024 * 1024).await?.to_vec())?;
    Ok((status, html))
}

async fn assert_world_search(app: &Router, item: Option<&str>) -> TestResult {
    for (lang, label) in [("en", "World entities"), ("pl", "Encje świata")] {
        for suffix in ["", "?q=sword&kind=news"] {
            let (status, html) = get(app, &format!("/{lang}/search{suffix}")).await?;
            assert_eq!(status, StatusCode::OK);
            for kind in ["", "news", "pages", "events", "wiki"] {
                assert!(html.contains(&format!("<option value=\"{kind}\"")));
            }
            assert_eq!(
                html.contains(&format!("<option value=\"world\">{label}</option>")),
                item.is_some(),
                "{lang} option for {suffix}"
            );
        }
        let (status, html) = get(app, &format!("/{lang}/search?q=sword&kind=world")).await?;
        if let Some(item) = item {
            assert_eq!(status, StatusCode::OK);
            assert!(html.contains("<option value=\"world\" selected>"));
            assert!(html.contains(&format!("href=\"/{lang}/wiki/items/{item}\"")));
        } else {
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(!html.contains("<option value=\"world\""));
            assert!(!html.contains(&format!("href=\"/{lang}/wiki/items/")));
        }
    }
    Ok(())
}

async fn seed_legacy_item(pool: &PgPool, key: &str) -> TestResult<Uuid> {
    let version: Uuid = sqlx::query_scalar(
        "INSERT INTO world_versions (id,source_commit,status) VALUES (uuidv7(),repeat('b',40),'ready') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query("INSERT INTO world_entities (version_id,kind,key,data,publishable) VALUES ($1,'Item',$2,'{\"name\":\"Legacy Sword\"}',true)")
        .bind(version)
        .bind(key)
        .execute(pool)
        .await?;
    WorldStore::new(pool.clone(), WorldOptions { enabled: true })
        .allow("Item", key)
        .await?;
    Ok(version)
}

fn local_source(
    fixture: &catalog_fixture::Fixture,
    directory: &std::path::Path,
) -> TestResult<Source> {
    let fence = Fence {
        snapshot_id: fixture.text("snapshot_id"),
        source_revision: fixture.text("source_revision"),
        authority_epoch: fixture.text("authority_epoch"),
        ruleset_id: fixture.text("ruleset_id"),
        content_profile_id: fixture.text("content_profile_id"),
    };
    let path = directory.join(fixture.sha256());
    std::fs::write(&path, &fixture.bytes)?;
    Ok(Source::local(path, fence, fixture.sha256()))
}

async fn refresh(pool: &PgPool, source: &Source, ready: &Arc<AtomicBool>) -> TestResult {
    let snapshot = catalog::refresh_source_in_background(
        pool.clone(),
        source.clone(),
        true,
        RetryPolicy::new(1, 1, 1)?,
        ready.clone(),
    )
    .await??;
    assert_eq!(snapshot.as_deref(), Some(source.fence.snapshot_id.as_str()));
    Ok(())
}

#[tokio::test]
async fn postgres_world_search_requires_searchable_native_publication() -> TestResult {
    with_database(|pool| async move {
        let legacy = seed_legacy_item(&pool, "legacy-sword").await?;
        sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
            .bind(legacy)
            .execute(&pool)
            .await?;

        let directory = tempfile::tempdir()?;
        let supported = local_source(&catalog_fixture::supported(), directory.path())?;
        let previous = supported.read()?;
        previous.persist_inactive(&pool).await?;
        previous.publish(&pool).await?;
        WorldStore::new(pool.clone(), WorldOptions { enabled: true })
            .allow("Item", "oteryn:item.training_sword")
            .await?;

        let ready = Arc::new(AtomicBool::new(false));
        let store =
            CatalogStore::new(pool.clone(), Some(supported.clone())).with_readiness(ready.clone());
        let app = routes(pool.clone(), true, Some(store.clone()));
        for lang in ["en", "pl"] {
            assert_eq!(
                get(&app, &format!("/{lang}/search?q=sword&kind=world"))
                    .await?
                    .0,
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        refresh(&pool, &supported, &ready).await?;
        assert_world_search(&app, Some("oteryn%3Aitem.training_sword")).await?;
        assert_world_search(&routes(pool.clone(), false, Some(store)), None).await?;
        for lang in ["en", "pl"] {
            let (status, html) =
                get(&app, &format!("/{lang}/search?q=unmatched&kind=world")).await?;
            assert_eq!(status, StatusCode::OK);
            assert!(html.contains("<option value=\"world\" selected>"));
            assert_eq!(
                get(&app, &format!("/{lang}/search?q=x&kind=world"))
                    .await?
                    .0,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }

        let unsupported = local_source(&catalog_fixture::negative(), directory.path())?;
        let candidate = unsupported.read()?;
        candidate.persist_inactive(&pool).await?;
        // Seed the approval receipt consumed by the configured background refresh.
        sqlx::query(
            "INSERT INTO audit_log (actor,action,target,before,after,request_id)
             SELECT uuidv7(),'world.catalog.authorized',c.snapshot_id,
                    jsonb_build_object('active',p.snapshot_id,'configured',p.configured_snapshot_id),
                    jsonb_build_object('snapshot_id',c.snapshot_id,'artifact_sha256',c.artifact_sha256,
                        'source_revision',c.source_revision,'authority_epoch',c.authority_epoch,
                        'ruleset_id',c.ruleset_id,'content_profile_id',c.content_profile_id),uuidv7()
             FROM world_catalog_candidates c CROSS JOIN world_catalog_publication p
             WHERE c.snapshot_id=$1 AND p.singleton",
        )
        .bind(candidate.snapshot_id())
        .execute(&pool)
        .await?;
        let replacement_ready = Arc::new(AtomicBool::new(false));
        let store = CatalogStore::new(pool.clone(), Some(unsupported.clone()))
            .with_readiness(replacement_ready.clone());
        let replacement = routes(pool.clone(), true, Some(store));
        refresh(&pool, &unsupported, &replacement_ready).await?;
        let selected: Option<String> =
            sqlx::query_scalar("SELECT snapshot_id FROM world_catalog_publication WHERE singleton")
                .fetch_one(&pool)
                .await?;
        assert!(selected.is_none());
        assert_world_search(&replacement, None).await?;
        assert!(matches!(
            previous.publish(&pool).await,
            Err(catalog::Error::ProvenanceConflict)
        ));
        // A new serving instance reads the same durable cut after verifying the pin.
        let ready = Arc::new(AtomicBool::new(false));
        let store = CatalogStore::new(pool.clone(), Some(unsupported.clone()))
            .with_readiness(ready.clone());
        let restarted = routes(pool.clone(), true, Some(store));
        for _ in 0..2 {
            refresh(&pool, &unsupported, &ready).await?;
            assert_world_search(&restarted, None).await?;
        }
        let activations: Vec<bool> = sqlx::query_scalar(
            "SELECT (after->>'published')::boolean FROM audit_log
             WHERE action='world.catalog.activated' AND target=$1",
        )
        .bind(candidate.snapshot_id())
        .fetch_all(&pool)
        .await?;
        assert_eq!(activations, [false]);
        assert_world_search(&app, None).await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn postgres_world_search_tracks_legacy_activation_and_rollback() -> TestResult {
    with_database(|pool| async move {
        let previous = seed_legacy_item(&pool, "old-sword").await?;
        let current = seed_legacy_item(&pool, "new-sword").await?;
        let app = routes(pool.clone(), true, None);
        assert_world_search(&app, None).await?;

        let mut publisher = pool.begin().await?;
        sqlx::query(
            "UPDATE world_active_version SET version_id=$1, previous_version_id=$2 WHERE singleton",
        )
        .bind(current)
        .bind(previous)
        .execute(&mut *publisher)
        .await?;
        assert_world_search(&app, None).await?;
        publisher.commit().await?;
        assert_world_search(&app, Some("new-sword")).await?;
        let store = WorldStore::new(pool.clone(), WorldOptions { enabled: true });
        assert_eq!(store.rollback().await?, previous);
        assert_world_search(&app, Some("old-sword")).await?;
        assert_world_search(&routes(pool, false, None), None).await?;
        Ok(())
    })
    .await
}
