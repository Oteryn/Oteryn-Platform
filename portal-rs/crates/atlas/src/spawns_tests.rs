use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn flags_deny_and_locales_are_complete() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://localhost/unreachable")?;
    for (enabled, world) in [(false, true), (true, false)] {
        let response = router(pool.clone(), enabled, world)
            .oneshot(Request::get("/atlas/spawns").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    for lang in ["pl", "en"] {
        let Json(text) = texts(Path(lang.into()))
            .await
            .map_err(|s| format!("translation status {s}"))?;
        assert_eq!(text.len(), 20);
        assert!(text.values().all(|value| !value.is_empty()));
    }
    assert!(texts(Path("unknown".into())).await.is_err());
    for wiki_links in [WikiEntityLinks::Disabled, WikiEntityLinks::Legacy] {
        let app = router_with_directory(pool.clone(), true, true, configured_directory())
            .layer(Extension(wiki_links));
        for lang in ["en", "pl"] {
            let response = app
                .clone()
                .oneshot(Request::get(format!("/atlas/spawns-text/{lang}")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(json(response).await?.as_object().ok_or("texts")?.len(), 20);
        }
    }
    assert!(valid_text("Home", 1, 80));
    for text in ["", " ", "bad\nlabel", " trailing "] {
        assert!(!valid_text(text, 1, 80));
    }
    assert!(!valid_text(&"x".repeat(81), 1, 80));
    Ok(())
}

async fn raw_call(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    csrf: Option<&str>,
    body: &str,
) -> Result<Response, Box<dyn std::error::Error>> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header(
            "cookie",
            format!("{}={token}", oteryn_web::session::COOKIE_NAME),
        );
    }
    if let Some(csrf) = csrf {
        request = request.header("x-csrf-token", csrf);
    }
    Ok(app
        .clone()
        .oneshot(request.body(Body::from(body.to_owned()))?)
        .await?)
}
async fn call(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    csrf: Option<&str>,
    body: &str,
) -> Result<Response, Box<dyn std::error::Error>> {
    let body = if method == "POST" {
        let mut input: serde_json::Value = serde_json::from_str(body)?;
        input
            .as_object_mut()
            .ok_or("object")?
            .entry("operation_id")
            .or_insert_with(|| serde_json::json!(Uuid::now_v7()));
        input.to_string()
    } else {
        body.to_owned()
    };
    raw_call(app, method, path, token, csrf, &body).await
}
async fn json(response: Response) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    Ok(serde_json::from_slice(
        &to_bytes(response.into_body(), 1_000_000).await?,
    )?)
}

