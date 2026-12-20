use super::*;
use crate::store::{Permissions, Snapshot, partitions, snapshot, source_event};
use sqlx::postgres::PgPoolOptions;
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
struct Public(bool);
impl Visibility for Public {
    fn permissions(&self, _: Uuid) -> Permissions {
        Permissions {
            visible: self.0,
            deaths: self.0,
            ..Permissions::default()
        }
    }
}
impl http::Policy for Public {
    fn available(&self) -> bool {
        true
    }
}
#[tokio::test]
async fn world_postgres_observations_privacy_and_gaps() -> Result {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping world PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let schema = format!("world_test_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&db)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
        .execute(&db)
        .await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261105210000_t65_statistics.sql"
    ))
    .execute(&db)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261117230011_r9_sta.sql"
    ))
    .execute(&db)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261115120019_fix_a2-l8_projection_conflicts.sql"
    ))
    .execute(&db)
    .await?;
    let date = Date::from_calendar_date(2026, time::Month::November, 1)?;
    let end = date.next_day().ok_or("date")?;
    let world = Uuid::now_v7();
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261105190000_t25_world_registry.sql"
    ))
    .execute(&db)
    .await?;
    sqlx::query("INSERT INTO world_status(id,name) VALUES($1,'Observation World')")
        .bind(world)
        .execute(&db)
        .await?;
    let id = Uuid::now_v7();
    let mut tx = db.begin().await?;
    partitions(&mut tx, date).await?;
    snapshot(
        &mut tx,
        &Snapshot {
            character_ref: id,
            day: date,
            level: 42,
            experience: None,
            skills: None,
            achievement_points: None,
            minutes_online: None,
            name: "Public".into(),
            world,
            guild: None,
            observed_at: 1,
        },
    )
    .await?;
    source_event(&mut tx, id, date, "death", "one", &serde_json::json!({})).await?;
    source_event(&mut tx, id, date, "death", "one", &serde_json::json!({})).await?;
    tx.commit().await?;
    let config = Config { enabled: true };
    let report = read(&db, config, world, date, end, &Public(true))
        .await
        .map_err(|e| format!("{e:?}"))?;
    assert_eq!(report.days[0].levels.get(&42), Some(&1));
    assert_eq!(report.days[0].deaths, Some(1));
    assert_eq!(report.days[1].deaths, None);
    assert!(report.online.is_none());
    let hidden = read(&db, config, world, date, end, &Public(false))
        .await
        .map_err(|e| format!("{e:?}"))?;
    assert!(
        hidden
            .days
            .iter()
            .all(|d| d.levels.is_empty() && d.deaths.is_none())
    );
    assert_eq!(
        read(&db, config, world, end, date, &Public(true))
            .await
            .err(),
        Some(Error::BadInput)
    );
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    for lang in ["pl", "en"] {
        let app = http::router::<()>(db.clone(), config, std::sync::Arc::new(Public(true)));
        let uri = format!("/{lang}/stats/world?world={world}&start=2026-11-01&end=2026-11-02");
        let response = app
            .oneshot(Request::builder().uri(uri).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "private, no-store");
        let body = axum::body::to_bytes(response.into_body(), 65536).await?;
        let body = std::str::from_utf8(&body)?;
        assert!(body.contains(&format!("lang=\"{lang}\"")));
        assert!(body.contains("42"));
        assert!(body.contains(if lang == "en" {
            "Monster and boss deaths (UTC day)"
        } else {
            "Zgony potworów i bossów (dzień UTC)"
        }));
        assert!(!body.contains(&id.to_string()));
    }
    oteryn_db::test_support::drop_fixture_schema(&db, &schema).await?;
    Ok(())
}
#[tokio::test]
async fn routes_disabled_bad_input_and_privacy_unavailable() -> Result {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let db = PgPool::connect_lazy("postgres://unused@localhost:1/unused")?;
    let request = |uri: &str| Request::builder().uri(uri).body(Body::empty());
    let disabled = http::router::<()>(
        db.clone(),
        Config::default(),
        std::sync::Arc::new(Public(true)),
    );
    assert_eq!(
        disabled
            .oneshot(request("/en/stats/world")?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let enabled = http::router::<()>(
        db.clone(),
        Config { enabled: true },
        std::sync::Arc::new(Public(true)),
    );
    assert_eq!(
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            enabled.oneshot(request("/en/stats/world?world=bad")?)
        )
        .await??
        .status(),
        StatusCode::BAD_REQUEST
    );
    let future = format!(
        "/en/stats/world?world={}&start=2099-01-01&end=2099-01-01",
        Uuid::now_v7()
    );
    assert_eq!(
        http::router::<()>(
            db.clone(),
            Config { enabled: true },
            std::sync::Arc::new(Unavailable)
        )
        .oneshot(request(&future)?)
        .await?
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        read(
            &db,
            Config::default(),
            Uuid::now_v7(),
            Date::MIN,
            Date::MAX,
            &Public(true)
        )
        .await
        .err(),
        Some(Error::Disabled)
    );
    Ok(())
}

struct Unavailable;
impl Visibility for Unavailable {
    fn permissions(&self, _: Uuid) -> Permissions {
        Permissions::default()
    }
}
impl http::Policy for Unavailable {
    fn available(&self) -> bool {
        false
    }
}
#[tokio::test]
async fn missing_privacy_is_localized_unavailable() -> Result {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let db = PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(100))
        .connect_lazy("postgres://unused@localhost:1/unused")?;
    let app = http::router::<()>(
        db,
        Config { enabled: true },
        std::sync::Arc::new(Unavailable),
    );
    let uri = format!(
        "/en/stats/world?world={}&start=2026-11-01&end=2026-11-02",
        Uuid::now_v7()
    );
    let response = app
        .oneshot(Request::builder().uri(uri).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(response.into_body(), 65536).await?;
    assert!(std::str::from_utf8(&body)?.contains("Unavailable"));
    Ok(())
}

#[tokio::test]
async fn registered_world_picker_works_without_privacy_metrics() -> Result {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED picker PostgreSQL test: PORTAL_TEST_DATABASE_URL unset");
        return Ok(());
    };
    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let schema = format!("picker_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&db)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
        .execute(&db)
        .await?;
    oteryn_db::migrate(&db).await?;
    let config = Config { enabled: true };
    let world = Uuid::now_v7();
    for lang in ["pl", "en"] {
        let app = http::router::<()>(db.clone(), config, std::sync::Arc::new(Unavailable));
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/{lang}/stats/world"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["cache-control"], "private, no-store");
    }
    sqlx::query("INSERT INTO world_status(id,name) VALUES($1,$2)")
        .bind(world)
        .bind("Registered <World>")
        .execute(&db)
        .await?;
    for lang in ["pl", "en"] {
        for suffix in ["", "?"] {
            let app = http::router::<()>(db.clone(), config, std::sync::Arc::new(Unavailable));
            let response = app
                .oneshot(
                    Request::builder()
                        .uri(format!("/{lang}/stats/world{suffix}"))
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["cache-control"], "private, no-store");
            let body = to_bytes(response.into_body(), 65536).await?;
            let body = std::str::from_utf8(&body)?;
            assert!(body.contains("name=\"world\""));
            assert!(body.contains("name=\"start\""));
            assert!(body.contains("name=\"end\""));
            assert!(body.contains(&world.to_string()));
            assert!(body.contains("Registered &#60;World&#62;"));
        }
        let app = http::router::<()>(db.clone(), config, std::sync::Arc::new(Unavailable));
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/{lang}/stats/world?world={world}&start=2026-11-01&end=2026-11-02"
                    ))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
    for (suffix, expected) in [
        (String::new(), StatusCode::OK),
        (
            format!("?world={world}&start=2026-11-01&end=2026-11-02"),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        let response = http::router::<()>(db.clone(), config, std::sync::Arc::new(Unavailable))
            .oneshot(
                Request::builder()
                    .uri(format!("/stats/world{suffix}"))
                    .header("accept-language", "en")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), expected);
        let body = to_bytes(response.into_body(), 65536).await?;
        assert!(std::str::from_utf8(&body)?.contains("<html lang=\"en\" data-theme=\"dark\">"));
    }
    oteryn_db::test_support::drop_fixture_schema(&db, &schema).await?;
    Ok(())
}

