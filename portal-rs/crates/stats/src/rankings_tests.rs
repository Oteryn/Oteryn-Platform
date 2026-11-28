#![allow(clippy::unwrap_used)]
use super::*;
use crate::store::{self, Snapshot};
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
#[derive(Clone)]
struct Catalog(Vec<Character>);
impl PublicCatalog for Catalog {
    fn characters(&self, _: Kind) -> CatalogFuture<'_> {
        Box::pin(async { Ok(self.0.clone()) })
    }
}
async fn database() -> Result<Option<PgPool>> {
    let Some(db) = database_schema().await? else {
        return Ok(None);
    };
    for migration in [
        include_str!("../../../migrations/20261105210000_t65_statistics.sql"),
        include_str!("../../../migrations/20261117230011_r9_sta.sql"),
    ] {
        sqlx::raw_sql(migration).execute(&db).await?;
    }
    Ok(Some(db))
}
async fn database_schema() -> Result<Option<PgPool>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping rankings PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(None);
    };
    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let schema = format!("rankings_test_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&db)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
        .execute(&db)
        .await?;
    Ok(Some(db))
}
async fn dispose(db: PgPool) -> Result {
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&db)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&db)
        .await?;
    db.close().await;
    Ok(())
}
fn character() -> Character {
    Character {
        id: Uuid::now_v7(),
        name: "<Public>".into(),
        world: Uuid::now_v7(),
        world_name: "Public world".into(),
        vocation: 2,
        pvp: Pvp::Optional,
        created: Some(Date::from_calendar_date(2020, time::Month::November, 5).unwrap()),
    }
}
fn state(db: PgPool, chars: Vec<Character>) -> Rankings {
    Rankings {
        db,
        enabled: true,
        catalog: Arc::new(Catalog(chars)),
    }
}
fn today() -> Date {
    Date::from_calendar_date(2026, time::Month::November, 5).unwrap()
}
async fn seed(db: &PgPool, c: &Character, day: Date, exp: Option<&str>) -> Result {
    let mut tx = db.begin().await?;
    store::partitions(&mut tx, day).await?;
    store::snapshot(
        &mut tx,
        &Snapshot {
            character_ref: c.id,
            day,
            level: 10,
            experience: exp.map(str::to_string),
            skills: None,
            achievement_points: None,
            minutes_online: None,
            name: c.name.clone(),
            world: c.world,
            guild: None,
            observed_at: 1,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}
fn filters() -> Filters {
    Filters {
        page: 1,
        ..Default::default()
    }
}
#[tokio::test]
async fn postgres_experience_windows_records_privacy_and_filters() -> Result {
    let Some(db) = database().await? else {
        return Ok(());
    };
    let a = character();
    let hidden = character();
    let end = today().previous_day().unwrap();
    for c in [&a, &hidden] {
        for (days, value) in [(30, "10"), (7, "20"), (1, "30"), (0, "100")] {
            seed(&db, c, end - time::Duration::days(days), Some(value)).await?;
        }
    }
    let s = state(db.clone(), vec![a.clone()]);
    for (kind, gain) in [
        (Kind::Yesterday, "70"),
        (Kind::Week, "80"),
        (Kind::Month, "90"),
        (Kind::Record, "70"),
    ] {
        let r = s.load(kind, today(), &filters()).await.unwrap();
        assert_eq!(r.total, 1);
        assert_eq!(r.rows[0].value, gain);
        assert_eq!(r.rows[0].character.id, a.id);
    }
    let f = Filters {
        world: Some(a.world),
        vocation: Some(2),
        pvp: Some(Pvp::Optional),
        ..filters()
    };
    assert_eq!(s.load(Kind::Week, today(), &f).await.unwrap().total, 1);
    assert_eq!(
        s.load(
            Kind::Week,
            today(),
            &Filters {
                pvp: Some(Pvp::Open),
                ..filters()
            }
        )
        .await
        .unwrap()
        .total,
        0
    );
    assert_eq!(
        s.load(
            Kind::Week,
            today(),
            &Filters {
                page: 0,
                ..filters()
            }
        )
        .await
        .unwrap_err(),
        Error::Invalid
    );
    dispose(db).await
}
#[tokio::test]
async fn postgres_events_and_pagination_after_privacy() -> Result {
    let Some(db) = database().await? else {
        return Ok(());
    };
    let a = character();
    let hidden = character();
    for c in [&a, &hidden] {
        for kind in ["name_change", "world_change", "bazaar_sale"] {
            for i in 0..51 {
                sqlx::query("INSERT INTO stats_character_events VALUES ($1,$2,$3,$4,'{}')")
                    .bind(c.id)
                    .bind(today())
                    .bind(kind)
                    .bind(i.to_string())
                    .execute(&db)
                    .await?;
            }
        }
    }
    let s = state(db.clone(), vec![a.clone()]);
    for kind in [Kind::NameChanges, Kind::Transfers, Kind::Sold] {
        let first = s.load(kind, today(), &filters()).await.unwrap();
        assert_eq!(first.total, 51);
        assert_eq!(first.rows.len(), 50);
        let last = s
            .load(
                kind,
                today(),
                &Filters {
                    page: 2,
                    ..filters()
                },
            )
            .await
            .unwrap();
        assert_eq!(last.rows.len(), 1);
        assert_eq!(last.rows[0].character.id, a.id);
    }
    dispose(db).await
}
#[tokio::test]
async fn postgres_missing_experience_and_gaps_are_unavailable() -> Result {
    let Some(db) = database().await? else {
        return Ok(());
    };
    let a = character();
    let s = state(db.clone(), vec![a.clone()]);
    seed(&db, &a, today() - time::Duration::days(3), Some("10")).await?;
    seed(&db, &a, today() - time::Duration::days(1), Some("100")).await?;
    for kind in [Kind::Yesterday, Kind::Record] {
        assert_eq!(
            s.load(kind, today(), &filters()).await.unwrap_err(),
            Error::Unavailable
        );
    }
    dispose(db).await
}
#[tokio::test]
async fn oldest_anniversaries_and_unknown_creation() -> Result {
    let db = PgPool::connect_lazy("postgres://unused@127.0.0.1:1/unused")?;
    let mut a = character();
    let s = state(db.clone(), vec![a.clone()]);
    assert_eq!(
        s.load(Kind::Oldest, today(), &filters())
            .await
            .unwrap()
            .rows[0]
            .value,
        "6"
    );
    assert_eq!(
        s.load(Kind::Anniversaries, today(), &filters())
            .await
            .unwrap()
            .total,
        1
    );
    a.created = None;
    assert_eq!(
        state(db.clone(), vec![a])
            .load(Kind::Oldest, today(), &filters())
            .await
            .unwrap_err(),
        Error::Unavailable
    );
    let s = Rankings {
        db,
        enabled: false,
        catalog: Arc::new(Catalog(vec![])),
    };
    assert_eq!(
        s.load(Kind::Oldest, today(), &filters()).await.unwrap_err(),
        Error::Disabled
    );
    Ok(())
}
#[tokio::test]
async fn http_success_refusal_bad_query_localization_and_escaping() -> Result {
    let db = PgPool::connect_lazy("postgres://unused@127.0.0.1:1/unused")?;
    for (enabled, url, status, needle) in [
        (true, "/en/stats/rankings/oldest", 200, "&#60;Public&#62;"),
        (false, "/en/stats/rankings/oldest", 404, "Ranking not found"),
        (
            true,
            "/pl/stats/rankings/oldest?page=0",
            400,
            "Nieprawidłowe",
        ),
        (true, "/en/stats/rankings/online", 404, "Ranking not found"),
    ] {
        let mut s = state(db.clone(), vec![character()]);
        s.enabled = enabled;
        let r = router(s)
            .oneshot(Request::builder().uri(url).body(Body::empty())?)
            .await?;
        assert_eq!(r.status().as_u16(), status);
        assert_eq!(r.headers()["cache-control"], "no-store, private");
        let body = String::from_utf8(to_bytes(r.into_body(), 100_000).await?.to_vec())?;
        assert!(body.contains(needle), "{body}");
        assert_eq!(body.contains("<form"), enabled);
        if url.contains("/oldest") {
            assert_eq!(body.matches("aria-current=\"page\"").count(), 1);
        }
    }
    Ok(())
}

#[tokio::test]
async fn unavailable_catalog_never_serves_prior_allow_or_empty_success() -> Result {
    struct Denied;
    impl PublicCatalog for Denied {
        fn characters(&self, _: Kind) -> CatalogFuture<'_> {
            Box::pin(async { Err(Error::Unavailable) })
        }
    }
    let db = PgPool::connect_lazy("postgres://unused@127.0.0.1:1/unused")?;
    let response = router(Rankings {
        db,
        enabled: true,
        catalog: Arc::new(Denied),
    })
    .oneshot(
        Request::builder()
            .uri("/en/stats/rankings/oldest")
            .body(Body::empty())?,
    )
    .await?;
    assert_eq!(response.status().as_u16(), 503);
    let body = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(body.contains("Statistics are unavailable"));
    assert!(body.contains("aria-disabled=\"true\" aria-current=\"page\""));
    assert!(body.contains("href=\"/en/stats/rankings/anniversaries\""));
    assert!(!body.contains("<form"));
    assert!(!body.contains("No matching public records"));
    Ok(())
}

#[tokio::test]
async fn configured_rankings_use_qualified_profiles() -> Result {
    if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
        eprintln!(
            "Skipping configured rankings PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset"
        );
        return Ok(());
    }
    // Startup reads process-wide flags. A child keeps other tests' configuration intact.
    if std::env::var_os("OTERYN_TEST_CONFIGURED_RANKINGS").is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "rankings::tests::configured_rankings_use_qualified_profiles",
                "--nocapture",
            ])
            .envs([
                ("OTERYN_TEST_CONFIGURED_RANKINGS", "1"),
                ("OTERYN_ENV", "testing"),
                ("APP_ENV", "testing"),
                ("PORTAL_GROWTH_RANKINGS_ENABLED", "true"),
                ("PORTAL_STAGING_SAMPLE_DATA", "false"),
                ("PORTAL_PUBLIC_PROJECTIONS_ENABLED", "true"),
                ("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY", "ranking-game"),
                ("PORTAL_PUBLIC_PROFILES_ENABLED", "true"),
                ("PORTAL_G4_SKILLS_SERVING_ENABLED", "true"),
                ("OTERYN_CHARACTER_PROFILES_ENABLED", "true"),
                ("OTERYN_LCFA_ENABLED", "true"),
                ("OTERYN_LCFA_SOURCE_AUTHORITY", "ranking-roster"),
            ])
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let Some(db) = database_schema().await? else {
        return Ok(());
    };
    let result = configured_cases(&db).await;
    dispose(db).await?;
    result
}

