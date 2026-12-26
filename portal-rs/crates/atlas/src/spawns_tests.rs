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
        for path in [
            "/atlas/spawns",
            "/atlas/private-markers",
            "/atlas/spawns-text/pl",
            "/atlas/spawns-text/en",
        ] {
            let response = router(pool.clone(), enabled, world)
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
    }
    for lang in ["pl", "en"] {
        let Json(text) = texts(Path(lang.into()))
            .await
            .map_err(|s| format!("translation status {s}"))?;
        assert_eq!(text.len(), 20);
        assert!(text.values().all(|value| !value.is_empty()));
    }
    assert!(texts(Path("unknown".into())).await.is_err());
    for wiki_entities in [false, true] {
        let app = router_with_directory(
            pool.clone(),
            true,
            true,
            configured_directory(),
            wiki_entities,
        );
        for lang in ["en", "pl"] {
            let response = app
                .clone()
                .oneshot(Request::get(format!("/atlas/spawns-text/{lang}")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()["x-atlas-wiki-creatures"],
                wiki_entities.to_string()
            );
        }
    }
    assert!(valid_text("Home", 1, 80));
    for text in ["", " ", "bad\nlabel", " trailing "] {
        assert!(!valid_text(text, 1, 80));
    }
    assert!(!valid_text(&"x".repeat(81), 1, 80));
    Ok(())
}

