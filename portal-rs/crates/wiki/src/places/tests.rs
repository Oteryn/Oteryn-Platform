#![allow(clippy::unwrap_used)]
use super::*;
#[test]
fn success_refusal_and_bad_input() {
    let card = Card {
        key: "place:cave".into(),
        title: "Cave".into(),
        purpose: Purpose::Hunt,
        level: 20,
        party_size: 1,
        experience_per_hour: Some(100),
        profit_per_hour: Some(-10),
        points: None,
        completion_seconds: None,
        editorial_summary: "<script>".into(),
    };
    assert_eq!(
        select(vec![card.clone()], &Filters::default())
            .unwrap()
            .len(),
        1
    );
    assert!(
        select(
            vec![],
            &Filters {
                party: Some(3),
                ..Default::default()
            }
        )
        .is_err()
    );
    let rendered = Page {
        locale: "en".into(),
        text: Text::new("en").unwrap(),
        filters: Filters::default(),
        state: None,
        cards: vec![card],
    }
    .render()
    .unwrap();
    assert!(!rendered.contains("<script>"));
    assert!(Text::new("de").is_err());
}

#[derive(Debug)]
struct Empty;
impl PublicPlaces for Empty {
    fn cards<'a>(&'a self, _: &'a str) -> CardsFuture<'a> {
        Box::pin(async { Ok(vec![]) })
    }
}
#[tokio::test]
async fn http_success_disabled_and_invalid_filters() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;
    for (enabled, path, expected) in [
        (true, "/en/wiki/places", StatusCode::OK),
        (true, "/pl/wiki/places", StatusCode::OK),
        (false, "/en/wiki/places", StatusCode::SERVICE_UNAVAILABLE),
        (
            true,
            "/en/wiki/places?sort=invalid",
            StatusCode::BAD_REQUEST,
        ),
        (true, "/en/wiki/places?party=3", StatusCode::BAD_REQUEST),
        (true, "/de/wiki/places", StatusCode::NOT_FOUND),
    ] {
        let response = router(PlacesState {
            enabled,
            source: Arc::new(Empty),
        })
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::OK {
            let body = to_bytes(response.into_body(), 100_000).await.unwrap();
            assert!(
                String::from_utf8(body.to_vec())
                    .unwrap()
                    .contains("<main id=\"main\" class=\"op-stack wiki-places\">")
            );
        }
    }
}

#[test]
fn numeric_sort_keeps_missing_rates_last_and_filters_party() {
    fn card(key: &str, rate: Option<i64>, party: u8) -> Card {
        Card {
            key: key.into(),
            title: key.into(),
            purpose: Purpose::Hunt,
            level: 20,
            party_size: party,
            experience_per_hour: None,
            profit_per_hour: rate,
            points: None,
            completion_seconds: None,
            editorial_summary: String::new(),
        }
    }
    let filters = Filters {
        sort: Some("profit".into()),
        party: Some(1),
        purpose: None,
    };
    let result = select(
        vec![
            card("unknown", None, 1),
            card("negative", Some(-20), 1),
            card("positive", Some(100), 1),
            card("duo", Some(1000), 2),
        ],
        &filters,
    )
    .unwrap();
    assert_eq!(
        result.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(),
        vec!["positive", "negative", "unknown"]
    );
    assert!(select(vec![card("bad", Some(1), 3)], &Filters::default()).is_err());
}

#[tokio::test]
async fn enabled_without_qualified_source_still_denies() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let response = router(PlacesState {
        enabled: true,
        source: Arc::new(Unavailable),
    })
    .oneshot(
        Request::builder()
            .uri("/en/wiki/places")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["cache-control"], "private, no-store");
}

#[tokio::test]
async fn unavailable_page_preserves_filter_selection() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    let response = router(PlacesState {
        enabled: false,
        source: Arc::new(Unavailable),
    })
    .oneshot(
        Request::builder()
            .uri("/en/wiki/places?purpose=boss&party=4&sort=profit")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = to_bytes(response.into_body(), 100_000).await.unwrap();
    let html = std::str::from_utf8(&body).unwrap();
    for choice in ["boss", "4", "profit"] {
        assert!(html.contains(&format!("value=\"{choice}\" selected")));
    }
}