async fn configured_cases(db: &PgPool) -> Result {
    oteryn_db::migrate(db).await?;
    let a = character();
    let day = time::OffsetDateTime::now_utc().date();
    let end = day.previous_day().unwrap();
    sqlx::query(
        "INSERT INTO world_status(id,name,pvp_type) VALUES ($1,'Ranking world','optional')",
    )
    .bind(a.world)
    .execute(db)
    .await?;

    for (name, vocation, hidden, conflict, mismatch) in [
        ("Visible Knight", 2, false, false, false),
        ("Hidden Knight", 2, true, false, false),
        ("Conflicting Knight", 2, false, true, false),
        ("Mismatched Knight", 2, false, false, true),
        ("Visible Druid", 1, false, false, false),
        ("Unclassified Vocation", 6, false, false, false),
    ] {
        let c = Character {
            id: Uuid::now_v7(),
            name: name.into(),
            vocation,
            ..a.clone()
        };
        seed_ranked_profile(db, &c, hidden, mismatch).await?;
        if conflict {
            sqlx::query(
                "INSERT INTO public_projection_conflicts VALUES ('character_profile',$1,1,1)",
            )
            .bind(c.id.to_string())
            .execute(db)
            .await?;
        }
        seed(
            db,
            &Character {
                name: "Previous name".into(),
                world: Uuid::now_v7(),
                ..c.clone()
            },
            end.previous_day().unwrap(),
            Some("30"),
        )
        .await?;
        seed(db, &c, end, Some("100")).await?;
    }

    sqlx::raw_sql(
        "UPDATE public_projection_state SET highest_epoch=1 WHERE id=1;
         INSERT INTO public_snapshots(family,subject,is_watermark,epoch,version,watermark,payload)
         VALUES ('character_profile','',true,1,1,floor(extract(epoch FROM now()))::bigint,
                 '{\"source_authority\":\"ranking-game\"}');
         UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',
             source_authority='ranking-roster',complete_through=floor(extract(epoch FROM now()))::bigint,
             observed_at=floor(extract(epoch FROM now()))::bigint WHERE id=1;",
    )
    .execute(db)
    .await?;

    let app = configured_router(db.clone());
    let query = format!("world={}&vocation=2&pvp=optional", a.world);
    for (slug, needle) in [
        ("yesterday", "<dd>70</dd>"),
        ("name-changes", "<dd>Name changes</dd>"),
        ("transfers", "<dd>World transfers</dd>"),
    ] {
        let (status, body) = ranking_response(&app, slug, &query).await?;
        if status != 200 {
            return Err(format!("{slug} returned {status}, expected 200").into());
        }
        assert!(body.contains(needle));
        assert!(body.contains("Visible Knight"));
        assert!(body.contains("Ranking world"));
        assert!(!body.contains("href=\"/en/stats/rankings/sold\""));
        if slug != "yesterday" {
            assert!(body.contains("Changes observed between retained daily snapshots"));
        }
        for excluded in [
            "Hidden Knight",
            "Conflicting Knight",
            "Mismatched Knight",
            "Visible Druid",
            "Unclassified Vocation",
            "Previous name",
        ] {
            assert!(!body.contains(excluded), "{excluded}");
        }
    }
    assert_eq!(
        ranking_response(&app, "yesterday", "vocation=5").await?.0,
        200
    );
    let (status, body) = ranking_response(&app, "week", &query).await?;
    assert_eq!(status, 503);
    assert!(body.contains("Statistics are unavailable"));
    for slug in ["oldest", "anniversaries", "sold"] {
        let (status, body) = ranking_response(&app, slug, "").await?;
        assert_eq!(status, 503);
        assert!(body.contains("unsupported"));
        assert!(!body.contains(&format!("href=\"/en/stats/rankings/{slug}\"")));
    }
    // Current skills revocation removes historical XP from this profile.
    sqlx::query(
        "UPDATE character_profiles SET show_skills=false WHERE character_id=(
        SELECT character_id FROM account_characters WHERE name='Visible Knight'
    )",
    )
    .execute(db)
    .await?;
    let (status, body) = ranking_response(&app, "yesterday", &query).await?;
    assert_eq!(status, 200);
    assert!(!body.contains("Visible Knight"));
    let (status, body) = ranking_response(&app, "name-changes", &query).await?;
    assert_eq!(status, 200);
    assert!(body.contains("Visible Knight"));

    sqlx::query("UPDATE public_snapshots SET watermark=0 WHERE is_watermark")
        .execute(db)
        .await?;
    assert_eq!(ranking_response(&app, "yesterday", &query).await?.0, 503);
    Ok(())
}

