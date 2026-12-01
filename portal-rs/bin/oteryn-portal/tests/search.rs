use axum::http::StatusCode;
use oteryn_world::catalog::{self, CatalogStore, Fence, Source};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[path = "../../../crates/world/tests/support/catalog.rs"]
mod catalog_fixture;

#[tokio::test]
async fn postgres_search_uses_native_catalogue_and_readiness()
-> Result<(), Box<dyn std::error::Error>> {
    let started = std::time::Instant::now();
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!(
        "search_native_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    );
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let path = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(4)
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
        .await?;
    oteryn_db::migrate(&pool).await?;
    let fixture = catalog_fixture::supported();
    let fence = Fence {
        snapshot_id: fixture.text("snapshot_id"),
        source_revision: fixture.text("source_revision"),
        authority_epoch: fixture.text("authority_epoch"),
        ruleset_id: fixture.text("ruleset_id"),
        content_profile_id: fixture.text("content_profile_id"),
    };
    let candidate = catalog::verify(&fixture.bytes, &fixture.sidecar, &fence)?;
    candidate.persist_inactive(&pool).await?;
    candidate.publish(&pool).await?;
    sqlx::raw_sql("INSERT INTO world_versions(id,source_commit,status) VALUES ('00000000-0000-0000-0000-000000000051',repeat('b',40),'ready'); UPDATE world_active_version SET version_id='00000000-0000-0000-0000-000000000051'; INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES ('00000000-0000-0000-0000-000000000051','Item','legacy-sword','{\"name\":\"Legacy Sword\"}',true); INSERT INTO world_visibility(kind,key,allowed) VALUES ('Item','legacy-sword',true),('Item','oteryn:item.training_sword',true)").execute(&pool).await?;
    let ready = Arc::new(AtomicBool::new(true));
    let store = CatalogStore::new(
        pool.clone(),
        Some(Source::local(
            std::path::PathBuf::new(),
            fence,
            fixture.sha256(),
        )),
    )
    .with_readiness(ready.clone());
    let selection: oteryn_web::search::SelectionReader = Arc::new({
        let store = store.clone();
        move || {
            let store = store.clone();
            Box::pin(async move {
                store
                    .active_version_id()
                    .await
                    .map(|v| v.map(|v| v.to_string()))
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
            })
        }
    });
    let reader: oteryn_web::search::WorldReader = Arc::new(move |kind, key| {
        let store = store.clone();
        Box::pin(async move {
            if !store
                .available(&kind)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            {
                return Ok(None);
            }
            store
                .get_entity(&kind, &key)
                .await
                .map(|v| v.map(|e| oteryn_web::search::world_title(&e.data, &e.key, "en")))
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        })
    });
    // A projected row alone cannot grant an unsupported catalogue capability.
    sqlx::raw_sql("INSERT INTO world_entities(version_id,kind,key,data,publishable) SELECT version_id,'NPC','sword-trader','{\"name\":\"Sword Trader\"}',true FROM world_catalog_versions; INSERT INTO world_visibility(kind,key,allowed) VALUES('NPC','sword-trader',true)").execute(&pool).await?;
    let hits = oteryn_web::search::world_search_selected(
        &pool,
        "en",
        "sword",
        1,
        reader.clone(),
        selection.clone(),
    )
    .await
    .map_err(|_| "search refused")?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Training Sword");
    assert!(!hits[0].href.contains("legacy"));
    ready.store(false, Ordering::Release);
    for query in ["sword", "absent"] {
        assert!(matches!(
            oteryn_web::search::world_search_selected(
                &pool,
                "en",
                query,
                1,
                reader.clone(),
                selection.clone()
            )
            .await,
            Err(StatusCode::SERVICE_UNAVAILABLE)
        ));
    }
    ready.store(true, Ordering::Release);
    let flipping_reader: oteryn_web::search::WorldReader = Arc::new({
        let reader = reader.clone();
        let ready = ready.clone();
        move |kind, key| {
            let reader = reader.clone();
            let ready = ready.clone();
            Box::pin(async move {
                let result = reader(kind, key).await;
                ready.store(false, Ordering::Release);
                result
            })
        }
    });
    assert!(matches!(
        oteryn_web::search::world_search_selected(
            &pool,
            "en",
            "training",
            1,
            flipping_reader,
            selection.clone()
        )
        .await,
        Err(StatusCode::SERVICE_UNAVAILABLE)
    ));
    ready.store(true, Ordering::Release);
    sqlx::query("UPDATE world_catalog_candidates SET source_revision=repeat('c',40)")
        .execute(&pool)
        .await?;
    assert!(matches!(
        oteryn_web::search::world_search_selected(&pool, "en", "sword", 1, reader, selection).await,
        Err(StatusCode::SERVICE_UNAVAILABLE)
    ));
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    root.close().await;
    eprintln!(
        "postgres_search_uses_native_catalogue_and_readiness: {:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[path = "../src/operator_routes.rs"]
mod operator_routes;

#[tokio::test]
async fn postgres_operator_contributions_require_staff_guards()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        Router,
        body::Body,
        http::{Request, header},
        routing::post,
    };
    use oteryn_admin::rbac::{MutationAuthorization, Permission};
    use oteryn_identity::mfa::{digest, random_token};
    use tower::ServiceExt;

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL").map_err(|_| "missing test database")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("operator_mount_{}", uuid::Uuid::now_v7().simple());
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
        let actor: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts (email,password_hash,status,locale,email_verified_at)
             VALUES ('operator@example.invalid','fixture-hash','active','en',now()) RETURNING id",
        )
        .fetch_one(&pool)
        .await?;
        let role: uuid::Uuid =
            sqlx::query_scalar("INSERT INTO roles (key) VALUES ('composition_test') RETURNING id")
                .fetch_one(&pool)
                .await?;
        sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
            .bind(actor)
            .bind(role)
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO role_permissions (role_id,permission) SELECT $1,unnest($2::text[])")
            .bind(role)
            .bind([Permission::Access.as_str(), Permission::PublishEvents.as_str()])
            .execute(&pool)
            .await?;
        let bearer = random_token()?;
        let csrf = random_token()?;
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                                      user_agent_summary,csrf_token,authorization_generation)
             SELECT $1,id,now()+interval '1 hour',now()+interval '1 hour',
                    'test',$2,native_security_generation FROM accounts WHERE id=$3",
        )
        .bind(digest(&bearer))
        .bind(&csrf)
        .bind(actor)
        .execute(&pool)
        .await?;
        let cookie = format!("{}={bearer}", oteryn_web::session::COOKIE_NAME);
        let grant = random_token()?;
        let puzzle_path = "/admin/test-puzzles";
        let sets_path = "/admin/test-fixed-sets";
        let public_path = "/public-test";
        let public = Router::new().route(public_path, post(|| async { StatusCode::NO_CONTENT }));
        let contribution = |path, permission| {
            let route = post(|axum::Extension(_): axum::Extension<MutationAuthorization>| async {
                StatusCode::NO_CONTENT
            });
            Some((Router::new().route(path, route), permission))
        };
        let lookup = |key: &str| match key {
            "OTERYN_ADMIN_PANEL" | "OTERYN_DAILY_PUZZLES_ENABLED" | "OTERYN_COLLECTION_SETS_ENABLED" => {
                Some("true".into())
            }
            "OTERYN_ADMIN_HOST" => Some("staff.example.invalid".into()),
            "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
            _ => None,
        };
        let compose = |lookup: &dyn Fn(&str) -> Option<String>| {
            operator_routes::mount(
                public.clone(),
                pool.clone(),
                contribution(puzzle_path, Permission::PublishEvents),
                contribution(sets_path, Permission::ActivateStoreCatalog),
                lookup,
            )
        };
        let request = |path, host, session, token| {
            Request::post(path)
                .header(header::HOST, host)
                .header(header::ORIGIN, "https://staff.example.invalid")
                .header(header::COOKIE, session)
                .header("x-csrf-token", token)
                .body(Body::empty())
        };
        let app = compose(&lookup)?;
        let send = |path, host, session, token| {
            let app = app.clone();
            let request = request(path, host, session, token);
            async move { Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request?).await?.status()) }
        };
        assert_eq!(
            send(public_path, "public.example.invalid", "", "").await?,
            StatusCode::NO_CONTENT
        );
        for path in [puzzle_path, sets_path] {
            assert_eq!(
                send(path, "public.example.invalid", "", "").await?,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                send(path, "staff.example.invalid", "", "").await?,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                send(path, "staff.example.invalid", &cookie, &csrf).await?,
                StatusCode::FORBIDDEN
            );
        }
        sqlx::query(
            "WITH totp AS (
                INSERT INTO account_mfa_totp(account_id,secret,confirmed)
                VALUES ($1,decode('01','hex'),true) RETURNING generation
             )
             INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
             SELECT $2,$1,generation,$3,'grant',now()+interval '1 hour' FROM totp",
        )
        .bind(actor)
        .bind(digest(&grant))
        .bind(digest("fixture-hash"))
        .execute(&pool)
        .await?;
        sqlx::query(
            "UPDATE web_sessions s SET data=jsonb_build_object('mfa_grant',$1::text),
                authorization_generation=a.native_security_generation
             FROM accounts a WHERE s.id_hash=$2 AND a.id=s.account_id",
        )
        .bind(grant)
        .bind(digest(&bearer))
        .execute(&pool)
        .await?;
        assert_eq!(
            send(puzzle_path, "staff.example.invalid", &cookie, "").await?,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(puzzle_path, "staff.example.invalid", &cookie, &csrf).await?,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            send(sets_path, "staff.example.invalid", &cookie, &csrf).await?,
            StatusCode::FORBIDDEN
        );
        sqlx::query("INSERT INTO role_permissions (role_id,permission) VALUES ($1,$2)")
            .bind(role)
            .bind(Permission::ActivateStoreCatalog.as_str())
            .execute(&pool)
            .await?;
        assert_eq!(
            send(sets_path, "staff.example.invalid", &cookie, &csrf).await?,
            StatusCode::NO_CONTENT
        );
        for (path, flag) in [
            (puzzle_path, "OTERYN_DAILY_PUZZLES_ENABLED"),
            (sets_path, "OTERYN_COLLECTION_SETS_ENABLED"),
        ] {
            let feature_off = |key: &str| if key == flag { None } else { lookup(key) };
            let disabled = compose(&feature_off)?
                .oneshot(request(path, "staff.example.invalid", &cookie, &csrf)?)
                .await?;
            assert_eq!(disabled.status(), StatusCode::NOT_FOUND);
        }
        // Use the same configured composition as serve, with the real publisher.
        let publication_config = |key: &str| match key {
            "OTERYN_WORLD_ENABLED" => Some("true".into()),
            "OTERYN_PUBLIC_ORIGIN" => Some("https://public.example.invalid".into()),
            _ => lookup(key),
        };
        let publication_app =
            operator_routes::mount_configured(Router::new(), pool.clone(), &publication_config)?;
        let publish = async |app: Router, host: &str, token: &str, payload: &str| {
            let request = Request::post("/admin/puzzles/publish")
                .header(header::HOST, host)
                .header(header::ORIGIN, "https://staff.example.invalid")
                .header(header::COOKIE, &cookie)
                .header("x-csrf-token", token)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_owned()))?;
            Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request).await?)
        };
        let world = uuid::Uuid::now_v7();
        sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES($1,$2,'ready')")
            .bind(world)
            .bind("a".repeat(40))
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE world_active_version SET version_id=$1")
            .bind(world)
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable)
                     VALUES ($1,'Item','ore','{}',true),($1,'Item','ruby','{}',true)")
            .bind(world)
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO world_visibility(kind,key,allowed)
                     VALUES ('Item','ore',true),('Item','ruby',true)")
            .execute(&pool)
            .await?;
        let day: time::Date = sqlx::query_scalar("SELECT (clock_timestamp() AT TIME ZONE 'UTC')::date")
            .fetch_one(&pool)
            .await?;
        let payload = serde_json::json!({
            "day": day.to_string(),
            "definition": {
                "kind": "quiz", "world_version": world,
                "question": {"en":"Which mineral is red?", "pl":"Który minerał jest czerwony?"},
                "clue": {"en":"A gemstone", "pl":"Kamień szlachetny"},
                "choices": [
                    {"label":{"en":"Ore","pl":"Ruda"},"source":{"kind":"Item","key":"ore"}},
                    {"label":{"en":"Ruby","pl":"Rubin"},"source":{"kind":"Item","key":"ruby"}}
                ],
                "correct_choice": 1
            }
        })
        .to_string();
        let staff_host = "staff.example.invalid";
        let off = |key: &str| {
            if key == "OTERYN_DAILY_PUZZLES_ENABLED" {
                None
            } else {
                publication_config(key)
            }
        };
        let disabled = operator_routes::mount_configured(Router::new(), pool.clone(), &off)?;
        assert_eq!(
            publish(disabled, staff_host, &csrf, &payload).await?.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            publish(publication_app.clone(), "public.example.invalid", &csrf, &payload)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        // The fixture continues to have only event/catalog grants here.
        assert_eq!(
            publish(publication_app.clone(), staff_host, &csrf, &payload).await?.status(),
            StatusCode::FORBIDDEN
        );
        sqlx::query("INSERT INTO role_permissions (role_id,permission) VALUES ($1,$2)")
            .bind(role)
            .bind(Permission::PublishWiki.as_str())
            .execute(&pool)
            .await?;
        assert_eq!(
            publish(publication_app.clone(), staff_host, "", &payload).await?.status(),
            StatusCode::FORBIDDEN
        );
        let invalid_date = payload.replace(&day.to_string(), "not-a-date");
        assert_eq!(
            publish(publication_app.clone(), staff_host, &csrf, &invalid_date).await?.status(),
            StatusCode::BAD_REQUEST
        );
        // A failed publication audit must roll back the puzzle insert.
        sqlx::query(
            "ALTER TABLE audit_log ADD CONSTRAINT test_reject_puzzle_audit
             CHECK (action <> 'puzzles.daily.published')",
        )
        .execute(&pool)
        .await?;
        assert_eq!(
            publish(publication_app.clone(), staff_host, &csrf, &payload)
                .await?
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT test_reject_puzzle_audit")
            .execute(&pool)
            .await?;
        let legacy_world = |key: &str| match key {
            "OTERYN_WORLD_ENABLED" => None,
            "PORTAL_WORLD_ENABLED" => Some("1".into()),
            _ => publication_config(key),
        };
        let legacy_publisher =
            operator_routes::mount_configured(Router::new(), pool.clone(), &legacy_world)?;
        let response = publish(legacy_publisher, staff_host, &csrf, &payload).await?;
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = axum::body::to_bytes(response.into_body(), 4096).await?;
        let json: serde_json::Value = serde_json::from_slice(&body)?;
        let id: uuid::Uuid = serde_json::from_value(json["id"].clone())?;
        assert_eq!(
            publish(publication_app, staff_host, &csrf, &payload).await?.status(),
            StatusCode::CONFLICT
        );
        let ids: Vec<uuid::Uuid> = sqlx::query_scalar("SELECT id FROM puzzles_daily")
            .fetch_all(&pool)
            .await?;
        assert_eq!(ids, [id]);
        // Read the committed result through a separately initialized player router and pool.
        let player_pool = PgPool::connect_with(pool.connect_options().as_ref().clone()).await?;
        let read = async |app: Router, path: String| {
            let request = Request::get(path)
                .header(header::HOST, "public.example.invalid")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?;
            Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request).await?)
        };
        let conflicting_world = |key: &str| match key {
            "OTERYN_WORLD_ENABLED" => Some("true".into()),
            "PORTAL_WORLD_ENABLED" => Some("0".into()),
            _ => publication_config(key),
        };
        let disabled =
            operator_routes::mount_configured(Router::new(), pool.clone(), &conflicting_world)?;
        assert_eq!(
            publish(disabled, staff_host, &csrf, &payload).await?.status(),
            StatusCode::NOT_FOUND
        );
        for (lang, other, question) in [
            ("pl", "en", "Który minerał jest czerwony?"),
            ("en", "pl", "Which mineral is red?"),
        ] {
            let app = oteryn_minigames::puzzles::configured_router_from(
                player_pool.clone(),
                &legacy_world,
            );
            let response = read(app, format!("/{lang}/puzzles")).await?;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "legacy-only world flag ({lang})"
            );
            let html = axum::body::to_bytes(response.into_body(), 65536).await?;
            let html = std::str::from_utf8(&html)?;
            assert!(html.contains(question));
            assert!(html.contains(&format!("href=\"/{other}/puzzles\"")));
            assert!(html.contains(&format!("/{lang}/puzzles/{id}/answer")));

            for lookup in [&conflicting_world as &dyn Fn(&str) -> Option<String>, &off] {
                let app =
                    oteryn_minigames::puzzles::configured_router_from(player_pool.clone(), lookup);
                for path in [
                    format!("/{lang}/puzzles"),
                    format!("/{lang}/puzzles/{id}/image"),
                ] {
                    assert_eq!(
                        read(app.clone(), path).await?.status(),
                        StatusCode::NOT_FOUND
                    );
                }
                let request = Request::post(format!("/{lang}/puzzles/{id}/answer"))
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?;
                assert_eq!(app.oneshot(request).await?.status(), StatusCode::NOT_FOUND);
            }
        }
        player_pool.close().await;
        let (audit_actor, fields): (uuid::Uuid, serde_json::Value) = sqlx::query_as(
            "SELECT actor,after FROM audit_log WHERE action='puzzles.daily.published' AND target=$1",
        )
        .bind(id.to_string())
        .fetch_one(&pool)
        .await?;
        assert_eq!(audit_actor, actor);
        assert_eq!(
            fields,
            serde_json::json!({"day": day.to_string(), "kind": "quiz", "world_version": world})
        );
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}