#[test]
fn postgres_bestiary_places_links_follow_configured_destination()
-> Result<(), Box<dyn std::error::Error>> {
    for (places, sample, world, environment, expected) in [
        ("false", "true", "true", "testing", "off"),
        ("true", "false", "true", "testing", "off"),
        ("true", "true", "false", "testing", "off"),
        ("true", "true", "true", "production", "off"),
        ("true", "true", "true", "testing", "on"),
    ] {
        assert!(
            std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "places::tests::bestiary_places_links_child",
                    "--nocapture",
                ])
                .env("PORTAL_WIKI_PLACES_ENABLED", places)
                .env("PORTAL_STAGING_SAMPLE_DATA", sample)
                .env("OTERYN_WORLD_ENABLED", world)
                .env_remove("PORTAL_WORLD_ENABLED")
                .env("OTERYN_ENV", environment)
                .env("TEST_WIKI_PLACES_LINKS", expected)
                .status()?
                .success(),
            "places={places}, sample={sample}, world={world}, environment={environment}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn bestiary_places_links_child() -> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
        middleware,
    };
    use oteryn_web::{chrome::Shell, session::SessionLayer};
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use tower::ServiceExt;

    let Ok(expected) = std::env::var("TEST_WIKI_PLACES_LINKS") else {
        return Ok(());
    };
    let available = expected == "on";
    let mut schema = None;
    let pool = if available {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIP qualified Wiki Places destination: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(());
        };
        let admin = sqlx::PgPool::connect(&url).await?;
        let name = format!("wiki_places_test_{}", uuid::Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {name}")))
            .execute(&admin)
            .await?;
        admin.close().await;
        let options = url
            .parse::<PgConnectOptions>()?
            .options([("search_path", name.as_str())]);
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        oteryn_db::migrate(&pool).await?;
        let version = uuid::Uuid::now_v7();
        sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES ($1,$2,'ready')")
            .bind(version)
            .bind("a".repeat(40))
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE world_active_version SET version_id=$1")
            .bind(version)
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES ($1,'HuntPlace','test-place',$2,true)")
            .bind(version)
            .bind(serde_json::json!({
                "purpose": "hunt", "level": 20, "party_size": 1,
                "title": {"en": "Test cave", "pl": "Jaskinia testowa"},
                "summary": {"en": "Sample place", "pl": "Miejsce testowe"}
            }))
            .execute(&pool).await?;
        sqlx::query(
            "INSERT INTO world_visibility(kind,key,allowed) VALUES ('HuntPlace','test-place',true)",
        )
        .execute(&pool)
        .await?;
        schema = Some(name);
        pool
    } else {
        PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?
    };
    let mut registry = oteryn_ui::Registry::default();
    registry.login = true;
    crate::navigation::register(&mut registry);
    let app = configured_with_catalog(pool.clone())
        .merge(oteryn_atlas::bestiary::web::configured_router(pool.clone()))
        .layer(middleware::from_fn_with_state(
            Shell {
                registry: registry.clone(),
                sessions: SessionLayer::new(pool.clone()),
            },
            oteryn_web::chrome::middleware,
        ));
    for (lang, title) in [("en", "Test cave"), ("pl", "Jaskinia testowa")] {
        let landing = format!("/{lang}/atlas/bestiary");
        let destination = format!("/{lang}/wiki/places");
        let response = app
            .clone()
            .oneshot(Request::get(&landing).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 100_000).await?;
        let html = std::str::from_utf8(&body)?;
        assert!(html.contains(&format!(r#"href="/{lang}/login""#)));
        let linked = html.contains(&format!(r#"href="{destination}""#));
        assert_eq!(linked, available, "{lang} Bestiary Places CTA");
        let chrome = registry.chrome(lang, &landing, oteryn_ui::Account::Anonymous);
        let (header, _) = oteryn_ui::shell_parts(&chrome).ok_or("shared shell")?;
        assert_eq!(
            header.contains(&format!(r#"href="{destination}""#)),
            available,
            "{lang} shared navigation"
        );
        let response = app
            .clone()
            .oneshot(Request::get(destination).body(Body::empty())?)
            .await?;
        assert_eq!(
            response.status(),
            if available {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            }
        );
        if available {
            let body = to_bytes(response.into_body(), 100_000).await?;
            assert!(std::str::from_utf8(&body)?.contains(title));
        }
    }
    if let Some(name) = schema {
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {name} CASCADE")))
            .execute(&pool)
            .await?;
    }
    pool.close().await;
    Ok(())
}
