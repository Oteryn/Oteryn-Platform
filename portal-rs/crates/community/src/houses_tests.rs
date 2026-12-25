#![allow(clippy::unwrap_used)]
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use oteryn_internal_api::{
    canonical,
    guard::{Binding, Identity, VerifiedClient},
};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;
const WORLD: &str = "01934f10-7c02-7001-805b-3b1122334401";
const HOUSE_KEY: &str = "oteryn:content.house.example_shop";

async fn register_world(db: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO world_status(id,name) VALUES ($1::uuid,'First World')")
        .bind(WORLD)
        .execute(db)
        .await?;
    Ok(())
}

// SOURCE: G-4 proposal house record, synthetic fixture adapted to task house-key rule.
fn snapshot(epoch: u64, revision: u64, house: &str) -> String {
    format!(
        r#"{{"contract_version":2,"operation":"PublishHouseV2","source_authority":"oteryn:game:primary","world_id":"{WORLD}","house_key":"oteryn:content.house.example_shop","projection_epoch":"{epoch}","projection_revision":"{revision}","source_observed_at":"{}","house":{house}}}"#,
        now().saturating_sub(1)
    )
}
const VACANT: &str = r#"[{"name":"Example Shop","kind":"shop","town":"example","size_sqm":"24","beds":"0","rent_gold":"5000","status":"VACANT"}]"#;
fn watermark(epoch: u64, complete: u64) -> String {
    format!(
        r#"{{"contract_version":2,"operation":"PublishPublicProjectionWatermarkV2","source_authority":"oteryn:game:primary","family":"house","projection_epoch":"{epoch}","complete_through":"{complete}","observed_at":"{}"}}"#,
        now()
    )
}
fn config(enabled: bool) -> Config {
    Config {
        ingest: crate::ingest::Config {
            enabled,
            source_authority: "oteryn:game:primary".into(),
        },
        serving_enabled: enabled,
    }
}
fn app(db: PgPool, enabled: bool) -> Router {
    router(
        db,
        Arc::new(
            IdentityMap::new(vec![Binding {
                identity: Identity::san("house-test").unwrap(),
                group: "game-public".into(),
            }])
            .unwrap(),
        ),
        Arc::new(DenyOwners),
        config(enabled),
    )
}
async fn send(app: Router, path: &str, body: String, peer: bool) -> Response {
    let mut request = Request::post(format!("/internal/v2/game-public/{path}"))
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    if peer {
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(
                Identity::san("house-test").unwrap(),
            ));
    }
    app.oneshot(request).await.unwrap()
}
async fn get(app: Router, path: &str) -> Response {
    app.oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

fn with_chrome(app: Router, db: PgPool, registry: oteryn_ui::Registry) -> Router {
    app.layer(axum::middleware::from_fn_with_state(
        oteryn_web::chrome::Shell {
            registry,
            sessions: oteryn_web::session::SessionLayer::new(db),
        },
        oteryn_web::chrome::middleware,
    ))
}

async fn browser_get(
    app: &Router,
    path: &str,
    status: StatusCode,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), status, "{path}");
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 100_000).await?.to_vec(),
    )?)
}

