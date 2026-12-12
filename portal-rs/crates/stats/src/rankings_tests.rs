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
    oteryn_db::test_support::drop_fixture_schema(&db, &schema).await?;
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
async fn no_vocation_from_game_in_public_facts() -> Result {
    let db = PgPool::connect_lazy("postgres://unused@127.0.0.1:1/unused")?;
    let mut c = character();
    c.vocation = 6;
    let none = Filters {
        vocation: Some(0),
        ..filters()
    };
    let ranking = state(db.clone(), vec![c.clone()])
        .load(Kind::Oldest, today(), &none)
        .await
        .unwrap();
    assert_eq!(ranking.total, 1);
    assert_eq!(ranking.rows[0].character.vocation, 0);
    c.vocation = 7;
    assert_eq!(
        state(db, vec![c])
            .load(Kind::Oldest, today(), &none)
            .await
            .unwrap_err(),
        Error::Unavailable
    );
    Ok(())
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

const SOURCE: &str = "oteryn:game:primary";

#[tokio::test]
async fn postgres_configured_growth_rankings() -> Result {
    const CHILD: &str = "OTERYN_TEST_CONFIGURED_GROWTH_CHILD";
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping configured growth PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "rankings::tests::postgres_configured_growth_rankings",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ENV", "testing")
            .env("APP_ENV", "testing")
            .env("PORTAL_STAGING_SAMPLE_DATA", "false")
            .env("PORTAL_GROWTH_RANKINGS_ENABLED", "true")
            .env("PORTAL_PUBLIC_PROJECTIONS_ENABLED", "true")
            .env("PORTAL_G4_SKILLS_SERVING_ENABLED", "true")
            .env("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY", SOURCE)
            .env("OTERYN_CHARACTER_PROFILES_ENABLED", "true")
            .env("OTERYN_LCFA_ENABLED", "true")
            .env("OTERYN_LCFA_SOURCE_AUTHORITY", SOURCE)
            .output()?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let root = PgPool::connect(&url).await?;
    let schema = format!("growth_test_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let db = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(
            root.connect_options()
                .as_ref()
                .clone()
                .options([("search_path", schema.as_str())]),
        )
        .await?;
    oteryn_db::migrate(&db).await?;
    let result = configured_growth_scenarios(&db).await;
    db.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    result
}

async fn configured_growth_scenarios(db: &PgPool) -> Result {
    let mut a = character();
    a.name = "Aldric".into();
    let mut b = character();
    b.name = "Beren".into();
    b.vocation = 4;
    b.pvp = Pvp::Hardcore;
    let now = time::OffsetDateTime::now_utc();
    let end = now.date().previous_day().unwrap();
    for (c, pvp, xp) in [(&a, "optional", "180"), (&b, "hardcore", "240")] {
        publish_growth_character(db, c, pvp, now.unix_timestamp()).await?;
        for (days, value) in [(30, "90"), (7, "95"), (1, "100"), (0, xp)] {
            let day = end - time::Duration::days(days);
            seed(db, c, day, Some(value)).await?;
            sqlx::query(
                "UPDATE stats_character_daily SET observed_at=$3 WHERE character_ref=$1 AND day=$2",
            )
            .bind(c.id)
            .bind(day)
            .bind((now - time::Duration::days(days + 1)).unix_timestamp())
            .execute(db)
            .await?;
        }
    }
    refresh_growth_watermarks(db).await?;

    let app = configured_router(db.clone());
    let path = "/en/stats/rankings/yesterday";
    let (status, body) = growth_response(&app, path).await?;
    if status != 200 {
        return Err(format!("qualified growth returned {status}, expected 200").into());
    }
    assert!(body.find("Beren").unwrap() < body.find("Aldric").unwrap());
    assert!(body.contains(">140<"));
    assert!(body.contains(">80<"));
    for (kind, gain) in [("week", 145), ("month", 150), ("record", 140)] {
        let (status, body) = growth_response(&app, &format!("/en/stats/rankings/{kind}")).await?;
        assert_eq!(status, 200, "{kind}");
        assert!(body.contains(&format!(">{gain}<")), "{kind}");
    }
    let query = format!("{path}?world={}&vocation=4&pvp=hardcore", b.world);
    let (status, body) = growth_response(&app, &query).await?;
    assert_eq!(status, 200);
    assert!(body.contains("Beren"));
    assert!(!body.contains("Aldric"));
    assert_eq!(
        growth_response(&app, "/en/stats/rankings/oldest").await?.0,
        503
    );

    sqlx::query(
        "UPDATE stats_character_daily SET experience=NULL WHERE character_ref=$1 AND day=$2",
    )
    .bind(a.id)
    .bind(end)
    .execute(db)
    .await?;
    assert_eq!(growth_response(&app, &query).await?.0, 503);
    sqlx::query(
        "UPDATE stats_character_daily SET experience=180 WHERE character_ref=$1 AND day=$2",
    )
    .bind(a.id)
    .bind(end)
    .execute(db)
    .await?;

    // Hold a real history read in flight while a restrictive privacy change commits.
    let mut gate = db.begin().await?;
    sqlx::query("LOCK TABLE ONLY stats_character_daily IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await?;
    let overlap = tokio::spawn({
        let app = app.clone();
        async move {
            let (status, body) = growth_response(&app, path)
                .await
                .map_err(|error| error.to_string())?;
            Ok::<_, String>((status, body))
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_locks
                 WHERE relation='stats_character_daily'::regclass AND NOT granted)",
            )
            .fetch_one(&mut *gate)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    sqlx::query("UPDATE character_profiles SET hidden=true WHERE character_id=$1")
        .bind(b.id)
        .execute(db)
        .await?;
    gate.commit().await?;
    let (status, body) = overlap.await??;
    assert_eq!(status, 503);
    assert!(!body.contains("Beren"));

    let (status, body) = growth_response(&app, path).await?;
    assert_eq!(status, 200);
    assert!(body.contains("Aldric"));
    assert!(!body.contains("Beren"));

    sqlx::query(
        "UPDATE public_character_families_v2_watermarks SET complete_through=complete_through-90",
    )
    .execute(db)
    .await?;
    assert_eq!(growth_response(&app, path).await?.0, 503);
    refresh_growth_watermarks(db).await?;
    sqlx::query("UPDATE world_status SET pvp_type=NULL WHERE id=$1")
        .bind(a.world)
        .execute(db)
        .await?;
    assert_eq!(growth_response(&app, path).await?.0, 503);
    sqlx::query("UPDATE world_status SET pvp_type='optional' WHERE id=$1")
        .bind(a.world)
        .execute(db)
        .await?;
    sqlx::query("UPDATE public_projection_state SET highest_epoch=2")
        .execute(db)
        .await?;
    assert_eq!(growth_response(&app, path).await?.0, 503);
    Ok(())
}

async fn growth_response(app: &axum::Router, path: &str) -> Result<(u16, String)> {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(path).body(Body::empty())?)
        .await?;
    assert_eq!(response.headers()["cache-control"], "no-store, private");
    let status = response.status().as_u16();
    let body = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    Ok((status, body))
}

async fn publish_growth_character(db: &PgPool, c: &Character, pvp: &str, now: i64) -> Result {
    let account = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
                 VALUES($1,$1::uuid::text||'@test.invalid','unused','active',now(),'en')",
    )
    .bind(account)
    .execute(db)
    .await?;
    sqlx::query("INSERT INTO account_character_snapshots
        (account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest)
        VALUES($1,$2,'1','1',$3,sha256(uuid_send($1)))")
        .bind(account).bind(SOURCE).bind(now).execute(db).await?;
    sqlx::query(
        "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
                 VALUES($1,$2,$3,$4,'AVAILABLE')",
    )
    .bind(account)
    .bind(c.id)
    .bind(c.world)
    .bind(&c.name)
    .execute(db)
    .await?;
    sqlx::query(
        "INSERT INTO character_profiles(account_id,character_id,hidden,show_skills)
                 VALUES($1,$2,false,true)",
    )
    .bind(account)
    .bind(c.id)
    .execute(db)
    .await?;
    sqlx::query("INSERT INTO world_status(id,name,pvp_type) VALUES($1,$2,$3)")
        .bind(c.world)
        .bind(&c.world_name)
        .bind(pvp)
        .execute(db)
        .await?;
    sqlx::query(
        "INSERT INTO public_snapshots(family,subject,epoch,version,watermark,payload)
                 VALUES('character_profile',$1,1,1,$2,$3)",
    )
    .bind(c.id.to_string())
    .bind(now)
    .bind(serde_json::json!({"character_id": c.id,
            "profile": [{"world_id": c.world, "name": c.name, "vocation": c.vocation,
                "level": "10", "guild": [], "guild_visible": false}]}))
    .execute(db)
    .await?;
    sqlx::query(
        "INSERT INTO public_character_families_v2
                 VALUES('character_skills',$1,$2,1,1,$3,$4)",
    )
    .bind(c.id)
    .bind(SOURCE)
    .bind(now)
    .bind(
        serde_json::json!([{"world_id": c.world, "character_revision": "1",
            "level": "10", "total_experience": "240", "magic_level": 0, "fist_level": 10,
            "club_level": 10, "sword_level": 10, "axe_level": 10, "distance_level": 10,
            "shielding_level": 10, "fishing_level": 10}]),
    )
    .execute(db)
    .await?;
    Ok(())
}

async fn refresh_growth_watermarks(db: &PgPool) -> Result {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    sqlx::query("UPDATE public_projection_state SET highest_epoch=1")
        .execute(db)
        .await?;
    sqlx::query("INSERT INTO public_snapshots(family,subject,is_watermark,epoch,version,watermark,payload)
                 VALUES('character_profile','',true,1,1,$1,'null'::jsonb)
                 ON CONFLICT (family,subject,is_watermark) DO UPDATE SET watermark=EXCLUDED.watermark")
        .bind(now).execute(db).await?;
    sqlx::query(
        "INSERT INTO public_character_families_v2_watermarks VALUES('character_skills',$1,1,$2)
                 ON CONFLICT (family) DO UPDATE SET complete_through=EXCLUDED.complete_through",
    )
    .bind(SOURCE)
    .bind(now)
    .execute(db)
    .await?;
    sqlx::query(
        "UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',
                 source_authority=$1,complete_through=$2,observed_at=$2",
    )
    .bind(SOURCE)
    .bind(now)
    .execute(db)
    .await?;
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
        ("Invalid Vocation", 7, false, false, false),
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
        sqlx::query(
            "UPDATE stats_character_daily
                     SET observed_at=extract(epoch FROM day::timestamp)::bigint
                     WHERE character_ref=$1",
        )
        .bind(c.id)
        .execute(db)
        .await?;
    }

    sqlx::raw_sql(
        "UPDATE public_projection_state SET highest_epoch=1 WHERE id=1;
         INSERT INTO public_snapshots(family,subject,is_watermark,epoch,version,watermark,payload)
         VALUES ('character_profile','',true,1,1,floor(extract(epoch FROM now()))::bigint,
                 '{\"source_authority\":\"ranking-game\"}');
         INSERT INTO public_character_families_v2_watermarks
         VALUES ('character_skills','ranking-game',1,floor(extract(epoch FROM now()))::bigint);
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
        let (status, body) = ranking_response(&app, slug, "").await?;
        assert_eq!(status, 200);
        assert!(!body.contains("Invalid Vocation"), "{slug}");
        let (status, body) = ranking_response(&app, slug, "vocation=0").await?;
        assert_eq!(status, 200);
        assert!(body.contains("Unclassified Vocation"), "{slug}");
        assert!(!body.contains("Invalid Vocation"), "{slug}");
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

    // The real v1 publisher omits source_authority from the saved profile
    // body and retains a JSON-null watermark after authenticating the source.
    sqlx::query(
        "UPDATE public_snapshots SET
                    watermark=CASE WHEN is_watermark THEN floor(extract(epoch FROM now()))::bigint
                                   ELSE watermark END,
                    payload=CASE WHEN is_watermark THEN 'null'::jsonb
                    ELSE payload - 'source_authority' END WHERE family='character_profile'",
    )
    .execute(db)
    .await?;
    let (status, body) = ranking_response(&app, "name-changes", &query).await?;
    assert_eq!(status, 200);
    assert!(body.contains("Visible Knight"));
    assert!(!body.contains("Conflicting Knight"));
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
    sqlx::query(
        "INSERT INTO public_character_families_v2
                VALUES ('character_skills',$1,'ranking-game',1,1,
                        floor(extract(epoch FROM now()))::bigint,$2)",
    )
    .bind(c.id)
    .bind(
        serde_json::json!([{"world_id": c.world, "character_revision": "1", "level": "10",
            "total_experience": "100", "magic_level": 0, "fist_level": 10, "club_level": 10,
            "sword_level": 10, "axe_level": 10, "distance_level": 10, "shielding_level": 10,
            "fishing_level": 10}]),
    )
    .execute(db)
    .await?;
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
