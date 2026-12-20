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
    let mut source = catalog_fixture::supported().value;
    let fields = source.as_object_mut().ok_or("missing fixture fields")?;
    fields.remove("snapshot_id");
    fields.remove("payload_digest");
    source["entities"]
        .as_array_mut()
        .ok_or("missing fixture entities")?
        .insert(
            0,
            serde_json::json!({
                "type": "item",
                "content_key": "oteryn:item.relic",
                "capability_id": "item",
                "data": {"definition": {"semantics": {"presentation": {"state": "KNOWN", "value": {
                    "name": {"state": "KNOWN", "value": "Sapphire Talisman"}
                }}}}}
            }),
        );
    let fixture = catalog_fixture::emit(source);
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
    let relic = "oteryn:item.relic";
    let world =
        oteryn_world::WorldStore::new(pool.clone(), oteryn_world::WorldOptions { enabled: true });
    world.allow("Item", relic).await?;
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
    for lang in ["en", "pl"] {
        let hits = oteryn_web::search::world_search_selected(
            &pool,
            lang,
            "talisman",
            1,
            reader.clone(),
            selection.clone(),
        )
        .await
        .map_err(|_| "native title search refused")?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Sapphire Talisman");
        assert_eq!(
            hits[0].href,
            format!("/{lang}/wiki/items/oteryn%3Aitem.relic")
        );
    }
    world.deny("Item", relic).await?;
    assert!(
        oteryn_web::search::world_search_selected(
            &pool,
            "en",
            "talisman",
            1,
            reader.clone(),
            selection.clone(),
        )
        .await
        .map_err(|_| "visibility check refused")?
        .is_empty()
    );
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
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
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
        let bearer = random_token()?;
        let csrf = random_token()?;
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                                      user_agent_summary,csrf_token,authorization_generation,data)
             SELECT $1,id,now()+interval '1 hour',now()+interval '1 hour',
                    'test',$2,native_security_generation,jsonb_build_object('mfa_grant',$4::text)
             FROM accounts WHERE id=$3",
        )
        .bind(digest(&bearer))
        .bind(&csrf)
        .bind(actor)
        .bind(&grant)
        .execute(&pool)
        .await?;
        let cookie = format!("{}={bearer}", oteryn_web::session::COOKIE_NAME);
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
            "OTERYN_COLLECTION_SETS_ENABLED" => None,
            _ => lookup(key).map(Into::into),
        };
        let publication_app =
            operator_routes::mount_configured(Router::new(), pool.clone(), &publication_config)?;
        let publish = async |app: Router, host: &str, token: &str, payload: String| {
            let request = Request::post("/admin/puzzles/publish")
                .header(header::HOST, host)
                .header(header::ORIGIN, "https://staff.example.invalid")
                .header(header::COOKIE, &cookie)
                .header("x-csrf-token", token)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload))?;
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
        let day: time::Date = sqlx::query_scalar("SELECT (now() AT TIME ZONE 'UTC')::date + 1")
            .fetch_one(&pool)
            .await?;
        let document = serde_json::json!({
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
        });
        let payload = document.to_string();
        let staff_host = "staff.example.invalid";
        let submit = |token, body| publish(publication_app.clone(), staff_host, token, body);
        for flag in ["OTERYN_DAILY_PUZZLES_ENABLED", "OTERYN_WORLD_ENABLED"] {
            let off = |key: &str| if key == flag { None } else { publication_config(key) };
            let disabled = operator_routes::mount_configured(Router::new(), pool.clone(), &off)?;
            assert_eq!(
                publish(disabled, staff_host, &csrf, payload.clone()).await?.status(),
                StatusCode::NOT_FOUND
            );
        }
        assert_eq!(
            publish(publication_app.clone(), "public.example.invalid", &csrf, payload.clone())
                .await?.status(),
            StatusCode::NOT_FOUND
        );
        // The fixture continues to have only event/catalog grants here.
        assert_eq!(submit(&csrf, payload.clone()).await?.status(), StatusCode::FORBIDDEN);
        sqlx::query("INSERT INTO role_permissions (role_id,permission) VALUES ($1,$2)")
            .bind(role)
            .bind(Permission::PublishWiki.as_str())
            .execute(&pool)
            .await?;
        assert_eq!(submit("", payload.clone()).await?.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            submit(&csrf, payload.replace(&day.to_string(), "not-a-date")).await?.status(),
            StatusCode::BAD_REQUEST
        );
        let mut duplicate_choice = document.clone();
        duplicate_choice["definition"]["choices"][1]["source"] =
            serde_json::json!({"kind":"items","key":"ore"});
        assert_eq!(
            submit(&csrf, duplicate_choice.to_string()).await?.status(),
            StatusCode::BAD_REQUEST
        );
        let mut held = pool.begin().await?;
        oteryn_minigames::puzzles::Puzzles::lock_publication_day(&mut held, day).await?;
        assert_eq!(
            submit(&csrf, payload.clone()).await?.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        held.rollback().await?;
        // A failed publication audit must roll back the puzzle insert.
        sqlx::query(
            "ALTER TABLE audit_log ADD CONSTRAINT test_reject_puzzle_audit
             CHECK (action <> 'puzzles.daily.published')",
        )
        .execute(&pool)
        .await?;
        assert_eq!(
            submit(&csrf, payload.clone())
                .await?
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT test_reject_puzzle_audit")
            .execute(&pool)
            .await?;

        // Use the database clock to expire the actual grant during the audit
        // insert. The sequence survives rollback and rules out an early denial.
        sqlx::raw_sql(
            "CREATE SEQUENCE puzzle_audit_waits;
             CREATE FUNCTION wait_for_puzzle_grant_expiry() RETURNS trigger LANGUAGE plpgsql AS $$
             DECLARE remaining interval;
             BEGIN
                 SELECT expires_at - clock_timestamp() INTO STRICT remaining
                 FROM account_mfa_tokens WHERE account_id=NEW.actor AND purpose='grant';
                 IF remaining <= interval '0' THEN
                     RAISE EXCEPTION 'MFA grant already expired on audit insert';
                 END IF;
                 PERFORM pg_sleep_for(remaining + interval '10 milliseconds');
                 PERFORM nextval('puzzle_audit_waits');
                 RETURN NEW;
             END $$;
             CREATE TRIGGER wait_for_puzzle_grant_expiry AFTER INSERT ON audit_log
             FOR EACH ROW WHEN (NEW.action='puzzles.daily.published')
             EXECUTE FUNCTION wait_for_puzzle_grant_expiry()",
        )
        .execute(&pool)
        .await?;
        sqlx::query(
            "UPDATE account_mfa_tokens SET expires_at=clock_timestamp()+interval '1.2 seconds'
             WHERE token_hash=$1",
        )
        .bind(digest(&grant))
        .execute(&pool)
        .await?;
        let expired = submit(&csrf, payload.clone()).await?;
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT is_called FROM puzzle_audit_waits")
                .fetch_one(&pool)
                .await?
        );
        let writes: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM puzzles_daily),
                    (SELECT count(*) FROM audit_log WHERE action='puzzles.daily.published')",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            expired.status(),
            StatusCode::FORBIDDEN,
            "durable puzzle and audit row counts: {writes:?}"
        );
        assert_eq!(writes, (0, 0));
        assert_eq!(submit(&csrf, payload.clone()).await?.status(), StatusCode::FORBIDDEN);
        sqlx::query("DROP TRIGGER wait_for_puzzle_grant_expiry ON audit_log")
            .execute(&pool)
            .await?;
        let renewed_grant = random_token()?;
        sqlx::query(
            "WITH renewed AS (
                INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
                SELECT $1,account_id,generation,credential_hash,purpose,clock_timestamp()+interval '1 hour'
                FROM account_mfa_tokens WHERE token_hash=$2 RETURNING account_id
             )
             UPDATE web_sessions s SET data=jsonb_build_object('mfa_grant',$3::text)
             FROM renewed WHERE s.id_hash=$4 AND s.account_id=renewed.account_id",
        )
        .bind(digest(&renewed_grant))
        .bind(digest(&grant))
        .bind(renewed_grant)
        .bind(digest(&bearer))
        .execute(&pool)
        .await?;
        let response = submit(&csrf, payload.clone()).await?;
        assert_eq!(response.status(), StatusCode::CREATED);
        let json: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await?)?;
        let id: uuid::Uuid = serde_json::from_value(json["id"].clone())?;
        let replay_app =
            operator_routes::mount_configured(Router::new(), pool.clone(), &publication_config)?;
        let replay = publish(replay_app, staff_host, &csrf, payload).await?;
        assert_eq!(replay.status(), StatusCode::CREATED);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &axum::body::to_bytes(replay.into_body(), 4096).await?
            )?,
            json
        );
        let mut competing = document.clone();
        competing["definition"]["correct_choice"] = 0.into();
        assert_eq!(submit(&csrf, competing.to_string()).await?.status(), StatusCode::CONFLICT);
        let audit_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE action='puzzles.daily.published' AND target=$1")
            .bind(id.to_string()).fetch_one(&pool).await?;
        assert_eq!(audit_count, 1);
        let ids: Vec<uuid::Uuid> = sqlx::query_scalar("SELECT id FROM puzzles_daily")
            .fetch_all(&pool)
            .await?;
        assert_eq!(ids, [id]);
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

        #[cfg(unix)]
        {
            use std::{os::unix::fs::symlink, fs};

            let assets = tempfile::tempdir()?;
            let PuzzleAssets { atlas, sprites, tile, thumbnail, manifest_hash } =
                PuzzleAssets::new(assets.path())?;
            let assets_config = |key: &str| match key {
                "OTERYN_ATLAS_DIRECTORY" => Some(atlas.as_os_str().to_owned()),
                "OTERYN_PUZZLE_SPRITES_DIRECTORY" => Some(sprites.as_os_str().to_owned()),
                _ => publication_config(key),
            };
            let app =
                operator_routes::mount_configured(public.clone(), pool.clone(), &assets_config)?;
            let off = |key: &str| match key {
                "OTERYN_DAILY_PUZZLES_ENABLED" => None,
                _ => assets_config(key),
            };
            let disabled =
                operator_routes::mount_configured(public, pool.clone(), &off)?;
            let today = day.previous_day().ok_or("missing current UTC date")?;
            let mut images = Vec::new();
            for (kind, asset, media) in [
                ("atlas", tile, serde_json::json!({
                    "kind":"atlas", "floor":7, "zoom":0, "x":0, "y":0
                })),
                ("monster", thumbnail, serde_json::json!({
                    "kind":"monster", "manifest_sha256":manifest_hash, "appearance_id":1
                })),
            ] {
                let mut document = document.clone();
                document["day"] = today.to_string().into();
                document["definition"]["kind"] = kind.into();
                document["media"] = media;
                let payload = document.to_string();
                assert_eq!(
                    publish(disabled.clone(), staff_host, &csrf, payload.clone()).await?.status(),
                    StatusCode::NOT_FOUND,
                );
                // The bytes still match their manifest, but the symlink leaves the asset root.
                let outside = assets.path().join("outside.webp");
                fs::rename(&asset, &outside)?;
                symlink(&outside, &asset)?;
                assert_eq!(
                    publish(app.clone(), staff_host, &csrf, payload.clone()).await?.status(),
                    StatusCode::SERVICE_UNAVAILABLE,
                    "{kind} should refuse a file outside its asset root",
                );
                fs::remove_file(&asset)?;
                fs::rename(outside, &asset)?;
                let response = publish(app.clone(), staff_host, &csrf, payload.clone()).await?;
                assert_eq!(response.status(), StatusCode::CREATED, "{kind} publication");
                let json: serde_json::Value =
                    serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await?)?;
                let new_id: uuid::Uuid = serde_json::from_value(json["id"].clone())?;
                fs::remove_file(&asset)?;
                let replay = publish(app.clone(), staff_host, &csrf, payload).await?;
                assert_eq!(replay.status(), StatusCode::CREATED);
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(
                        &axum::body::to_bytes(replay.into_body(), 4096).await?
                    )?,
                    json
                );
                let (image, audit_count): (Vec<u8>, i64) = sqlx::query_as(
                    "SELECT image, (SELECT count(*) FROM audit_log
                      WHERE action='puzzles.daily.published' AND target=puzzles_daily.id::text AND actor=$2)
                     FROM puzzles_daily WHERE id=$1",
                )
                .bind(new_id)
                .bind(actor)
                .fetch_one(&pool)
                .await?;
                assert_eq!(audit_count, 1);
                images.push((new_id, image));
            }
            assert_eq!(
                disabled.oneshot(Request::post(public_path).body(Body::empty())?).await?.status(),
                StatusCode::NO_CONTENT,
            );
            let stored_ids: Vec<uuid::Uuid> =
                sqlx::query_scalar("SELECT id FROM puzzles_daily ORDER BY id").fetch_all(&pool).await?;
            let mut expected_ids = vec![id];
            expected_ids.extend(images.iter().map(|(id, _)| *id));
            expected_ids.sort_unstable();
            assert_eq!(stored_ids, expected_ids);

            // A fresh reader serves the committed images with the source roots gone.
            assets.close()?;
            for enabled in [false, true] {
                let reader = oteryn_minigames::puzzles::router(
                    pool.clone(),
                    oteryn_world::WorldStore::new(
                        pool.clone(), oteryn_world::WorldOptions { enabled: true },
                    ),
                    oteryn_minigames::puzzles::Flags { daily_puzzles: enabled },
                    Default::default(),
                );
                for (lang, question) in [("pl", "Który minerał jest czerwony?"), ("en", "Which mineral is red?")] {
                    let read = async |path: String| {
                        let request = Request::get(path)
                            .header(header::COOKIE, &cookie)
                            .body(Body::empty())?;
                        Ok::<_, Box<dyn std::error::Error>>(reader.clone().oneshot(request).await?)
                    };
                    let page = read(format!("/{lang}/puzzles")).await?;
                    let status = if enabled { StatusCode::OK } else { StatusCode::NOT_FOUND };
                    assert_eq!(page.status(), status);
                    let html = String::from_utf8(axum::body::to_bytes(page.into_body(), 65536).await?.to_vec())?;
                    assert_eq!(html.contains(question), enabled);
                    for (id, image) in &images {
                        let href = format!("/{lang}/puzzles/{id}/image");
                        assert_eq!(html.contains(&href), enabled);
                        let response = read(href).await?;
                        assert_eq!(response.status(), status);
                        if enabled {
                            assert_eq!(response.headers()[header::CONTENT_TYPE], "image/webp");
                            let body = axum::body::to_bytes(response.into_body(), 1_048_576).await?;
                            assert_eq!(body.as_ref(), image.as_slice());
                        }
                    }
                }
            }
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    result
}