struct KillCoverage {
    epoch: &'static str,
    start: i64,
    through: i64,
}

impl crate::online::CoveragePolicy for KillCoverage {
    fn coverage(
        &self,
        family: crate::online::Family,
    ) -> std::result::Result<crate::online::Coverage, crate::online::Error> {
        assert_eq!(family, crate::online::Family::WorldDailyKills);
        Ok(crate::online::Coverage {
            epoch: self.epoch.into(),
            start: self.start,
            through: self.through,
        })
    }
}

#[tokio::test]
async fn qualified_daily_kills_render_with_utc_coverage_and_freshness() -> Result {
    use crate::online::{self, Family, Receipt};
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use std::sync::Arc;
    use time::{Duration, OffsetDateTime};
    use tower::ServiceExt;

    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        return Ok(());
    };
    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let schema = format!("world_kills_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&db)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
        .execute(&db)
        .await?;
    oteryn_db::migrate(&db).await?;
    let world = Uuid::now_v7();
    sqlx::query("INSERT INTO world_status(id,name) VALUES($1,'Qualification World')")
        .bind(world)
        .execute(&db)
        .await?;

    let now = OffsetDateTime::now_utc();
    let start = now.date() - Duration::days(2);
    let day = start.midnight().assume_utc().unix_timestamp();
    let today = now.date().midnight().assume_utc().unix_timestamp();
    let at = now.unix_timestamp();
    let authority = "oteryn:game:qualification";
    let feed = online::Config {
        enabled: true,
        world_totals_enabled: true,
        source_authority: authority.into(),
        ..online::Config::default()
    };
    let publication = |day: i64, monsters: u64, bosses: u64, complete: bool| {
        let end = day + 86400;
        format!(
            r#"{{"contract_version":2,"operation":"PublishWorldDailyKillsV2","source_authority":"{authority}","world_id":"{world}","day_start":"{day}","projection_epoch":"1","projection_revision":"1","source_observed_at":"{at}","days":[{{"day_end":"{end}","monsters_killed":"{monsters}","bosses_killed":"{bosses}","complete":{complete}}}]}}"#
        )
    };
    for data in [
        publication(day, 12345, 0, true),
        publication(today, 34, 2, false),
    ] {
        assert!(matches!(
            online::ingest(
                &db,
                &feed,
                Some(Family::WorldDailyKills),
                data.as_bytes(),
                at
            )
            .await,
            Ok(Receipt::Accepted)
        ));
    }
    let watermark = format!(
        r#"{{"contract_version":2,"operation":"PublishPublicProjectionWatermarkV2","source_authority":"{authority}","family":"world_daily_kills","projection_epoch":"1","complete_through":"{at}","observed_at":"{at}"}}"#
    );
    assert!(matches!(
        online::ingest(&db, &feed, None, watermark.as_bytes(), at).await,
        Ok(Receipt::Accepted)
    ));

    let app = http::router_with_kills::<()>(
        db.clone(),
        Config { enabled: true },
        Arc::new(Unavailable),
        Some(http::KillFeed {
            config: feed,
            coverage: Arc::new(KillCoverage {
                epoch: "1",
                start: day,
                through: at,
            }),
        }),
    );
    let path = format!(
        "/en/stats/world?world={world}&start={start}&end={}",
        now.date()
    );
    let request = |path: &str| Request::get(path).body(Body::empty());
    let response = app.clone().oneshot(request(&path)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    let body = String::from_utf8(to_bytes(response.into_body(), 60_000).await?.to_vec())?;
    assert!(body.contains("<dd>12345</dd>"));
    assert!(body.contains("<dd>0</dd>"));
    assert!(body.contains("<dd>34</dd>"));
    assert!(body.contains("<p>Complete</p>"));
    assert!(body.contains("<p>Provisional</p>"));
    assert_eq!(body.matches("<dd>").count(), 4);

    let unknown = path.replace(&world.to_string(), &Uuid::now_v7().to_string());
    assert_eq!(
        app.clone().oneshot(request(&unknown)?).await?.status(),
        StatusCode::BAD_REQUEST
    );
    sqlx::query("UPDATE stats_v2_watermarks SET complete_through=$1")
        .bind(at - 31)
        .execute(&db)
        .await?;
    let response = app.oneshot(request(&path)?).await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = String::from_utf8(to_bytes(response.into_body(), 60_000).await?.to_vec())?;
    assert!(body.contains("Unavailable"));
    assert!(!body.contains("<dd>"));
    oteryn_db::test_support::drop_fixture_schema(&db, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn configured_world_cohort_requires_current_privacy_and_projection_evidence() -> Result {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED configured world cohort PostgreSQL test");
        return Ok(());
    };
    const AUTHORITY: &str = "oteryn:game:cohort";
    const OWNERSHIP: &str = "oteryn:game:cohort-ownership";
    const CHILD: &str = "OTERYN_WORLD_COHORT_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "world::tests::configured_world_cohort_requires_current_privacy_and_projection_evidence",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("APP_ENV", "testing")
            .env("OTERYN_ENV", "testing")
            .env("PORTAL_WORLD_STATS_ENABLED", "true")
            .env("PORTAL_PUBLIC_PROJECTIONS_ENABLED", "true")
            .env("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY", AUTHORITY)
            .env("OTERYN_CHARACTER_PROFILES_ENABLED", "true")
            .env("OTERYN_LCFA_ENABLED", "true")
            .env("OTERYN_LCFA_SOURCE_AUTHORITY", OWNERSHIP)
            .env_remove("PORTAL_STAGING_SAMPLE_DATA")
            .status()?;
        assert!(status.success());
        return Ok(());
    }

    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let schema = format!("world_cohort_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&db)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
        .execute(&db)
        .await?;
    oteryn_db::migrate(&db).await?;
    let world = Uuid::now_v7();
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    let now = time::OffsetDateTime::now_utc();
    let day = now.date().previous_day().ok_or("previous day")?;
    let observed = day.midnight().assume_utc().unix_timestamp();
    let fresh = now.unix_timestamp();
    sqlx::query("INSERT INTO world_status(id,name) VALUES($1,'Cohort World')")
        .bind(world)
        .execute(&db)
        .await?;
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'cohort@example.invalid','test','active','en',now())")
        .bind(account).execute(&db).await?;
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority=$1,complete_through=$2,observed_at=$2 WHERE id=1")
        .bind(OWNERSHIP).bind(fresh).execute(&db).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,$2,'1','1',$3,$4)")
        .bind(account).bind(OWNERSHIP).bind(fresh).bind([0_u8; 32].as_slice()).execute(&db).await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Cohort Character','AVAILABLE')")
        .bind(account).bind(character).bind(world).execute(&db).await?;
    sqlx::query(
        "INSERT INTO character_profiles(account_id,character_id,hidden,show_deaths) VALUES($1,$2,false,true)",
    )
    .bind(account)
    .bind(character)
    .execute(&db)
    .await?;
    sqlx::query("UPDATE public_projection_state SET highest_epoch=1 WHERE id=1")
        .execute(&db)
        .await?;
    sqlx::query("INSERT INTO public_snapshots(family,subject,is_watermark,epoch,version,watermark,payload) VALUES ('character_profile','',true,1,1,$1,$2),('character_profile',$3,false,1,1,$4,$5)")
        .bind(fresh)
        .bind(serde_json::json!({"source_authority": AUTHORITY}))
        .bind(character.to_string())
        .bind(observed)
        .bind(serde_json::json!({"source_authority": AUTHORITY, "profile": [{
            "world_id": world, "name": "Cohort Character", "level": "4242", "guild": []
        }]}))
        .execute(&db).await?;
    sqlx::query("INSERT INTO public_deaths_v2_watermark(id,authority,epoch,complete_through) VALUES(1,$1,1,$2)")
        .bind(AUTHORITY).bind(fresh).execute(&db).await?;
    sqlx::query("INSERT INTO public_deaths_v2(subject,authority,epoch,revision,digest,deaths,observed) VALUES($1,$2,1,1,$3,$4,$5)")
        .bind(character.to_string()).bind(AUTHORITY).bind([0_u8; 32].as_slice())
        .bind(serde_json::json!([{
            "death_occurrence_id": Uuid::now_v7(), "occurred_at": (observed + 1).to_string(),
            "level": "4242", "pvp": false, "killers": []
        }]))
        .bind(fresh).execute(&db).await?;
    let job = crate::worker::StatisticsJob {
        pool: db.clone(),
        enabled: true,
    };
    assert_eq!(job.run().await?, 2);

    let app = http::configured_router::<()>(db.clone());
    let path = format!("/en/stats/world?world={world}&start={day}&end={day}");
    let report = || async {
        let response = app
            .clone()
            .oneshot(Request::get(&path).body(Body::empty())?)
            .await?;
        assert_eq!(response.headers()["cache-control"], "private, no-store");
        let status = response.status();
        let body = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        Ok::<_, Box<dyn std::error::Error>>((status, body))
    };
    let (status, body) = report().await?;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Level 4242: Characters 1"));
    let deaths = |body: &str, value| {
        body.contains(&format!(
            "<h3>Daily deaths of characters observed in this world</h3><p>{value}</p>"
        ))
    };
    assert!(deaths(&body, "1"));
    assert!(body.contains("<h2>Online history</h2><p>Unavailable</p>"));
    assert!(!body.contains("<dd>"));
    assert!(!body.contains("Cohort Character"));
    assert!(!body.contains(&character.to_string()));

    sqlx::query("UPDATE character_profiles SET show_deaths=false")
        .execute(&db)
        .await?;
    let (_, body) = report().await?;
    assert!(body.contains("Level 4242: Characters 1"));
    assert!(deaths(&body, "Unavailable"));
    sqlx::query("UPDATE character_profiles SET show_deaths=true")
        .execute(&db)
        .await?;

    sqlx::query("UPDATE public_deaths_v2 SET deaths='[]',revision=2")
        .execute(&db)
        .await?;
    // The new retained set takes effect before the worker refreshes its copy.
    assert!(deaths(&report().await?.1, "0"));

    sqlx::query("UPDATE public_deaths_v2_watermark SET complete_through=complete_through-60")
        .execute(&db)
        .await?;
    assert!(deaths(&report().await?.1, "Unavailable"));

    sqlx::query("UPDATE public_deaths_v2_watermark SET complete_through=$1")
        .bind(fresh)
        .execute(&db)
        .await?;
    sqlx::query("INSERT INTO public_projection_conflicts VALUES('character_deaths',$1,1,2)")
        .bind(character.to_string())
        .execute(&db)
        .await?;
    assert!(deaths(&report().await?.1, "Unavailable"));
    sqlx::query("DELETE FROM public_projection_conflicts")
        .execute(&db)
        .await?;
    sqlx::query("DELETE FROM public_deaths_v2")
        .execute(&db)
        .await?;
    let (status, body) = report().await?;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Level 4242: Characters 1"));
    assert!(deaths(&body, "Unavailable"));

    sqlx::query("UPDATE character_profiles SET hidden=true")
        .execute(&db)
        .await?;
    let (status, body) = report().await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!body.contains("Level 4242"));
    sqlx::query("UPDATE character_profiles SET hidden=false")
        .execute(&db)
        .await?;
    sqlx::query("UPDATE public_snapshots SET watermark=watermark-60 WHERE is_watermark")
        .execute(&db)
        .await?;
    assert_eq!(report().await?.0, StatusCode::SERVICE_UNAVAILABLE);
    sqlx::query("UPDATE public_snapshots SET watermark=$1 WHERE is_watermark")
        .bind(fresh)
        .execute(&db)
        .await?;
    sqlx::query("UPDATE account_character_feed SET complete_through=complete_through-120")
        .execute(&db)
        .await?;
    assert_eq!(report().await?.0, StatusCode::SERVICE_UNAVAILABLE);

    oteryn_db::test_support::drop_fixture_schema(&db, &schema).await?;
    Ok(())
}