async fn seed_ranked_profile(db: &PgPool, c: &Character, hidden: bool, mismatch: bool) -> Result {
    let owner = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES ($1,$2,'test-hash','active','en',now())")
        .bind(owner).bind(format!("rankings-{owner}@example.invalid")).execute(db).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES ($1,'ranking-roster','1','1',0,decode(repeat('00',32),'hex'))")
        .bind(owner).execute(db).await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES ($1,$2,$3,$4,'AVAILABLE')")
        .bind(owner).bind(c.id).bind(c.world).bind(if mismatch { "Other roster name" } else { &c.name }).execute(db).await?;
    sqlx::query("INSERT INTO character_profiles(account_id,character_id,hidden,show_skills) VALUES ($1,$2,$3,true)")
        .bind(owner).bind(c.id).bind(hidden).execute(db).await?;
    sqlx::query("INSERT INTO public_snapshots(family,subject,epoch,version,watermark,payload) VALUES ('character_profile',$1,1,1,floor(extract(epoch FROM now()))::bigint,$2)")
        .bind(c.id.to_string())
        .bind(serde_json::json!({
            "source_authority": "ranking-game",
            "character_id": c.id.to_string(),
            "profile": [{"world_id":c.world.to_string(),"name":c.name,"vocation":c.vocation,"level":"10","guild":[],"guild_visible":false}]
        }))
        .execute(db).await?;
    Ok(())
}

async fn ranking_response(app: &axum::Router, slug: &str, query: &str) -> Result<(u16, String)> {
    let r = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/en/stats/rankings/{slug}?{query}"))
                .body(Body::empty())?,
        )
        .await?;
    Ok((
        r.status().as_u16(),
        String::from_utf8(to_bytes(r.into_body(), 100_000).await?.to_vec())?,
    ))
}