fn language_link<'a>(html: &'a str, lang: &str) -> &'a str {
    let (before, _) = html
        .split_once(&format!(r#"" lang="{lang}" hreflang="{lang}""#))
        .unwrap();
    before.rsplit_once(r#"href=""#).unwrap().1
}

#[tokio::test]
async fn postgres_house_language_switch_keeps_validated_world() -> TestResult {
    const SECOND: &str = "01934f10-7c02-7001-805b-3b1122334402";
    let d = crate::audit06_test_db::Database::new().await?;
    register_world(&d.db).await?;
    sqlx::query("INSERT INTO world_status(id,name) VALUES ($1::uuid,'Second World')")
        .bind(SECOND)
        .execute(&d.db)
        .await?;
    let app = with_chrome(
        app(d.db.clone(), true),
        d.db.clone(),
        oteryn_ui::Registry::default(),
    );
    let scoped = format!("/houses?world={WORLD}");
    let unavailable = browser_get(
        &app,
        &format!("/en{scoped}"),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await?;

    let raw = snapshot(1, 1, VACANT);
    let second = raw
        .replace(WORLD, SECOND)
        .replace("Example Shop", "Other Shop");
    for snapshot in [raw, second] {
        assert_eq!(
            send(app.clone(), "house", snapshot, true).await.status(),
            StatusCode::OK
        );
    }
    assert_eq!(
        send(app.clone(), "watermark", watermark(1, now()), true)
            .await
            .status(),
        StatusCode::OK
    );

    let detail = format!("/houses/{HOUSE_KEY}?world={WORLD}");
    for (lang, other) in [("en", "pl"), ("pl", "en")] {
        let listing = browser_get(&app, &format!("/{lang}{scoped}"), StatusCode::OK).await?;
        let switch = language_link(&listing, other);
        assert_eq!(switch, format!("/{other}{scoped}"));
        let translated = browser_get(&app, switch, StatusCode::OK).await?;
        assert!(translated.contains(&format!(r#"<html lang="{other}""#)));
        assert!(translated.contains(&format!(r#"value="{WORLD}" selected"#)));
        assert!(translated.contains("Example Shop"));
        assert!(!translated.contains("Other Shop"));
        assert!(translated.contains(&format!(r#"href="/{other}{detail}""#)));

        let house = browser_get(&app, &format!("/{other}{detail}"), StatusCode::OK).await?;
        let switch = language_link(&house, lang);
        assert_eq!(switch, format!("/{lang}{detail}"));
        let translated = browser_get(&app, switch, StatusCode::OK).await?;
        assert!(translated.contains("Example Shop"));
        assert!(!translated.contains("Other Shop"));
        assert!(translated.contains(&format!(r#"href="/{lang}{scoped}""#)));

        let unfiltered =
            browser_get(&app, &format!("/{lang}/houses?world="), StatusCode::OK).await?;
        assert_eq!(
            language_link(&unfiltered, other),
            format!("/{other}/houses")
        );
        assert!(unfiltered.contains("Other Shop"));
        for (world, status) in [
            ("invalid", StatusCode::BAD_REQUEST),
            (
                "01934f10-7c02-7001-805b-3b1122334403",
                StatusCode::NOT_FOUND,
            ),
        ] {
            let rejected =
                browser_get(&app, &format!("/{lang}/houses?world={world}"), status).await?;
            assert!(!language_link(&rejected, other).contains("?world="));
        }
    }
    let unprefixed = browser_get(&app, &scoped, StatusCode::OK).await?;
    assert_eq!(language_link(&unprefixed, "en"), format!("/en{scoped}"));
    assert_eq!(language_link(&unavailable, "pl"), format!("/pl{scoped}"));
    sqlx::query("DELETE FROM world_status WHERE id=$1::uuid")
        .bind(WORLD)
        .execute(&d.db)
        .await?;
    browser_get(
        &app,
        language_link(&unprefixed, "en"),
        StatusCode::NOT_FOUND,
    )
    .await?;
    d.close().await
}

#[tokio::test]
async fn postgres_house_language_switch_detail_requires_validated_world() -> TestResult {
    let d = crate::audit06_test_db::Database::new().await?;
    register_world(&d.db).await?;
    let app = with_chrome(
        app(d.db.clone(), true),
        d.db.clone(),
        oteryn_ui::Registry::default(),
    );
    let detail = format!("/houses/{HOUSE_KEY}?world={WORLD}");
    let unavailable = browser_get(
        &app,
        &format!("/en{detail}"),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await?;
    assert_eq!(language_link(&unavailable, "pl"), format!("/pl{detail}"));

    // Simulate an unavailable world catalogue independently of the house feed.
    sqlx::query("ALTER TABLE world_status RENAME TO unavailable_world_status")
        .execute(&d.db)
        .await?;
    for (lang, other) in [("en", "pl"), ("pl", "en")] {
        let unavailable = browser_get(
            &app,
            &format!("/{lang}{detail}"),
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await?;
        let switch = language_link(&unavailable, other);
        assert_eq!(switch, format!("/{other}/houses"));
        browser_get(&app, switch, StatusCode::SERVICE_UNAVAILABLE).await?;
    }
    d.close().await
}

#[tokio::test]
async fn postgres_house_language_switch_preserves_world_on_missing_detail() -> TestResult {
    let d = crate::audit06_test_db::Database::new().await?;
    register_world(&d.db).await?;
    let app = with_chrome(
        app(d.db.clone(), true),
        d.db.clone(),
        oteryn_ui::Registry::default(),
    );
    assert_eq!(
        send(app.clone(), "watermark", watermark(1, now()), true)
            .await
            .status(),
        StatusCode::OK
    );
    let detail = format!("/houses/{HOUSE_KEY}?world={WORLD}");
    for (lang, other) in [("en", "pl"), ("pl", "en")] {
        let unavailable =
            browser_get(&app, &format!("/{lang}{detail}"), StatusCode::NOT_FOUND).await?;
        let switch = language_link(&unavailable, other);
        assert_eq!(switch, format!("/{other}{detail}"));
        browser_get(&app, switch, StatusCode::NOT_FOUND).await?;
    }
    d.close().await
}

#[tokio::test]
async fn disabled_house_language_switch_leaves_the_catalogue() -> TestResult {
    const CASE: &str = "HOUSES_LANGUAGE_SWITCH_DISABLED_TEST";
    if std::env::var_os(CASE).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "houses::houses_tests::disabled_house_language_switch_leaves_the_catalogue",
            ])
            .env(CASE, "true")
            .env("OTERYN_ENV", "testing")
            .env("PORTAL_PUBLIC_PROJECTIONS_ENABLED", "true")
            .env("PORTAL_HOUSES_SERVING_ENABLED", "false")
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return Ok(());
    }

    let db = PgPool::connect_lazy("postgres://localhost/unused")?;
    let mut registry = oteryn_ui::Registry::default();
    crate::navigation::register(&mut registry);
    let home = || async {
        Html("<!doctype html><html><head></head><body><main>Home</main></body></html>")
    };
    let app = with_chrome(
        configured_router(db.clone())
            .route("/en/", axum::routing::get(home))
            .route("/pl/", axum::routing::get(home)),
        db,
        registry,
    );
    for (lang, other) in [("en", "pl"), ("pl", "en")] {
        for path in [
            format!("/houses?world={WORLD}"),
            format!("/houses/{HOUSE_KEY}?world={WORLD}"),
        ] {
            let disabled =
                browser_get(&app, &format!("/{lang}{path}"), StatusCode::NOT_FOUND).await?;
            let switch = language_link(&disabled, other);
            assert_eq!(switch, format!("/{other}/"));
            assert!(!disabled.contains(&format!(r#"href="/{lang}/houses"#)));
            let home = browser_get(&app, switch, StatusCode::OK).await?;
            assert!(home.contains(">Home</main>"));
            assert!(!home.contains(&format!(r#"href="/{other}/houses"#)));
        }
    }
    Ok(())
}
#[test]
fn schema_success_and_bad_input() {
    let raw = snapshot(1, 1, VACANT);
    let decode = |s: &str| canonical::decode(s.as_bytes(), 4096, 5).unwrap();
    assert!(houses_schema::validate(&decode(&raw), false, now()).is_ok());
    for bad in [
        raw.replace("example_shop", "example-shop"),
        raw.replace("\"beds\":\"0\"", "\"beds\":0"),
        raw.replace(
            "\"rent_gold\":\"5000\"",
            "\"rent_gold\":\"9223372036854775808\"",
        ),
        raw.replace("\"status\":\"VACANT\"", "\"status\":\"UNKNOWN\""),
        raw.replace("\"contract_version\":2", "\"contract_version\":1"),
        raw.replace("\"beds\":\"0\"", "\"beds\":\"00\""),
        raw.replace(
            "\"name\":\"Example Shop\"",
            "\"name\":\"Example Shop\",\"private\":true",
        ),
    ] {
        assert!(
            houses_schema::validate(&decode(&bad), false, now()).is_err(),
            "{bad}"
        );
    }
    assert!(houses_schema::validate(&decode(&watermark(1, now() + 2)), true, now()).is_err());
    assert!(
        houses_schema::validate(
            &decode(&watermark(1, now()).replace("\"house\"", "\"character_activity\"")),
            true,
            now()
        )
        .is_err()
    );
    for (en, title) in [(true, "Houses"), (false, "Domy")] {
        assert_eq!(label(en, "title"), title);
        assert!(!label(en, "VACANT").is_empty());
    }
}
#[tokio::test]
async fn routes_refuse_disabled_wrong_peer_and_bad_input() -> TestResult {
    let db = PgPool::connect_lazy("postgres://localhost/unused")?;
    assert_eq!(
        get(app(db.clone(), false), "/en/houses").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            app(db.clone(), false),
            "house",
            snapshot(1, 1, VACANT),
            true
        )
        .await
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        send(
            app(db.clone(), true),
            "house",
            snapshot(1, 1, VACANT),
            false
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(app(db.clone(), true), "house", watermark(1, now()), true)
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send(
            app(db.clone(), true),
            "watermark",
            snapshot(1, 1, VACANT),
            true
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send(app(db.clone(), true), "house", " ".repeat(2049), true)
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    for path in [
        "/en/houses?world=bad",
        "/en/houses?unknown=yes",
        "/en/houses/invalid",
        "/en/houses/oteryn:content.house.example_shop",
    ] {
        assert_eq!(
            get(app(db.clone(), true), path).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    Ok(())
}
#[tokio::test]
async fn postgres_ingest_presentation_privacy_freshness_and_fences() -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping houses PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let root = PgPool::connect(&url).await?;
    let schema = "houses_t24f_test";
    sqlx::query("DROP SCHEMA IF EXISTS houses_t24f_test CASCADE")
        .execute(&root)
        .await?;
    sqlx::query("CREATE SCHEMA houses_t24f_test")
        .execute(&root)
        .await?;
    let options = root
        .connect_options()
        .as_ref()
        .clone()
        .options([("search_path", schema)]);
    let db = PgPool::connect_with(options).await?;
    sqlx::raw_sql("CREATE TABLE community_privacy_revision(id integer PRIMARY KEY,revision bigint NOT NULL DEFAULT 0); INSERT INTO community_privacy_revision(id) VALUES(1)").execute(&db).await?;
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261105180000_t24_public_snapshots.sql"
    ))
    .execute(&db)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261115120019_fix_a2-l8_projection_conflicts.sql"
    ))
    .execute(&db)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261115110016_fix_w2a_ingest_budget.sql"
    ))
    .execute(&db)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261105231103_t24f_houses.sql"
    ))
    .execute(&db)
    .await?;
    sqlx::raw_sql(
        "CREATE TABLE world_status(id uuid PRIMARY KEY, name text NOT NULL);
         INSERT INTO world_status VALUES
          ('01934f10-7c02-7001-805b-3b1122334401','First World'),
          ('01934f10-7c02-7001-805b-3b1122334402','Second World');",
    )
    .execute(&db)
    .await?;
    assert_eq!(
        get(app(db.clone(), true), "/en/houses").await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let raw = snapshot(1, 1, VACANT);
    for _ in 0..2 {
        let response = send(app(db.clone(), true), "house", raw.clone(), true).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(response.into_body(), 4096).await?.as_ref(),
            b"{\"contract_version\":2,\"result\":\"accepted\"}"
        );
    }
    assert_eq!(
        send(
            app(db.clone(), true),
            "house",
            raw.replace("Example Shop", "Other Shop"),
            true
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        send(
            app(db.clone(), true),
            "watermark",
            watermark(1, now()),
            true
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    // Authoritative reconciliation is explicit fixture setup, never a retry.
    sqlx::query("DELETE FROM public_projection_conflicts WHERE family='house'")
        .execute(&db)
        .await?;

    assert_eq!(
        get(app(db.clone(), true), "/en/houses").await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        send(
            app(db.clone(), true),
            "watermark",
            watermark(1, now()),
            true
        )
        .await
        .status(),
        StatusCode::OK
    );
    let foreign = "01934f10-7c02-7001-805b-3b1122334402";
    let response = get(app(db.clone(), true), &format!("/en/houses?world={WORLD}")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let scoped = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(scoped.contains("First World"));
    assert!(scoped.contains("Vacant"));
    let foreign_detail = format!("/en/houses/oteryn:content.house.example_shop?world={foreign}");
    assert_eq!(
        get(app(db.clone(), true), &foreign_detail).await.status(),
        StatusCode::NOT_FOUND
    );
    let response = get(app(db.clone(), true), "/en/houses").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Example Shop"));
    assert!(html.contains("Vacant"));
    assert!(html.contains("viewport"));
    sqlx::query("DELETE FROM world_status WHERE id=$1::uuid")
        .bind(WORLD)
        .execute(&db)
        .await?;
    let response = get(app(db.clone(), true), "/en/houses").await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(!html.contains("Example Shop"));
    register_world(&db).await?;
    let detail = format!("/en/houses/oteryn:content.house.example_shop?world={WORLD}");
    assert_eq!(
        get(app(db.clone(), true), &detail).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        get(
            app(db.clone(), true),
            &detail.replace("example_shop", "missing")
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    let owned=VACANT.replace("\"status\":\"VACANT\"","\"status\":\"OWNED\",\"owner_kind\":\"CHARACTER\",\"owner_name\":\"Private Owner\",\"paid_until\":\"1799999999\"");
    assert_eq!(
        send(app(db.clone(), true), "house", snapshot(1, 2, &owned), true)
            .await
            .status(),
        StatusCode::OK
    );
    let html = String::from_utf8(
        to_bytes(get(app(db.clone(), true), &detail).await.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(!html.contains("Private Owner"));
    assert!(!html.contains("1799999999"));
    assert!(html.contains("Occupancy unavailable"));
    struct PublicOwner;
    impl OwnerVisibility for PublicOwner {
        fn visible<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            Box::pin(async { true })
        }
    }
    let public_app = router(
        db.clone(),
        Arc::new(IdentityMap::default()),
        Arc::new(PublicOwner),
        config(true),
    );
    let public_html = String::from_utf8(
        to_bytes(get(public_app, &detail).await.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(public_html.contains("Private Owner"));
    assert!(public_html.contains("Paid until (UTC)"));

    assert_eq!(
        send(app(db.clone(), true), "house", snapshot(1, 3, "[]"), true)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        get(app(db.clone(), true), &detail).await.status(),
        StatusCode::NOT_FOUND
    );
    let old = send(app(db.clone(), true), "house", raw, true).await;
    assert!(
        String::from_utf8(to_bytes(old.into_body(), 4096).await?.to_vec())?.contains("superseded")
    );
    sqlx::query("UPDATE public_houses_v2_watermark SET complete_through=$1")
        .bind(now() as i64 - 31)
        .execute(&db)
        .await?;
    assert_eq!(
        get(app(db.clone(), true), &detail).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        send(app(db.clone(), true), "house", snapshot(2, 1, VACANT), true)
            .await
            .status(),
        StatusCode::OK
    );
    assert!(
        crate::ingest::latest(&db, "house", "anything")
            .await?
            .is_none()
    );
    assert_eq!(
        get(app(db.clone(), true), &detail).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    send(
        app(db.clone(), true),
        "watermark",
        watermark(2, now()),
        true,
    )
    .await;
    assert_eq!(
        get(app(db.clone(), true), &detail).await.status(),
        StatusCode::OK
    );
    // A v1 epoch raise fences v2 too; no old-generation fallback.
    sqlx::query("UPDATE public_projection_state SET highest_epoch=3 WHERE id=1")
        .execute(&db)
        .await?;
    assert_eq!(
        get(app(db.clone(), true), &detail).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        send(
            app(db.clone(), true),
            "watermark",
            watermark(3, now()),
            true
        )
        .await
        .status(),
        StatusCode::OK
    );
    let response = get(app(db.clone(), true), "/en/houses").await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains(&label(true, "empty")));
    db.close().await;
    sqlx::query("DROP SCHEMA houses_t24f_test CASCADE")
        .execute(&root)
        .await?;
    eprintln!("houses: 1 PostgreSQL integration test ran");
    Ok(())
}

#[tokio::test]
async fn audit06_house_replay_observation_and_bounded_detail() -> TestResult {
    let d = crate::audit06_test_db::Database::new().await?;
    register_world(&d.db).await?;
    let a = app(d.db.clone(), true);
    let raw = snapshot(1, 1, VACANT);
    assert_eq!(
        send(a.clone(), "house", raw.clone(), true).await.status(),
        StatusCode::OK
    );
    let before: (i64, serde_json::Value) =
        sqlx::query_as("SELECT observed,payload FROM public_houses_v2")
            .fetch_one(&d.db)
            .await?;
    let replay = raw.replace(
        &format!("\"source_observed_at\":\"{}\"", before.0),
        &format!("\"source_observed_at\":\"{}\"", before.0 - 1),
    );
    assert_eq!(
        send(a.clone(), "house", replay.clone(), true)
            .await
            .status(),
        StatusCode::OK
    );
    let after: (i64, serde_json::Value) =
        sqlx::query_as("SELECT observed,payload FROM public_houses_v2")
            .fetch_one(&d.db)
            .await?;
    assert_eq!(before, after);
    assert_eq!(
        send(
            a.clone(),
            "house",
            replay.replace("Example Shop", "Changed"),
            true
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        send(a.clone(), "watermark", watermark(1, now()), true)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    // Authoritative reconciliation is explicit fixture setup, never a retry.
    sqlx::query("DELETE FROM public_projection_conflicts WHERE family='house'")
        .execute(&d.db)
        .await?;

    assert_eq!(
        send(a.clone(), "watermark", watermark(1, now()), true)
            .await
            .status(),
        StatusCode::OK
    );
    // Invalid unrelated bodies expose any accidental full-catalogue processing.
    sqlx::query("INSERT INTO public_houses_v2(subject,source_authority,epoch,revision,observed,payload) SELECT 'unrelated:'||i,'oteryn:game:primary',1,1,$1,jsonb_build_object('world_id','other','house_key',i::text,'house',jsonb_build_array(jsonb_build_object('status','OWNED'))) FROM generate_series(1,10000) i").bind(i64::try_from(now())?).execute(&d.db).await?;
    let with_chrome = a.clone().layer(axum::middleware::from_fn_with_state(
        oteryn_web::chrome::Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: oteryn_web::session::SessionLayer::new(d.db.clone()),
        },
        oteryn_web::chrome::middleware,
    ));
    let detail = format!("/houses/oteryn:content.house.example_shop?world={WORLD}");
    for (lang, other) in [("en", "pl"), ("pl", "en")] {
        let response = get(with_chrome.clone(), &format!("/{lang}{detail}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = to_bytes(response.into_body(), 100_000).await?;
        assert!(std::str::from_utf8(&html)?.contains(&format!(
            r#"href="/{other}{detail}" lang="{other}" hreflang="{other}""#
        )));
    }
    let response = get(a.clone(), "/en/houses/oteryn:content.house.example_shop").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        response
            .extensions()
            .get::<oteryn_web::chrome::AlternateUrl>()
            .is_none()
    );
    // Unregistered Worlds are excluded in SQL: they neither fill nor break the page.
    sqlx::query("UPDATE public_houses_v2 SET observed=$1 WHERE subject LIKE 'unrelated:%'")
        .bind(before.0)
        .execute(&d.db)
        .await?;
    let response = get(a, "/en/houses").await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert_eq!(html.matches("<article").count(), 1);
    assert!(html.contains("Example Shop"));
    assert!(!html.contains(r#"rel="next""#));
    d.close().await
}

#[tokio::test]
async fn audit06_house_same_epoch_suppression_during_privacy() -> TestResult {
    struct Suppress(PgPool);
    impl OwnerVisibility for Suppress {
        fn visible<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            Box::pin(async {
                sqlx::query("UPDATE public_houses_v2 SET payload=jsonb_set(payload,'{house}','[]'),revision=revision+1").execute(&self.0).await.unwrap();
                true
            })
        }
    }
    let d = crate::audit06_test_db::Database::new().await?;
    register_world(&d.db).await?;
    let owned=VACANT.replace("\"status\":\"VACANT\"","\"status\":\"OWNED\",\"owner_kind\":\"CHARACTER\",\"owner_name\":\"Private Owner\",\"paid_until\":\"1799999999\"");
    let raw = snapshot(1, 1, &owned);
    let a = app(d.db.clone(), true);
    assert_eq!(
        send(a.clone(), "house", raw, true).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        send(a, "watermark", watermark(1, now()), true)
            .await
            .status(),
        StatusCode::OK
    );
    let a = router(
        d.db.clone(),
        Arc::new(IdentityMap::default()),
        Arc::new(Suppress(d.db.clone())),
        config(true),
    );
    let response = get(a, "/en/houses").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        !String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?
            .contains("Private Owner")
    );
    d.close().await
}

#[tokio::test]
async fn w3_c06_002_house_conflict_during_privacy() -> TestResult {
    struct Suppress(PgPool);
    impl OwnerVisibility for Suppress {
        fn visible<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            Box::pin(async {
                assert_eq!(
                    send(
                        app(self.0.clone(), true),
                        "house",
                        snapshot(1, 1, VACANT),
                        true
                    )
                    .await
                    .status(),
                    StatusCode::CONFLICT
                );
                true
            })
        }
    }
    let started = std::time::Instant::now();
    let d = crate::audit06_test_db::Database::new().await?;
    register_world(&d.db).await?;
    let owned=VACANT.replace("\"status\":\"VACANT\"","\"status\":\"OWNED\",\"owner_kind\":\"CHARACTER\",\"owner_name\":\"Private Owner\",\"paid_until\":\"1799999999\"");
    let raw = snapshot(1, 1, &owned);
    let a = app(d.db.clone(), true);
    assert_eq!(
        send(a.clone(), "house", raw, true).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        send(a, "watermark", watermark(1, now()), true)
            .await
            .status(),
        StatusCode::OK
    );
    let a = router(
        d.db.clone(),
        Arc::new(IdentityMap::default()),
        Arc::new(Suppress(d.db.clone())),
        config(true),
    );
    let response = get(a, "/en/houses").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        !String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?
            .contains("Private Owner")
    );
    d.close().await?;
    eprintln!(
        "w3_c06_002_house_conflict_during_privacy {:?}",
        started.elapsed()
    );
    Ok(())
}

const SECOND_WORLD: &str = "01934f10-7c02-7001-805b-3b1122334402";
const CITY: &str = "oteryn:content.area.city.liberty_bay";

/// Seeds valid vacant houses named `House 00001..` directly in the current epoch.
async fn seed_houses(db: &PgPool, world: &str, count: usize) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO public_houses_v2(subject,source_authority,epoch,revision,observed,payload) SELECT $1||':'||k,'oteryn:game:primary',1,1,0,jsonb_build_object('world_id',$1,'house_key',k,'house',jsonb_build_array(jsonb_build_object('name','House '||lpad(i::text,5,'0'),'kind','shop','town',$3::text,'size_sqm','24','beds','0','rent_gold','5000','status','VACANT'))) FROM generate_series(1,$2) i CROSS JOIN LATERAL (SELECT 'oteryn:content.house.h'||lpad(i::text,5,'0') AS k) keys")
        .bind(world)
        .bind(i32::try_from(count).unwrap_or(i32::MAX))
        .bind(CITY)
        .execute(db)
        .await?;
    Ok(())
}

/// Opens epoch 1 through the guarded route, so rows can be seeded under it.
async fn open_feed(a: &Router) {
    assert_eq!(
        send(a.clone(), "watermark", watermark(1, now()), true)
            .await
            .status(),
        StatusCode::OK
    );
}

async fn refresh(db: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    sqlx::query("UPDATE public_houses_v2_watermark SET complete_through=$1")
        .bind(i64::try_from(now())?)
        .execute(db)
        .await?;
    Ok(())
}

async fn listing(a: &Router, path: &str) -> Result<String, Box<dyn std::error::Error>> {
    let response = get(a.clone(), path).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 1_000_000).await?.to_vec(),
    )?)
}

/// `(world, key)` of every house on a rendered listing, in page order.
fn listed(html: &str, lang: &str) -> Vec<(String, String)> {
    html.split(&format!(r#"href="/{lang}/houses/"#))
        .skip(1)
        .filter_map(|part| {
            let (key, rest) = part.split_once("?world=")?;
            let (world, _) = rest.split_once('"')?;
            Some((world.to_owned(), key.to_owned()))
        })
        .collect()
}

fn pager(html: &str, rel: &str) -> Option<String> {
    let (_, rest) = html.split_once(&format!(r#"rel="{rel}" href=""#))?;
    let (href, _) = rest.split_once('"')?;
    Some(href.replace("&#38;", "&").replace("&amp;", "&"))
}

/// Follows `rel="next"` from `start` and returns every page's houses.
async fn walk(
    a: &Router,
    db: &PgPool,
    lang: &str,
    start: &str,
) -> Result<Vec<Vec<(String, String)>>, Box<dyn std::error::Error>> {
    let mut pages = vec![];
    let mut next = Some(start.to_owned());
    while let Some(path) = next {
        refresh(db).await?;
        let html = listing(a, &path).await?;
        assert_eq!(pager(&html, "prev").is_some(), !pages.is_empty(), "{path}");
        pages.push(listed(&html, lang));
        next = pager(&html, "next");
    }
    Ok(pages)
}

fn expected(world: &str, count: usize) -> Vec<(String, String)> {
    (1..=count)
        .map(|i| (world.to_owned(), format!("oteryn:content.house.h{i:05}")))
        .collect()
}

#[tokio::test]
async fn postgres_house_listing_pages_a_whole_world_once() -> TestResult {
    const HOUSES: usize = 995;
    let d = crate::audit06_test_db::Database::new().await?;
    register_world(&d.db).await?;
    let a = app(d.db.clone(), true);
    open_feed(&a).await;
    seed_houses(&d.db, WORLD, HOUSES).await?;
    for lang in ["en", "pl"] {
        let pages = walk(&a, &d.db, lang, &format!("/{lang}/houses")).await?;
        assert_eq!(pages.len(), HOUSES.div_ceil(PAGE_SIZE));
        assert_eq!(pages[0].len(), PAGE_SIZE);
        assert_eq!(pages.concat(), expected(WORLD, HOUSES));
    }
    // The observed bound covers rows outside the requested page too.
    sqlx::query("UPDATE public_houses_v2 SET observed=$1 WHERE payload->>'house_key'=$2")
        .bind(i64::try_from(now())? + 3600)
        .bind(format!("oteryn:content.house.h{HOUSES:05}"))
        .execute(&d.db)
        .await?;
    refresh(&d.db).await?;
    assert_eq!(
        get(a, "/en/houses").await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    d.close().await
}

#[tokio::test]
async fn postgres_house_listing_world_filter_and_pages() -> TestResult {
    const UNREGISTERED: &str = "01934f10-7c02-7001-805b-3b1122334403";
    let count = PAGE_SIZE + 10;
    let d = crate::audit06_test_db::Database::new().await?;
    register_world(&d.db).await?;
    sqlx::query("INSERT INTO world_status(id,name) VALUES ($1::uuid,'Second World')")
        .bind(SECOND_WORLD)
        .execute(&d.db)
        .await?;
    let a = app(d.db.clone(), true);
    open_feed(&a).await;
    // Unregistered rows share the names, so they would interleave with every page.
    for world in [WORLD, SECOND_WORLD, UNREGISTERED] {
        seed_houses(&d.db, world, count).await?;
    }

    let all = walk(&a, &d.db, "en", "/en/houses").await?;
    assert!(all[..all.len() - 1].iter().all(|p| p.len() == PAGE_SIZE));
    let by_name_then_world: Vec<_> = expected(WORLD, count)
        .into_iter()
        .zip(expected(SECOND_WORLD, count))
        .flat_map(|(first, second)| [first, second])
        .collect();
    assert_eq!(all.concat(), by_name_then_world);

    let scoped = format!("/en/houses?world={SECOND_WORLD}");
    let pages = walk(&a, &d.db, "en", &scoped).await?;
    assert_eq!(pages[0].len(), PAGE_SIZE);
    assert_eq!(pages.concat(), expected(SECOND_WORLD, count));

    refresh(&d.db).await?;
    let first = listing(&a, &scoped).await?;
    assert_eq!(
        pager(&first, "next"),
        Some(format!("/en/houses?page=2&world={SECOND_WORLD}"))
    );
    let out_of_range = listing(&a, &format!("{scoped}&page=9")).await?;
    assert!(out_of_range.contains(&label(true, "empty")));
    assert!(listed(&out_of_range, "en").is_empty());
    assert_eq!(pager(&out_of_range, "next"), None);
    assert_eq!(
        pager(&out_of_range, "prev"),
        Some(format!("/en/houses?page=8&world={SECOND_WORLD}"))
    );

    let chrome = with_chrome(a, d.db.clone(), oteryn_ui::Registry::default());
    refresh(&d.db).await?;
    for (path, other) in [
        (
            format!("/en/houses?page=2&world={SECOND_WORLD}"),
            format!("/pl/houses?world={SECOND_WORLD}&page=2"),
        ),
        ("/en/houses?page=2".into(), "/pl/houses?page=2".into()),
    ] {
        let html = browser_get(&chrome, &path, StatusCode::OK).await?;
        let switch = language_link(&html, "pl")
            .replace("&#38;", "&")
            .replace("&amp;", "&");
        assert_eq!(switch, other);
    }
    d.close().await
}

#[tokio::test]
async fn house_listing_refuses_bad_page() -> TestResult {
    let db = PgPool::connect_lazy("postgres://localhost/unused")?;
    for page in ["0", "-1", "x", "", "1000001"] {
        assert_eq!(
            get(app(db.clone(), true), &format!("/en/houses?page={page}"))
                .await
                .status(),
            StatusCode::BAD_REQUEST,
            "{page}"
        );
    }
    Ok(())
}

#[test]
fn town_label_reads_area_keys_and_keeps_other_values() {
    assert_eq!(town_label(CITY), "Liberty Bay");
    assert_eq!(town_label("oteryn:content.area.region.krailos"), "Krailos");
    assert_eq!(
        town_label("oteryn:content.area.subregion.cobra_bastion"),
        "Cobra Bastion"
    );
    for raw in [
        "example",
        "oteryn:content.area.city.",
        "oteryn:content.area.city.liberty__bay",
        "oteryn:content.area.city.port.hope",
        "oteryn:content.area.region.",
        "oteryn:content.area.island.liberty_bay",
    ] {
        assert_eq!(town_label(raw), raw);
    }
}

#[tokio::test]
async fn postgres_house_town_names_follow_published_world_content() -> TestResult {
    let d = town_fixture().await?;
    let keys = [STORED.to_owned(), NAMED.to_owned()];
    let names = town_names(&d.db, &keys).await;
    assert_eq!(names.get(NAMED).map(String::as_str), Some("Newhaven"));
    assert_eq!(
        names.get(STORED).map(String::as_str),
        Some("Ab'Dendriel City")
    );
    sqlx::query("UPDATE world_visibility SET allowed=false WHERE kind='Town' AND key=$1")
        .bind(TOWN)
        .execute(&d.db)
        .await?;
    assert_eq!(town_names(&d.db, &keys).await.get(NAMED), None);

    // The page shows a readable town rather than the raw key.
    register_world(&d.db).await?;
    let a = app(d.db.clone(), true);
    open_feed(&a).await;
    seed_houses(&d.db, WORLD, 1).await?;
    refresh(&d.db).await?;
    let html = listing(&a, "/en/houses").await?;
    assert!(html.contains("<dd>Liberty Bay</dd>"));
    assert!(!html.contains(CITY));
    d.close().await
}

const STORED: &str = "oteryn:content.area.city.ab_dendriel";
const NAMED: &str = "oteryn:content.area.subregion.island_port";
const TOWN: &str = "oteryn:town.newhaven";
async fn town_fixture() -> crate::audit06_test_db::Result<crate::audit06_test_db::Database> {
    let d = crate::audit06_test_db::Database::new().await?;
    let version = "01934f10-7c02-7001-805b-3b1122334499";
    sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES ($1::uuid,repeat('a',40),'ready')")
        .bind(version)
        .execute(&d.db)
        .await?;
    sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES ($1::uuid,'Area',$2,jsonb_build_object('name','Ab''Dendriel'),true)")
        .bind(version)
        .bind(STORED)
        .execute(&d.db)
        .await?;
    sqlx::query("UPDATE world_active_version SET version_id=$1::uuid")
        .bind(version)
        .execute(&d.db)
        .await?;
    let keys = [STORED.to_owned()];
    // Absence from the allow list means hidden.
    assert!(town_names(&d.db, &keys).await.is_empty());
    sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES ('Area',$1,true)")
        .bind(STORED)
        .execute(&d.db)
        .await?;
    assert_eq!(
        town_names(&d.db, &keys)
            .await
            .get(STORED)
            .map(String::as_str),
        Some("Ab'Dendriel")
    );

    // A town of the published Game catalogue names its area, once allowed. Its key and
    // the area's slug need not match the name.

    let snapshot = format!("sha256:{}", "b".repeat(64));
    let catalog = "01934f10-7c02-7001-805b-3b1122334498";
    sqlx::query("INSERT INTO world_catalog_candidates(snapshot_id,artifact_sha256,source_revision,authority_epoch,ruleset_id,content_profile_id,artifact) VALUES($1,repeat('b',64),repeat('b',40),'epoch','ruleset','profile','x')")
        .bind(&snapshot)
        .execute(&d.db)
        .await?;
    sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES ($1::uuid,repeat('b',40),'ready')")
        .bind(catalog)
        .execute(&d.db)
        .await?;
    sqlx::query("INSERT INTO world_catalog_versions(snapshot_id,version_id,capabilities) VALUES($1,$2::uuid,ARRAY['town'])")
        .bind(&snapshot)
        .bind(catalog)
        .execute(&d.db)
        .await?;
    for (key, area, name) in [
        (TOWN, NAMED, "Newhaven"),
        ("oteryn:town.ab_dendriel", STORED, "Ab'Dendriel City"),
    ] {
        sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES ($1::uuid,'Town',$2,jsonb_build_object('area_key',$3::text,'name',$4::text),true)")
            .bind(catalog)
            .bind(key)
            .bind(area)
            .bind(name)
            .execute(&d.db)
            .await?;
    }
    let keys = [STORED.to_owned(), NAMED.to_owned()];
    sqlx::query("INSERT INTO world_visibility(kind,key,allowed) SELECT 'Town',key,true FROM world_entities WHERE kind='Town'")
        .execute(&d.db)
        .await?;
    // Stored but not the published catalogue.
    let names = town_names(&d.db, &keys).await;
    assert_eq!(names.get(NAMED), None);
    assert_eq!(names.get(STORED).map(String::as_str), Some("Ab'Dendriel"));
    sqlx::query("UPDATE world_catalog_publication SET snapshot_id=$1 WHERE singleton")
        .bind(&snapshot)
        .execute(&d.db)
        .await?;

    Ok(d)
}

#[tokio::test]
async fn postgres_house_town_priority_and_key_order() -> TestResult {
    let d = town_fixture().await?;
    sqlx::query(
        "INSERT INTO world_entities(version_id,kind,key,data,publishable)
        SELECT version_id,kind,'oteryn:town.a',data || jsonb_build_object('name','First'),true
        FROM world_entities WHERE key='oteryn:town.ab_dendriel'",
    )
    .execute(&d.db)
    .await?;
    sqlx::query(
        "INSERT INTO world_visibility(kind,key,allowed) VALUES ('Town','oteryn:town.a',true)",
    )
    .execute(&d.db)
    .await?;
    let keys = [STORED.to_owned(), STORED.to_owned()];
    for _ in 0..2 {
        let names = town_names(&d.db, &keys).await;
        assert_eq!(names.len(), 1);
        assert_eq!(names[STORED], "First");
    }
    d.close().await
}

#[tokio::test]
async fn postgres_house_world_outage_links() -> TestResult {
    let d = crate::audit06_test_db::Database::new().await?;
    let a = app(d.db.clone(), true);
    let key = "oteryn:content.house.h00001";
    let detail = format!("/en/houses/{key}?world={WORLD}");
    assert_eq!(
        get(a.clone(), &detail).await.status(),
        StatusCode::NOT_FOUND
    );
    sqlx::query("ALTER TABLE world_status RENAME TO unavailable_worlds")
        .execute(&d.db)
        .await?;
    for (path, alternate, link) in [
        (
            detail,
            format!("/pl/houses/{key}?world={WORLD}"),
            format!("/en/houses?world={WORLD}"),
        ),
        (
            format!("/pl/houses?page=3&world={WORLD}"),
            format!("/en/houses?world={WORLD}&page=3"),
            format!("/pl/houses?page=2&world={WORLD}"),
        ),
    ] {
        let r = get(a.clone(), &path).await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            r.extensions()
                .get::<AlternateUrl>()
                .ok_or("missing alternate")?
                .0,
            alternate
        );
        let html = String::from_utf8(to_bytes(r.into_body(), 100000).await?.to_vec())?;
        assert!(
            html.replace("&#38;", "&")
                .replace("&amp;", "&")
                .contains(&link)
        );
    }
    d.close().await
}

#[tokio::test]
async fn postgres_house_filtered_pages() -> TestResult {
    let d = crate::audit06_test_db::Database::new().await?;
    register_world(&d.db).await?;
    let a = app(d.db.clone(), true);
    open_feed(&a).await;
    seed_houses(&d.db, WORLD, 301).await?;
    let filters = "town=~city.liberty_bay&min_size=24&max_size=24&availability=VACANT";
    let path = format!("/en/houses?{filters}");
    let pages = walk(&a, &d.db, "en", &path).await?;
    assert_eq!(pages.concat(), expected(WORLD, 301));
    let first = listing(&a, &path).await?;
    let next = pager(&first, "next").ok_or("missing cursor link")?;
    assert!(next.contains(filters) && next.contains("cursor=n"));
    let second = listing(&a, &next).await?;
    let back = pager(&second, "prev").ok_or("missing previous page")?;
    assert_eq!(listed(&listing(&a, &back).await?, "en"), pages[0]);
    let response = get(a.clone(), &next).await;
    let alternate = &response
        .extensions()
        .get::<AlternateUrl>()
        .ok_or("missing alternate")?
        .0;
    assert_eq!(listed(&listing(&a, alternate).await?, "pl"), pages[1]);
    assert_eq!(
        get(a.clone(), "/en/houses?cursor=bad").await.status(),
        StatusCode::BAD_REQUEST
    );
    let (world, key) = &pages[1][0];
    let detail = listing(&a, &format!("/pl/houses/{key}?world={world}")).await?;
    assert!(detail.contains("House 00051"));
    for filter in [
        "town=elsewhere",
        "min_size=25",
        "max_size=23",
        "availability=AUCTION",
    ] {
        assert!(listed(&listing(&a, &format!("/pl/houses?{filter}")).await?, "pl").is_empty());
    }
    let (one, two) = tokio::join!(listing(&a, &path), listing(&a, &path));
    assert_eq!(one?, two?);
    sqlx::query("UPDATE public_houses_v2_watermark SET complete_through=0")
        .execute(&d.db)
        .await?;
    assert_eq!(
        get(a, &path).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    d.close().await
}

#[test]
fn house_filter_bounds() {
    for q in [
        "town=bad%26",
        "min_size=0",
        "max_size=-1",
        "min_size=5&max_size=4",
        "availability=OWNED",
        "cursor=bad",
    ] {
        assert!(!serde_urlencoded::from_str::<Query>(q).is_ok_and(|q| q.valid()));
    }
}