async fn call(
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
    let app = router_with_directory(pool.clone(), true, true, directory.path().into(), false);
    let first = Uuid::now_v7();
    let second = Uuid::now_v7();
    let token = "a".repeat(64);
    let other = "b".repeat(64);
    let csrf = "c".repeat(64);
    for (id, raw) in [(first, &token), (second, &other)] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES ($1,$2,'test-only','active','en')").bind(id).bind(format!("{id}@example.invalid")).execute(&pool).await?;
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,id,'test',$3,now()+interval '1 hour',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$2").bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind(&csrf).execute(&pool).await?;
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
    // The first response can be lost before the browser observes it. Replays
    // must work after switching the active publication.
    for (path, text) in [
        ("/atlas/private-markers", "A replayed marker"),
        ("/atlas/map-reports", "A replayed report"),
    ] {
        let operation = Uuid::now_v7();
        let input = serde_json::json!({
            "operation_id": operation, "version": version, "x": 100, "y": 200,
            "floor": 7, "text": text
        });
        let payload = input.to_string();
        let mut bad = input.clone();
        bad["operation_id"] = serde_json::json!(Uuid::nil());
        assert_eq!(
            call(
                &app,
                "POST",
                path,
                Some(&other),
                Some(&csrf),
                &bad.to_string()
            )
            .await?
            .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let (first, duplicate) = tokio::try_join!(
            call(&app, "POST", path, Some(&other), Some(&csrf), &payload),
            call(&app, "POST", path, Some(&other), Some(&csrf), &payload),
        )?;
        assert_eq!(first.status(), StatusCode::CREATED);
        assert_eq!(duplicate.status(), StatusCode::CREATED);
        let first = axum::body::to_bytes(first.into_body(), 8192).await?;
        assert_eq!(
            axum::body::to_bytes(duplicate.into_body(), 8192).await?,
            first
        );
        if path == "/atlas/private-markers" {
            let saved: serde_json::Value = serde_json::from_slice(&first)?;
            let id = saved["id"].as_str().ok_or("missing marker id")?;
            assert_eq!(
                call(
                    &app,
                    "DELETE",
                    &format!("{path}/{id}"),
                    Some(&other),
                    Some(&csrf),
                    ""
                )
                .await?
                .status(),
                StatusCode::NO_CONTENT
            );
        } else {
            sqlx::query("UPDATE atlas_map_reports SET status='rejected' WHERE account_id=$1 AND operation_id=$2")
                .bind(second)
                .bind(operation)
                .execute(&pool)
                .await?;
        }
        let replacement = publish_test_map(&pool, directory.path()).await?;
        assert_ne!(replacement, version);
        let replay = call(&app, "POST", path, Some(&other), Some(&csrf), &payload).await?;
        assert_eq!(replay.status(), StatusCode::CREATED);
        assert_eq!(axum::body::to_bytes(replay.into_body(), 8192).await?, first);
        let mut changed = input;
        changed["x"] = serde_json::json!(101);
        assert_eq!(
            call(
                &app,
                "POST",
                path,
                Some(&other),
                Some(&csrf),
                &changed.to_string()
            )
            .await?
            .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            call(&app, "POST", path, Some(&other), None, &payload)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(&app, "POST", path, Some(&token), Some(&csrf), &payload)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
            .bind(version)
            .execute(&pool)
            .await?;
    }
    let rows: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM atlas_private_markers WHERE account_id=$1),
                (SELECT count(*) FROM atlas_map_reports WHERE account_id=$1)",
    )
    .bind(second)
    .fetch_one(&pool)
    .await?;
    assert_eq!(rows, (0, 1));
    let report_status: String =
        sqlx::query_scalar("SELECT status FROM atlas_map_reports WHERE account_id=$1")
            .bind(second)
            .fetch_one(&pool)
            .await?;
    assert_eq!(report_status, "rejected");
    sqlx::query("DELETE FROM atlas_map_reports WHERE account_id=$1")
        .bind(second)
        .execute(&pool)
        .await?;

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
    // Save through the owner route while floor 8 exists, then simulate a tiles deploy
    // that omits that floor but retains the same world publication.
    let floor_path = directory.path().join("a".repeat(40)).join("8");
    let floor_file = floor_path.join("manifest.json");
    let mut floor = manifest(directory.path(), &"a".repeat(40), 7)
        .await
        .ok_or("missing fixture manifest")?;
    floor.floor = 8;
    std::fs::create_dir_all(&floor_path)?;
    std::fs::write(&floor_file, serde_json::to_vec(&floor)?)?;
    let response = call(
        &app,
        "POST",
        "/atlas/private-markers",
        Some(&token),
        Some(&csrf),
        &serde_json::json!({
            "version": version, "x": 100, "y": 200, "floor": 8, "text": "Omitted floor"
        })
        .to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let omitted = json(response).await?;
    std::fs::remove_file(&floor_file)?;
    assert_eq!(
        json(
            call(
                &app,
                "GET",
                "/atlas/private-markers",
                Some(&token),
                None,
                ""
            )
            .await?
        )
        .await?["markers"],
        serde_json::json!([omitted])
    );
    browser_check(&pool, &app, directory.path(), &token).await?;
    let omitted_id = omitted["id"].as_str().ok_or("missing omitted marker id")?;
    assert_eq!(
        call(
            &app,
            "DELETE",
            &format!("/atlas/private-markers/{omitted_id}"),
            Some(&token),
            Some(&csrf),
            ""
        )
        .await?
        .status(),
        StatusCode::NO_CONTENT
    );
    sqlx::query("UPDATE world_entities SET data=$1 WHERE version_id=$2 AND kind='Creature' AND key='visible'")
        .bind(serde_json::json!({"definition":{"names":{"pl":"Wilk","en":"Wolf"}}}))
        .bind(version).execute(&pool).await?;
    let localized = |lang: &'static str| {
        let uri = format!("{path}&lang={lang}");
        let app = &app;
        async move { json(call(app, "GET", &uri, None, None, "").await?).await }
    };
    let (pl, en) = tokio::join!(localized("pl"), localized("en"));
    let pl = pl?;
    assert_eq!(pl[0]["name"], "Wilk");
    assert_eq!(en?[0]["name"], "Wolf");
    assert_eq!(pl, localized("pl").await?);
    assert!(pl[0].get("thumbnail").is_none());
    assert_eq!(pl.as_array().ok_or("points")?.len(), 2);
    assert_eq!(
        call(&app, "GET", &format!("{path}&lang=xx"), None, None, "")
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    sqlx::query("UPDATE world_entities SET data='{}' WHERE version_id=$1 AND kind='Creature' AND key='visible'")
        .bind(version).execute(&pool).await?;
    let same_commit = publish_test_map(&pool, directory.path()).await?;
    assert_ne!(same_commit, version);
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
            "respawn_ms": null,
            "wiki_link": false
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
    let receipts = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM atlas_removed_marker_receipts WHERE account_id=$1",
        )
        .bind(second)
        .fetch_one(&pool)
    };
    assert_eq!(receipts().await?, 1);
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(second)
        .execute(&pool)
        .await?;
    let closure: Uuid = sqlx::query_scalar(
        "INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at)
         VALUES ($1,now()-interval '40 days',now()-interval '39 days',now()-interval '35 days') RETURNING id",
    )
    .bind(second)
    .fetch_one(&pool)
    .await?;
    let disposed: bool = sqlx::query_scalar("SELECT platform_dispose_account_private_records($1)")
        .bind(closure)
        .fetch_one(&pool)
        .await?;
    assert!(disposed);
    assert_eq!(receipts().await?, 0);
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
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

struct BrowserWikiLinks;

impl crate::web::WikiLinks for BrowserWikiLinks {
    fn visible_keys<'a>(
        &'a self,
        _lang: &'a str,
        _version: Uuid,
        kind: &'a str,
        keys: &'a [&'a str],
    ) -> std::pin::Pin<Box<dyn Future<Output = std::collections::HashSet<String>> + Send + 'a>>
    {
        Box::pin(async move {
            keys.iter()
                .filter(|&&key| kind == "creatures" && key == "visible")
                .map(|&key| key.to_owned())
                .collect()
        })
    }
}