#[cfg(unix)]
struct PuzzleAssets {
    atlas: std::path::PathBuf,
    sprites: std::path::PathBuf,
    tile: std::path::PathBuf,
    thumbnail: std::path::PathBuf,
    manifest_hash: String,
}

#[cfg(unix)]
impl PuzzleAssets {
    fn new(root: &std::path::Path) -> Result<Self, Box<dyn std::error::Error>> {
        use oteryn_world::sprites::{Kind, Manifest, Request, Thumbnail};
        use sha2::{Digest, Sha256};
        use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt};

        let atlas = root.join(OsStr::from_bytes(b"atlas-\xff"));
        let sprites = root.join(OsStr::from_bytes(b"sprites-\xfe"));
        let commit = "a".repeat(40);
        // Synthetic 1×1 BMP in the Atlas builder's LZMA-Alone input format.
        let chunk = [
            93, 0, 0, 128, 0, 255, 255, 255, 255, 255, 255, 255, 255, 0, 33, 19, 67, 62, 61, 84,
            79, 26, 70, 166, 180, 146, 107, 248, 195, 94, 43, 113, 6, 163, 100, 130, 21, 217, 149,
            151, 255, 254, 11, 160, 0,
        ];
        let input = tempfile::tempdir()?;
        fs::write(
            input.path().join(format!(
                "minimap-32-100-200-7-{}.bmp.lzma",
                hex::encode(Sha256::digest(chunk))
            )),
            chunk,
        )?;
        oteryn_atlas::tiles::build(
            oteryn_atlas::tiles::TilePipeline { enabled: true },
            input.path(),
            &atlas,
            &commit,
        )
        .map_err(std::io::Error::other)?;
        let tile = atlas.join(&commit).join("7/0/0/0.webp");
        let webp = fs::read(&tile)?;
        let manifest = serde_json::to_vec(&Manifest {
            format: 1,
            game_commit: commit.clone(),
            sources: Default::default(),
            thumbnails: vec![Thumbnail {
                request: Request {
                    kind: Kind::Creature,
                    appearance_id: 1,
                    pattern: None,
                },
                pattern: [0, 0, 0],
                file: "sprite.webp".into(),
                sha256: hex::encode(Sha256::digest(&webp)),
                width: 256,
                height: 256,
            }],
        })?;
        let hash = hex::encode(Sha256::digest(&manifest));
        let directory = sprites.join(commit).join(&hash);
        fs::create_dir_all(&directory)?;
        let thumbnail = directory.join("sprite.webp");
        fs::write(&thumbnail, webp)?;
        fs::write(directory.join("manifest.json"), manifest)?;
        Ok(Self {
            atlas,
            sprites,
            tile,
            thumbnail,
            manifest_hash: hash,
        })
    }
}
