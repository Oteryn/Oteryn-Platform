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
    annotation_replays_survive_concurrency_and_publication_switch(
        &pool,
        directory.path(),
        version,
        second,
        &other,
        &csrf,
    )
    .await?;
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
    if std::env::var_os("PORTAL_ATLAS_BROWSER_NODE").is_some() {
        // Leave exactly one quota slot for the browser's lost-response report.
        sqlx::query(
            "UPDATE atlas_map_reports SET created_at=now()-interval '25 hours' WHERE id=(
            SELECT id FROM atlas_map_reports WHERE account_id=$1 ORDER BY id LIMIT 1)",
        )
        .bind(first)
        .execute(&pool)
        .await?;
        browser_check(&pool, &app, directory.path(), &token).await?;
        let browser_report_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM atlas_map_reports WHERE account_id=$1 AND description='Browser report after a lost response.'",
        ).bind(first).fetch_one(&pool).await?;
        assert_eq!(browser_report_count, 1);
    }
    let same_commit = publish_test_map(&pool, directory.path()).await?;
    assert_ne!(same_commit, version);
    assert_eq!(
        call(&app, "GET", &path, None, None, "").await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let viewer = crate::web::router(crate::web::Viewer {
        enabled: true,
        directory: directory.path().into(),
        world: WorldStore::new(pool.clone(), WorldOptions { enabled: true }),
    });
    for lang in ["pl", "en"] {
        for path in [
            format!("/{lang}/atlas?x=164&y=200&z=7&zoom=0"),
            format!("/{lang}/atlas/7/164/200?zoom=0"),
        ] {
            let pinned = format!("{path}&version={version}");
            assert_eq!(
                call(&viewer, "GET", &pinned, None, None, "")
                    .await?
                    .status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
            assert_eq!(
                call(&viewer, "GET", &path, None, None, "").await?.status(),
                StatusCode::OK
            );
        }
    }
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
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(second)
        .execute(&pool)
        .await?;
    let termination: Uuid = sqlx::query_scalar(
        "INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at)
         VALUES($1,now()-interval '33 days',now()-interval '31 days',now()-interval '31 days')
         RETURNING id",
    )
    .bind(second)
    .fetch_one(&pool)
    .await?;
    let disposed: bool = sqlx::query_scalar("SELECT platform_dispose_account($1)")
        .bind(termination)
        .fetch_one(&pool)
        .await?;
    assert!(disposed);
    let receipt_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM atlas_submission_receipts WHERE account_id=$1")
            .bind(second)
            .fetch_one(&pool)
            .await?;
    assert_eq!(receipt_count, 0);
    let report_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM atlas_map_reports WHERE account_id=$1")
            .bind(second)
            .fetch_one(&pool)
            .await?;
    assert_eq!(report_count, 0);
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    Ok(())
}

async fn annotation_replays_survive_concurrency_and_publication_switch(
    pool: &PgPool,
    directory: &std::path::Path,
    version: Uuid,
    account: Uuid,
    token: &str,
    csrf: &str,
) -> TestResult {
    let app = router_with_directory(pool.clone(), true, true, directory.into());
    let guest = "d".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at)
         VALUES ($1,'test',$2,now()+interval '1 hour',now()+interval '1 day')",
    ).bind(Sha256::digest(guest.as_bytes()).to_vec()).bind(csrf).execute(pool).await?;
    let key = Uuid::now_v7();
    let mut input = serde_json::json!({
        "version": version, "request_key": key,
        "x": 100, "y": 200, "floor": 7, "text": "A replay-safe annotation"
    });
    let original = input.to_string();
    let marker_path = "/atlas/private-markers";
    let report_path = "/atlas/map-reports";
    let send = async |path: &str, body: &str| {
        call(&app, "POST", path, Some(token), Some(csrf), body).await
    };
    for path in [marker_path, report_path] {
        let (first, second) = tokio::join!(send(path, &original), send(path, &original));
        let (first, second) = (first?, second?);
        assert_eq!(first.status(), StatusCode::CREATED);
        assert_eq!(second.status(), StatusCode::CREATED);
        if path == marker_path {
            assert_eq!(json(first).await?, json(second).await?);
        }
        assert_eq!(
            call(&app, "POST", path, Some(&guest), Some(csrf), &original)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(&app, "POST", path, Some(token), None, &original)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        input["x"] = 101.into();
        assert_eq!(
            send(path, &input.to_string()).await?.status(),
            StatusCode::CONFLICT
        );
        input["x"] = 100.into();
    }
    let marker_rows: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM atlas_private_markers WHERE account_id=$1")
            .bind(account)
            .fetch_all(pool)
            .await?;
    let report_rows: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM atlas_map_reports WHERE account_id=$1")
            .bind(account)
            .fetch_all(pool)
            .await?;
    assert_eq!(marker_rows.len(), 1);
    assert_eq!(report_rows.len(), 1);

    let failed_key = Uuid::now_v7();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE atlas_submission_receipts ADD CONSTRAINT simulate_failure CHECK (request_key <> '{failed_key}')"
    ))).execute(pool).await?;
    input["request_key"] = failed_key.to_string().into();
    assert_eq!(
        send(report_path, &input.to_string()).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let after_failure: i64 =
        sqlx::query_scalar("SELECT count(*) FROM atlas_map_reports WHERE account_id=$1")
            .bind(account)
            .fetch_one(pool)
            .await?;
    assert_eq!(after_failure, 1);
    sqlx::query("ALTER TABLE atlas_submission_receipts DROP CONSTRAINT simulate_failure")
        .execute(pool)
        .await?;
    assert_eq!(
        send(report_path, &input.to_string()).await?.status(),
        StatusCode::CREATED
    );

    let replacement = publish_test_map(pool, directory).await?;
    assert_ne!(replacement, version);
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(pool)
        .await?;
    let restarted_pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(schema)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with(pool.connect_options().as_ref().clone())
        .await?;
    let restarted = router_with_directory(restarted_pool.clone(), true, true, directory.into());
    for path in [marker_path, report_path] {
        let replay = call(&restarted, "POST", path, Some(token), Some(csrf), &original).await?;
        assert_eq!(replay.status(), StatusCode::CREATED);
        if path == marker_path {
            assert_eq!(json(replay).await?["id"], marker_rows[0].to_string());
        }
    }
    assert_eq!(
        call(
            &restarted,
            "DELETE",
            &format!("{marker_path}/{}", marker_rows[0]),
            Some(token),
            Some(csrf),
            ""
        )
        .await?
        .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        send(marker_path, &original).await?.status(),
        StatusCode::GONE
    );
    let reports: i64 =
        sqlx::query_scalar("SELECT count(*) FROM atlas_map_reports WHERE account_id=$1")
            .bind(account)
            .fetch_one(pool)
            .await?;
    assert_eq!(reports, 2);

    sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
        .bind(version)
        .execute(pool)
        .await?;
    assert_eq!(
        send(marker_path, &original).await?.status(),
        StatusCode::GONE
    );
    restarted_pool.close().await;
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
) -> TestResult {
    let Ok(node) = std::env::var("PORTAL_ATLAS_BROWSER_NODE") else {
        return Ok(());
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