#[tokio::test]
async fn postgres_spawns_private_markers_and_reports() -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED PostgreSQL spawn test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let admin = PgPool::connect(&url).await?;
    let schema = format!("spawn_test_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let search = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let search = search.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let directory = tempfile::tempdir()?;
    let version = publish_test_map(&pool, directory.path()).await?;
    let app = router_with_directory(pool.clone(), true, true, directory.path().into());
    let first = Uuid::now_v7();
    let second = Uuid::now_v7();
    let token = "a".repeat(64);
    let other = "b".repeat(64);
    let csrf = "c".repeat(64);
    for (id, raw) in [(first, &token), (second, &other)] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES ($1,$2,'test-only','active','en')").bind(id).bind(format!("{id}@example.invalid")).execute(&pool).await?;
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES ($1,$2,'test',$3,now()+interval '1 hour',now()+interval '1 day')").bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind(&csrf).execute(&pool).await?;
    }
    assert_eq!(
        call(&app, "GET", "/atlas/private-markers", None, None, "")
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/atlas/private-markers",
            Some(&token),
            None,
            "{}"
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    for path in ["/atlas/private-markers", "/atlas/map-reports"] {
        let stale = serde_json::json!({
            "version": Uuid::now_v7(), "x": 100, "y": 200, "floor": 7,
            "text": "A location from an earlier publication"
        });
        assert_eq!(
            call(
                &app,
                "POST",
                path,
                Some(&token),
                Some(&csrf),
                &stale.to_string()
            )
            .await?
            .status(),
            StatusCode::CONFLICT,
            "{path}"
        );
    }
    for path in ["/atlas/private-markers", "/atlas/map-reports"] {
        for (x, floor, expected) in [
            (512, 7, StatusCode::UNPROCESSABLE_ENTITY),
            (100, 8, StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            let outside = serde_json::json!({
                "version": version, "x": x, "y": 200, "floor": floor,
                "text": "A location outside the floor manifest"
            });
            assert_eq!(
                call(
                    &app,
                    "POST",
                    path,
                    Some(&token),
                    Some(&csrf),
                    &outside.to_string()
                )
                .await?
                .status(),
                expected,
                "{path}"
            );
        }
    }
    let body = format!(r#"{{"version":"{version}","x":100,"y":200,"floor":7,"text":"My home"}}"#);
    let response = call(
        &app,
        "POST",
        "/atlas/private-markers",
        Some(&token),
        Some(&csrf),
        &body,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let marker = json(response).await?;
    assert_eq!(marker["version"], version.to_string());
    let id = marker["id"].as_str().ok_or("missing id")?.to_owned();
    let response = call(
        &app,
        "GET",
        "/atlas/private-markers",
        Some(&token),
        None,
        "",
    )
    .await?;
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    assert_eq!(
        json(response).await?["markers"]
            .as_array()
            .ok_or("markers")?
            .len(),
        1
    );
    assert_eq!(
        json(
            call(
                &app,
                "GET",
                "/atlas/private-markers",
                Some(&other),
                None,
                ""
            )
            .await?
        )
        .await?["markers"],
        serde_json::json!([])
    );
    assert_eq!(
        call(
            &app,
            "DELETE",
            &format!("/atlas/private-markers/{id}"),
            Some(&other),
            Some(&csrf),
            ""
        )
        .await?
        .status(),
        StatusCode::NOT_FOUND
    );
    for body in [
        format!(r#"{{"version":"{version}","x":-1,"y":200,"floor":7,"text":"a"}}"#),
        format!(
            r#"{{"version":"{version}","x":100,"y":200,"floor":7,"text":"a","account_id":"foreign"}}"#
        ),
        r#"{"x":100,"y":200,"floor":7,"text":"A marker without a publication"}"#.to_owned(),
    ] {
        assert_eq!(
            call(
                &app,
                "POST",
                "/atlas/private-markers",
                Some(&token),
                Some(&csrf),
                &body
            )
            .await?
            .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(
        call(
            &app,
            "POST",
            "/atlas/map-reports",
            Some(&token),
            Some(&csrf),
            &body
        )
        .await?
        .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let report = format!(
        r#"{{"version":"{version}","x":100,"y":200,"floor":7,"text":"The map tile is incorrect."}}"#
    );
    for _ in 0..5 {
        assert_eq!(
            call(
                &app,
                "POST",
                "/atlas/map-reports",
                Some(&token),
                Some(&csrf),
                &report
            )
            .await?
            .status(),
            StatusCode::CREATED
        );
    }
    assert_eq!(
        call(
            &app,
            "POST",
            "/atlas/map-reports",
            Some(&token),
            Some(&csrf),
            &report
        )
        .await?
        .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        call(
            &app,
            "DELETE",
            &format!("/atlas/private-markers/{id}"),
            Some(&token),
            Some(&csrf),
            ""
        )
        .await?
        .status(),
        StatusCode::NO_CONTENT
    );
    let report_versions: Vec<Option<Uuid>> =
        sqlx::query_scalar("SELECT world_version_id FROM atlas_map_reports WHERE account_id=$1")
            .bind(first)
            .fetch_all(&pool)
            .await?;
    assert_eq!(report_versions, vec![Some(version); 5]);

    let legacy: Uuid = sqlx::query_scalar(
        "INSERT INTO atlas_private_markers(account_id,x,y,floor,label)
         VALUES ($1,100,200,7,'Old marker') RETURNING id",
    )
    .bind(first)
    .fetch_one(&pool)
    .await?;
    let legacy_rows = json(
        call(
            &app,
            "GET",
            "/atlas/private-markers",
            Some(&token),
            None,
            "",
        )
        .await?,
    )
    .await?;
    assert_eq!(legacy_rows["markers"][0]["id"], legacy.to_string());
    assert!(legacy_rows["markers"][0]["version"].is_null());
    for (actor, expected) in [
        (&other, StatusCode::NOT_FOUND),
        (&token, StatusCode::NO_CONTENT),
    ] {
        assert_eq!(
            call(
                &app,
                "DELETE",
                &format!("/atlas/private-markers/{legacy}"),
                Some(actor),
                Some(&csrf),
                ""
            )
            .await?
            .status(),
            expected
        );
    }
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(second)
        .execute(&pool)
        .await?;
    assert_eq!(
        call(
            &app,
            "GET",
            "/atlas/private-markers",
            Some(&other),
            None,
            ""
        )
        .await?
        .status(),
        // Suspension revokes the account's browser sessions (t06 credential-change trigger).
        StatusCode::UNAUTHORIZED
    );
    sqlx::query(
        "UPDATE web_sessions SET idle_expires_at=now()-interval '1 second' WHERE account_id=$1",
    )
    .bind(first)
    .execute(&pool)
    .await?;
    assert_eq!(
        call(
            &app,
            "GET",
            "/atlas/private-markers",
            Some(&token),
            None,
            ""
        )
        .await?
        .status(),
        StatusCode::UNAUTHORIZED
    );

    // SOURCE: Oteryn/Oteryn-Game @857f15f376907c592bb28d854fccff18a15cdf87,
    // content/world/spawns/spawns-00000-01999.json (small declaration shape, synthetic keys).
    let spawn = serde_json::json!({"declaration":{"points":[
        {"cell":{"x":100,"y":200,"floor":7},"creature":"visible","respawn_ms":90000},
        {"cell":{"x":101,"y":200,"floor":7},"creature":"visible","respawn_ms":90000},
        {"cell":{"x":100,"y":200,"floor":7},"creature":"hidden","respawn_ms":90000},
        {"cell":{"x":100,"y":200,"floor":8},"creature":"visible","respawn_ms":90000}]}});
    for (kind, key, data, allowed) in [
        ("spawns", "public", spawn.clone(), true),
        ("spawns", "secret", spawn, false),
        ("creatures", "visible", serde_json::json!({}), true),
        ("creatures", "hidden", serde_json::json!({}), false),
    ] {
        sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES ($1,$2,$3,$4,true)").bind(version).bind(oteryn_world::canonical_kind(kind)).bind(key).bind(data).execute(&pool).await?;
        if allowed {
            sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES ($1,$2,true)")
                .bind(oteryn_world::canonical_kind(kind))
                .bind(key)
                .execute(&pool)
                .await?;
        }
    }
    let path = format!(
        "/atlas/spawns?version={}&publication={version}&floor=7&min_x=100&min_y=200&max_x=101&max_y=200",
        "a".repeat(40)
    );
    let points = json(call(&app, "GET", &path, None, None, "").await?).await?;
    assert_eq!(points.as_array().ok_or("points")?.len(), 2);
    assert_eq!(points[0]["respawn_ms"], 90000);
    assert_eq!(points[0]["spawn"], "public");
    for path in [
        "/atlas/spawns?floor=7&min_x=101&min_y=200&max_x=100&max_y=200",
        "/atlas/spawns?floor=999",
        "/atlas/spawns?floor=7&unknown=1",
    ] {
        assert_eq!(
            call(&app, "GET", path, None, None, "").await?.status(),
            StatusCode::BAD_REQUEST
        );
    }
    sqlx::query(
        "UPDATE web_sessions SET idle_expires_at=now()+interval '1 hour' WHERE account_id=$1",
    )
    .bind(first)
    .execute(&pool)
    .await?;
    // Suspension revoked the second session. Start a fresh one for the report form.
    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(second)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES ($1,$2,'test',$3,now()+interval '1 hour',now()+interval '1 day')")
        .bind(Sha256::digest(other.as_bytes()).to_vec()).bind(second).bind(&csrf).execute(&pool).await?;
    let shared_place =
        browser_check(&pool, &app, directory.path(), &token, &other, version).await?;
    let same_commit = publish_test_map(&pool, directory.path()).await?;
    assert_ne!(same_commit, version);
    if let Some(path) = shared_place {
        let submitted: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM support_report_queue WHERE reporter_account_id=$1 AND report_type='atlas'",
        )
        .bind(second)
        .fetch_one(&pool)
        .await?;
        assert_eq!(submitted, 1);
        let viewer = crate::web::router(crate::web::Viewer {
            enabled: true,
            directory: directory.path().into(),
            world: WorldStore::new(pool.clone(), WorldOptions { enabled: true }),
        });
        let response = raw_call(&viewer, "GET", &path, None, None, "").await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }
    assert_eq!(
        call(&app, "GET", &path, None, None, "").await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    for (path, input) in [
        ("/atlas/private-markers", &body),
        ("/atlas/map-reports", &report),
    ] {
        assert_eq!(
            call(&app, "POST", path, Some(&token), Some(&csrf), input)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
    }
    sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
        .bind(version)
        .execute(&pool)
        .await?;
    for (age, expected) in [
        (23, StatusCode::TOO_MANY_REQUESTS),
        (25, StatusCode::CREATED),
    ] {
        sqlx::query("UPDATE atlas_map_reports SET created_at=now()-make_interval(hours => $2) WHERE account_id=$1")
            .bind(first)
            .bind(age)
            .execute(&pool)
            .await?;
        let response = call(
            &app,
            "POST",
            "/atlas/map-reports",
            Some(&token),
            Some(&csrf),
            &report,
        )
        .await?;
        assert_eq!(
            response.status(),
            expected,
            "pending reports aged {age} hours"
        );
    }
    sqlx::query("UPDATE atlas_map_reports SET status='rejected' WHERE account_id=$1")
        .bind(first)
        .execute(&pool)
        .await?;
    assert_eq!(
        call(
            &app,
            "POST",
            "/atlas/map-reports",
            Some(&token),
            Some(&csrf),
            &report
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO atlas_private_markers(account_id,x,y,floor,label) SELECT $1,100,200,7,'marker' FROM generate_series(1,100)").bind(first).execute(&pool).await?;
    assert_eq!(
        call(
            &app,
            "POST",
            "/atlas/private-markers",
            Some(&token),
            Some(&csrf),
            &body
        )
        .await?
        .status(),
        StatusCode::CONFLICT
    );
    let fixed_at_reset = serde_json::json!([{
        "cell": {"x": 102, "y": 200, "floor": 7},
        "creature": "visible",
        "boss_policy": {"at_reset": {"chance": {"numerator": 1, "denominator": 50}}}
    }]);
    sqlx::query(
        "UPDATE world_entities SET data=jsonb_set(data, '{declaration,points}', (data #> '{declaration,points}') || $1) WHERE kind='Spawn.Source' AND key='public'",
    )
    .bind(fixed_at_reset)
    .execute(&pool)
    .await?;

    let ordinary = call(&app, "GET", &path, None, None, "").await?;
    assert_eq!(
        ordinary.status(),
        StatusCode::OK,
        "fixed-at-reset point outside the viewport must leave ordinary spawns available"
    );
    assert_eq!(json(ordinary).await?, points);
    let boss_path = path
        .replace("min_x=100", "min_x=102")
        .replace("max_x=101", "max_x=102");
    let boss = call(&app, "GET", &boss_path, None, None, "").await?;
    assert_eq!(boss.status(), StatusCode::OK);
    assert_eq!(
        json(boss).await?,
        serde_json::json!([{
            "spawn": "public",
            "cell": {"x": 102, "y": 200, "floor": 7},
            "creature": "visible",
            "respawn_ms": null
        }])
    );

    let stale = path.replace(&"a".repeat(40), &"b".repeat(40));
    assert_eq!(
        call(&app, "GET", &stale, None, None, "").await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );

    sqlx::query("UPDATE world_entities SET data='{}' WHERE kind='Spawn.Source' AND key='public'")
        .execute(&pool)
        .await?;
    assert_eq!(
        call(&app, "GET", &path, None, None, "").await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    Ok(())
}

async fn publish_test_map(
    pool: &PgPool,
    directory: &std::path::Path,
) -> Result<Uuid, Box<dyn std::error::Error>> {
    let version = "a".repeat(40);
    let target = directory.join(&version).join("7");
    std::fs::create_dir_all(&target)?;
    let manifest = crate::tiles::Manifest {
        format_version: 1,
        world_version: version.clone(),
        floor: 7,
        tile_size: 256,
        bounds: crate::tiles::Bounds {
            min_x: 0,
            min_y: 0,
            max_x: 512,
            max_y: 512,
        },
        levels: vec![
            crate::tiles::Level {
                z: 0,
                width: 256,
                height: 256,
                columns: 1,
                rows: 1,
            },
            crate::tiles::Level {
                z: 1,
                width: 512,
                height: 512,
                columns: 2,
                rows: 2,
            },
        ],
        tiles: vec![],
    };
    std::fs::write(target.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
    let publication = Uuid::now_v7();
    sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES ($1,$2,'ready')")
        .bind(publication)
        .bind(version)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
        .bind(publication)
        .execute(pool)
        .await?;
    Ok(publication)
}

/// Optional real-browser qualification, using the same PostgreSQL fixture and HTTP handlers.
async fn browser_check(
    pool: &PgPool,
    app: &Router,
    directory: &std::path::Path,
    token: &str,
    other: &str,
    publication: Uuid,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let Ok(node) = std::env::var("PORTAL_ATLAS_BROWSER_NODE") else {
        return Ok(None);
    };
    sqlx::query("UPDATE web_sessions SET idle_expires_at=now()+interval '1 hour'")
        .execute(pool)
        .await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let app = app
        .clone()
        .merge(crate::web::router(crate::web::Viewer {
            enabled: true,
            directory: directory.into(),
            world: WorldStore::new(pool.clone(), WorldOptions { enabled: true }),
        }))
        .route(
            "/en/login",
            get(|| async { axum::response::Html("<main><h1>Sign in</h1></main>") }),
        )
        .nest_service(
            "/static",
            tower_http::services::ServeDir::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../static"
            )),
        )
        .layer(Extension(oteryn_web::csrf::CsrfConfig {
            trusted_origins: vec![origin.clone()],
            ..Default::default()
        }))
        .layer(middleware::from_fn(viewer_policy));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let token = token.to_owned();
    let other = other.to_owned();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(node)
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/src/spawns_browser.cjs"
            ))
            .arg(origin)
            .arg(token)
            .arg(other)
            .arg(publication.to_string())
            .output()
    })
    .await??;
    server.abort();
    let stdout = String::from_utf8(output.stdout)?;
    eprintln!("{stdout}");
    assert!(
        output.status.success(),
        "browser check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let path = stdout
        .lines()
        .find_map(|line| line.strip_prefix("Shared place: "))
        .ok_or("browser did not capture a share URL")?;
    Ok(Some(path.to_owned()))
}

#[tokio::test]
async fn postgres_held_account_lock_sheds_marker_and_report_within_mutation_budget() -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED PostgreSQL spawn test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let admin = PgPool::connect(&url).await?;
    let schema = format!("spawn_test_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let search = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let search = search.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let directory = tempfile::tempdir()?;
    let version = publish_test_map(&pool, directory.path()).await?;
    let app = router_with_directory(pool.clone(), true, true, directory.path().into());
    let account = Uuid::now_v7();
    let token = "a".repeat(64);
    let csrf = "c".repeat(64);
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES ($1,$2,'test-only','active','en')").bind(account).bind(format!("{account}@example.invalid")).execute(&pool).await?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES ($1,$2,'test',$3,now()+interval '1 hour',now()+interval '1 day')").bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account).bind(&csrf).execute(&pool).await?;
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *holder)
        .await?;
    for (path, body) in [
        (
            "/atlas/private-markers",
            format!(r#"{{"version":"{version}","x":100,"y":200,"floor":7,"text":"My home"}}"#),
        ),
        (
            "/atlas/map-reports",
            format!(
                r#"{{"version":"{version}","x":100,"y":200,"floor":7,"text":"The map tile is incorrect."}}"#
            ),
        ),
    ] {
        let started = std::time::Instant::now();
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            call(&app, "POST", path, Some(&token), Some(&csrf), &body),
        )
        .await
        .map_err(|_| {
            format!("{path} still waiting at 10 s on a held account lock; expected 503 within the 3 s mutation budget")
        })??;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{path} {:?}",
            started.elapsed()
        );
    }
    holder.rollback().await?;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_marker_submission_replays_without_resurrecting_deleted_row() -> TestResult {
    postgres_submission_replay(true).await
}

#[tokio::test]
async fn postgres_report_submission_replays_without_reopening_moderation() -> TestResult {
    postgres_submission_replay(false).await
}

async fn postgres_submission_replay(marker: bool) -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("PostgreSQL submission replay requires PORTAL_TEST_DATABASE_URL");
        return Ok(());
    };
    let admin = PgPool::connect(&url).await?;
    let schema = format!("atlas_replay_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let options: sqlx::postgres::PgConnectOptions = url.parse()?;
    let options = options.options([("search_path", schema.as_str())]);
    let pool = PgPool::connect_with(options.clone()).await?;
    let predecessor = oteryn_db::MIGRATOR
        .iter()
        .filter(|migration| migration.version < 20261215000760)
        .map(|migration| migration.version)
        .max()
        .ok_or("predecessor")?;
    oteryn_db::MIGRATOR.run_to(predecessor, &pool).await?;

    let directory = tempfile::tempdir()?;
    let version = publish_test_map(&pool, directory.path()).await?;
    let account = Uuid::now_v7();
    let second = Uuid::now_v7();
    let token = "d".repeat(64);
    let other = "e".repeat(64);
    let csrf = "f".repeat(64);
    for (id, raw, lang) in [(account, &token, "en"), (second, &other, "pl")] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES ($1,$2,'test-only','active',$3)")
            .bind(id).bind(format!("{id}@example.invalid")).bind(lang).execute(&pool).await?;
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES ($1,$2,'test',$3,now()+interval '1 hour',now()+interval '1 day')")
            .bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind(&csrf).execute(&pool).await?;
    }
    let (path, legacy, count, retire) = if marker {
        (
            "/atlas/private-markers",
            "INSERT INTO atlas_private_markers(account_id,x,y,floor,label) SELECT $1,100,200,7,'older marker' FROM generate_series(1,99)",
            "SELECT count(*) FROM atlas_private_markers WHERE account_id=$1",
            "SELECT id FROM atlas_private_markers WHERE account_id=$1 AND world_version_id IS NOT NULL",
        )
    } else {
        (
            "/atlas/map-reports",
            "INSERT INTO atlas_map_reports(account_id,x,y,floor,description) SELECT $1,100,200,7,'A legacy report' FROM generate_series(1,4)",
            "SELECT count(*) FROM atlas_map_reports WHERE account_id=$1",
            "SELECT id FROM atlas_map_reports WHERE account_id=$1 AND world_version_id IS NOT NULL",
        )
    };
    let (before, quota) = if marker {
        (99, StatusCode::CONFLICT)
    } else {
        (4, StatusCode::TOO_MANY_REQUESTS)
    };
    sqlx::query(sqlx::AssertSqlSafe(legacy))
        .bind(account)
        .execute(&pool)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let count_rows = async |pool: &PgPool| -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(count))
            .bind(account)
            .fetch_one(pool)
            .await
    };
    let app_for =
        |pool: PgPool, enabled| router_with_directory(pool, enabled, true, directory.path().into());
    let app = app_for(pool.clone(), true);
    let worker = PgPool::connect_with(options.clone()).await?;
    let other_app = app_for(worker.clone(), true);
    let original = serde_json::json!({
        "operation_id": Uuid::now_v7(), "version": version,
        "x": 100, "y": 200, "floor": 7, "text": "Retry this Atlas annotation"
    });
    let payload = original.to_string();
    let send = async |app: &Router, body: &str| {
        raw_call(app, "POST", path, Some(&token), Some(&csrf), body).await
    };
    let mut missing = original.clone();
    missing
        .as_object_mut()
        .ok_or("object")?
        .remove("operation_id");
    assert_eq!(
        send(&app, &missing.to_string()).await?.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let mut invalid = original.clone();
    invalid["operation_id"] = serde_json::json!("bad");
    assert_eq!(
        send(&app, &invalid.to_string()).await?.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Failure inserting the receipt must roll back the effect in the same transaction.
    sqlx::query(
        "ALTER TABLE atlas_submission_receipts ADD CONSTRAINT test_fail_receipt CHECK (false)",
    )
    .execute(&pool)
    .await?;
    assert_eq!(
        send(&app, &payload).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(count_rows(&pool).await?, before);
    sqlx::query("ALTER TABLE atlas_submission_receipts DROP CONSTRAINT test_fail_receipt")
        .execute(&pool)
        .await?;

    let (one, two) = tokio::join!(send(&app, &payload), send(&other_app, &payload));
    let (one, two) = (one?, two?);
    assert_eq!(one.status(), StatusCode::CREATED);
    assert_eq!(two.status(), StatusCode::CREATED);
    let result = to_bytes(one.into_body(), 8192).await?;
    assert_eq!(result, to_bytes(two.into_body(), 8192).await?);
    assert_eq!(count_rows(&pool).await?, before + 1);
    let mut changed = original.clone();
    changed["x"] = serde_json::json!(101);
    assert_eq!(
        send(&app, &changed.to_string()).await?.status(),
        StatusCode::CONFLICT
    );
    changed["operation_id"] = serde_json::json!(Uuid::now_v7());
    assert_eq!(send(&app, &changed.to_string()).await?.status(), quota);
    assert_eq!(
        raw_call(&app, "POST", path, Some(&token), None, &payload)
            .await?
            .status(),
        StatusCode::FORBIDDEN,
    );
    assert_eq!(
        raw_call(&app, "POST", path, Some(&other), Some(&csrf), &payload)
            .await?
            .status(),
        StatusCode::CREATED,
    );
    assert_eq!(count_rows(&pool).await?, before + 1);

    let id: Uuid = sqlx::query_scalar(sqlx::AssertSqlSafe(retire))
        .bind(account)
        .fetch_one(&pool)
        .await?;
    if marker {
        assert_eq!(
            raw_call(
                &app,
                "DELETE",
                &format!("{path}/{id}"),
                Some(&token),
                Some(&csrf),
                ""
            )
            .await?
            .status(),
            StatusCode::NO_CONTENT,
        );
    } else {
        sqlx::query("UPDATE atlas_map_reports SET status='rejected', created_at=now()-interval '2 days' WHERE account_id=$1")
            .bind(account).execute(&pool).await?;
    }
    publish_test_map(&pool, directory.path()).await?;
    pool.close().await;
    worker.close().await;
    let restarted = PgPool::connect_with(options).await?;
    assert_eq!(
        send(&app_for(restarted.clone(), false), &payload)
            .await?
            .status(),
        StatusCode::NOT_FOUND,
    );
    let app = app_for(restarted.clone(), true);
    assert_eq!(
        send(&app, &changed.to_string()).await?.status(),
        StatusCode::CONFLICT
    );
    let replay = send(&app, &payload).await?;
    assert_eq!(replay.status(), StatusCode::CREATED);
    assert_eq!(result, to_bytes(replay.into_body(), 8192).await?);
    if marker {
        let list = json(raw_call(&app, "GET", path, Some(&token), None, "").await?).await?;
        let markers = list["markers"].as_array().ok_or("markers")?;
        assert_eq!(markers.len(), 99);
        assert!(markers.iter().all(|marker| marker["version"].is_null()));
    } else {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM support_report_queue WHERE reporter_account_id=$1 AND report_type='atlas'",
        ).bind(account).fetch_one(&restarted).await?;
        assert_eq!(count, 5);
        let status: String = sqlx::query_scalar("SELECT status FROM atlas_map_reports WHERE id=$1")
            .bind(id)
            .fetch_one(&restarted)
            .await?;
        assert_eq!(status, "rejected");
    }

    // Restoring the publication must not reopen an already completed operation.
    sqlx::query("UPDATE world_active_version SET version_id=$1")
        .bind(version)
        .execute(&restarted)
        .await?;
    assert_eq!(send(&app, &payload).await?.status(), StatusCode::CREATED);
    assert_eq!(
        count_rows(&restarted).await?,
        if marker { before } else { before + 1 }
    );
    for (expiry, expected) in [
        ("-1 minute", StatusCode::FORBIDDEN),
        ("1 hour", StatusCode::CREATED),
    ] {
        sqlx::query(
            "UPDATE web_sessions SET idle_expires_at=now()+$2::interval WHERE account_id=$1",
        )
        .bind(account)
        .bind(expiry)
        .execute(&restarted)
        .await?;
        assert_eq!(send(&app, &payload).await?.status(), expected);
    }
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(account)
        .execute(&restarted)
        .await?;
    assert_eq!(send(&app, &payload).await?.status(), StatusCode::FORBIDDEN);
    let closure: Uuid = sqlx::query_scalar(
        "INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at)
         VALUES ($1,now()-interval '40 days',now()-interval '39 days',now()-interval '35 days') RETURNING id",
    ).bind(account).fetch_one(&restarted).await?;
    let disposed: bool = sqlx::query_scalar("SELECT platform_dispose_account_private_records($1)")
        .bind(closure)
        .fetch_one(&restarted)
        .await?;
    assert!(disposed);
    let retained: i64 =
        sqlx::query_scalar("SELECT count(*) FROM atlas_submission_receipts WHERE account_id=$1")
            .bind(account)
            .fetch_one(&restarted)
            .await?;
    assert_eq!(retained, 0);
    assert_eq!(count_rows(&restarted).await?, 0);
    restarted.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}