/// Optional real-browser qualification, using the same PostgreSQL fixture and HTTP handlers.
async fn browser_check(
    pool: &PgPool,
    app: &Router,
    directory: &std::path::Path,
    token: &str,
) -> TestResult {
    use oteryn_playerdata::places;

    let Ok(node) = std::env::var("PORTAL_ATLAS_BROWSER_NODE") else {
        return Ok(());
    };
    sqlx::query("UPDATE web_sessions SET idle_expires_at=now()+interval '1 hour'")
        .execute(pool)
        .await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    // An enabled Places page redirects guests to the sign-in page mounted below.
    let mut registry = oteryn_ui::Registry::default();
    registry.login = true;
    let places = places::router(places::PlacesStore::new(
        pool.clone(),
        places::Flags {
            aggregate: true,
            ingest: false,
        },
        std::sync::Arc::new(places::UnresolvedSource),
    ))
    .route_layer(middleware::from_fn_with_state(
        oteryn_web::chrome::Shell {
            registry,
            sessions: oteryn_web::session::SessionLayer::new(pool.clone()),
        },
        oteryn_web::chrome::middleware,
    ))
    .route(
        "/en/login",
        axum::routing::get(|| async { axum::response::Html("<main><h1>Sign in</h1></main>") }),
    );
    let app = app
        .clone()
        .merge(crate::web::router(crate::web::Viewer {
            enabled: true,
            directory: directory.into(),
            world: WorldStore::new(pool.clone(), WorldOptions { enabled: true }),
        }))
        .merge(places)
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
        .layer(middleware::from_fn(
            |mut request: axum::extract::Request, next: middleware::Next| async move {
                if request.headers().contains_key("x-atlas-test-wiki") {
                    request
                        .extensions_mut()
                        .insert(std::sync::Arc::new(BrowserWikiLinks)
                            as std::sync::Arc<dyn crate::web::WikiLinks>);
                }
                next.run(request).await
            },
        ))
        .layer(middleware::from_fn(viewer_policy));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let token = token.to_owned();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(node)
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/src/spawns_browser.cjs"
            ))
            .arg(origin)
            .arg(token)
            .output()
    })
    .await??;
    server.abort();
    eprintln!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "browser check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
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
    let app = router_with_directory(pool.clone(), true, true, directory.path().into(), false);
    let account = Uuid::now_v7();
    let token = "a".repeat(64);
    let csrf = "c".repeat(64);
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES ($1,$2,'test-only','active','en')").bind(account).bind(format!("{account}@example.invalid")).execute(&pool).await?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,id,'test',$3,now()+interval '1 hour',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$2").bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account).bind(&csrf).execute(&pool).await?;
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
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn postgres_annotation_writes_roll_back_if_session_revoked_during_row_wait() -> TestResult {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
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
    let app = router_with_directory(pool.clone(), true, true, directory.path().into(), false);
    let account = Uuid::now_v7();
    let csrf = "c".repeat(64);
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES ($1,$2,'test-only','active','en')").bind(account).bind(format!("{account}@example.invalid")).execute(&pool).await?;

    let marker: Uuid = sqlx::query_scalar("INSERT INTO atlas_private_markers(account_id,x,y,floor,label,world_version_id) VALUES($1,100,200,7,'Existing marker',$2) RETURNING id")
        .bind(account).bind(version).fetch_one(&pool).await?;
    let delete_path = format!("/atlas/private-markers/{marker}");
    let body = serde_json::json!({
        "version": version, "x": 100, "y": 200, "floor": 7,
        "text": "A location to review"
    })
    .to_string();
    for (method, path, expected, count_sql, before, after) in [
        (
            "POST",
            "/atlas/private-markers",
            StatusCode::CREATED,
            "SELECT count(*) FROM atlas_private_markers",
            1,
            2,
        ),
        (
            "POST",
            "/atlas/map-reports",
            StatusCode::CREATED,
            "SELECT count(*) FROM atlas_map_reports",
            0,
            1,
        ),
        (
            "DELETE",
            delete_path.as_str(),
            StatusCode::NO_CONTENT,
            "SELECT count(*) FROM atlas_private_markers",
            2,
            1,
        ),
    ] {
        for revoked in [true, false] {
            let token = Uuid::now_v7().simple().to_string().repeat(2);
            let session_hash = Sha256::digest(token.as_bytes()).to_vec();
            sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,id,'test',$3,now()+interval '1 hour',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$2")
                .bind(&session_hash).bind(account).bind(&csrf).execute(&pool).await?;
            let mut blocker = pool.begin().await?;
            let pid: i32 =
                sqlx::query_scalar("SELECT pg_backend_pid() FROM accounts WHERE id=$1 FOR UPDATE")
                    .bind(account)
                    .fetch_one(&mut *blocker)
                    .await?;
            let request = call(&app, method, path, Some(&token), Some(&csrf), &body);
            let release = async {
                tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    loop {
                        let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))")
                            .bind(pid).fetch_one(&pool).await?;
                        if waiting { return Ok::<_, sqlx::Error>(()); }
                        tokio::task::yield_now().await;
                    }
                }).await??;
                if revoked {
                    sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
                        .bind(session_hash)
                        .execute(&pool)
                        .await?;
                }
                blocker.rollback().await?;
                Ok::<_, Box<dyn std::error::Error>>(())
            };
            let (response, released) = tokio::join!(request, release);
            released?;
            assert_eq!(
                response?.status(),
                if revoked {
                    StatusCode::FORBIDDEN
                } else {
                    expected
                },
                "{method} {path}"
            );
            let count: i64 = sqlx::query_scalar(count_sql).fetch_one(&pool).await?;
            assert_eq!(
                count,
                if revoked { before } else { after },
                "{method} {path}"
            );
        }
    }
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    Ok(())
}
