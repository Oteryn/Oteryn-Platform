#![allow(clippy::unwrap_used)]
use super::*;
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use time::Month;
struct Source {
    hidden: Option<Uuid>,
    names: Option<[Uuid; 2]>,
}
impl Current for Source {
    fn character(&self, id: Uuid) -> CurrentFuture<'_> {
        Box::pin(async move {
            Ok(PublicCharacter {
                name: "<Public>".into(),
                permissions: Permissions {
                    visible: self.hidden != Some(id),
                    skills: true,
                    guild: false,
                    deaths: true,
                    online: true,
                },
                ranks: None,
            })
        })
    }
    fn by_name<'a>(&'a self, name: &'a str) -> NamedFuture<'a> {
        Box::pin(async move {
            let Some([first, second]) = self.names else {
                return Err(Error::Unavailable);
            };
            let id = match name {
                "Aldric" => first,
                "Carina" => second,
                _ => return Err(Error::NotFound),
            };
            if self.hidden == Some(id) {
                return Err(Error::NotFound);
            }
            Ok((id, "<Public>".into()))
        })
    }

    fn experience_at_level(&self, _: Uuid, _: u32) -> Option<u64> {
        Some(1000)
    }
}
fn day() -> Date {
    Date::from_calendar_date(2026, Month::November, 1).unwrap()
}
fn daily(day: Date, experience: Option<&str>) -> Daily {
    Daily {
        day,
        level: 10,
        experience: experience.map(str::to_owned),
        skills: None,
        achievement_points: None,
        minutes_online: None,
    }
}
#[test]
fn exact_gains_prediction_and_missing_input() {
    let end = day();
    let rows: Vec<_> = (0..8)
        .map(|i| {
            daily(
                end - Duration::days(7 - i),
                Some(&(100 + i * 100).to_string()),
            )
        })
        .collect();
    assert_eq!(gain(&rows, end, 7), Some(700));
    assert_eq!(
        predict(&rows, end, Some(1000)),
        Some(end + Duration::days(2))
    );
    assert_eq!(predict(&rows[1..], end, Some(1000)), None);
    assert_eq!(predict(&rows, end, None), None);
    assert_eq!(predict(&rows, end, Some(700)), None);
    assert_eq!(
        gain(
            &[
                daily(end.previous_day().unwrap(), Some("100")),
                daily(end, Some("90"))
            ],
            end,
            1
        ),
        Some(-10)
    );
    assert_eq!(xp(&daily(end, Some("01"))), None);
}
#[tokio::test]
async fn disabled_hidden_and_bad_input_refuse_before_database() {
    let db = PgPool::connect_lazy("postgres://unused@127.0.0.1:1/unused").unwrap();
    let id = Uuid::now_v7();
    let mut service = Characters {
        db,
        enabled: false,
        current: Arc::new(Source {
            hidden: Some(id),
            names: None,
        }),
    };
    assert!(matches!(
        service.load(id, day(), day(), None).await,
        Err(Error::Disabled)
    ));
    service.enabled = true;
    assert!(matches!(
        service.load(id, day(), day(), None).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        service.load(Uuid::nil(), day(), day(), None).await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        service.compare(&[id, id], day(), day()).await,
        Err(Error::Invalid)
    ));
}
#[tokio::test]
async fn postgres_character_history_privacy_and_comparison()
-> Result<(), Box<dyn std::error::Error>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping character PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let schema = format!("character_stats_{}", Uuid::now_v7().simple());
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
    let a = Uuid::now_v7();
    let b = Uuid::now_v7();
    let mut tx = db.begin().await?;
    store::partitions(&mut tx, day()).await?;
    for id in [a, b] {
        for i in 0..=2 {
            store::snapshot(
                &mut tx,
                &store::Snapshot {
                    character_ref: id,
                    day: day() + Duration::days(i),
                    level: u64::try_from(10 + i)?,
                    experience: Some((100 + i * 100).to_string()),
                    skills: Some(json!({"sword_level":20})),
                    achievement_points: Some(999),
                    minutes_online: Some(100),
                    name: "Observed".into(),
                    world: Uuid::now_v7(),
                    guild: None,
                    observed_at: i,
                },
            )
            .await?;
        }
        store::source_event(
            &mut tx,
            id,
            day(),
            "death",
            "one",
            &json!({"level":"10","occurred_at":time::OffsetDateTime::now_utc().unix_timestamp().to_string(),"death_occurrence_id":Uuid::now_v7().to_string(),"private":"never render"}),
        )
        .await?;
    }
    tx.commit().await?;
    let mut service = Characters {
        db: db.clone(),
        enabled: true,
        current: Arc::new(Source {
            hidden: None,
            names: Some([a, b]),
        }),
    };
    let report = service
        .load(a, day(), day() + Duration::days(2), None)
        .await
        .unwrap();
    assert_eq!(report.gains[0], Some(100));
    assert_eq!(report.history.daily.len(), 3);
    assert_eq!(
        report
            .history
            .events
            .iter()
            .filter(|e| e.kind == "death")
            .count(),
        1
    );
    assert!(
        report
            .history
            .daily
            .iter()
            .all(|d| d.achievement_points.is_none() && d.minutes_online.is_none())
    );
    assert!(
        report
            .history
            .events
            .iter()
            .all(|e| !e.kind.starts_with("guild"))
    );
    assert_eq!(
        service
            .compare(&[b, a], day(), day() + Duration::days(2))
            .await
            .unwrap()
            .len(),
        2
    );
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let app = http::router(service.clone());
    for lang in ["pl", "en"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/{lang}/stats/characters/{a}/experience?start=2026-11-01&end=2026-11-03"
                    ))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store, private");
        let body = String::from_utf8(to_bytes(response.into_body(), 1_000_000).await?.to_vec())?;
        assert!(!body.contains("<Public>"));
        assert!(body.contains("&#60;Public&#62;") || body.contains("&lt;Public&gt;"));
        assert!(!body.contains("never render"));
        assert!(body.contains("viewBox"));
    }
    let named_uri = "/en/stats/compare?first=Aldric&second=Carina&start=2026-11-01&end=2026-11-03&metric=experience";
    let named = app
        .clone()
        .oneshot(Request::get(named_uri).body(Body::empty())?)
        .await?;
    assert_eq!(named.status(), StatusCode::OK);
    let body = to_bytes(named.into_body(), 1_000_000).await?;
    assert!(String::from_utf8_lossy(&body).contains("<td>300</td>"));

    let hidden = http::router(Characters {
        current: Arc::new(Source {
            hidden: Some(b),
            names: Some([a, b]),
        }),
        ..service.clone()
    })
    .oneshot(Request::get(named_uri).body(Body::empty())?)
    .await?;
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);
    assert!(
        !String::from_utf8_lossy(&to_bytes(hidden.into_body(), 1_000_000).await?)
            .contains("<td>300</td>")
    );

    let response=app.clone().oneshot(Request::builder().uri(format!("/en/stats/compare?ids={a},{b}&start=2026-11-01&end=2026-11-03&metric=sword_level")).body(Body::empty())?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/en/stats/characters/{a}/history?start=%"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let deaths = http::router(service.clone())
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/en/stats/characters/{a}/deaths?start=2026-11-01&end=2026-11-03"
                ))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(deaths.status(), StatusCode::OK);
    let body = String::from_utf8(to_bytes(deaths.into_body(), 1_000_000).await?.to_vec())?;
    assert!(body.contains("Death"));
    assert!(!body.contains("never render"));
    service.current = Arc::new(Source {
        hidden: Some(b),
        names: Some([a, b]),
    });
    assert!(matches!(
        service.compare(&[a, b], day(), day()).await,
        Err(Error::NotFound)
    ));
    let response = http::router(service)
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/en/stats/compare?ids={a},{b}&start=2026-11-01&end=2026-11-03"
                ))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = String::from_utf8(to_bytes(response.into_body(), 1_000_000).await?.to_vec())?;
    assert!(!body.contains("&lt;Public&gt;"));
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&db)
        .await?;
    db.close().await;
    Ok(())
}

struct RevokingSource {
    calls: std::sync::atomic::AtomicUsize,
    guild: bool,
}
impl Current for RevokingSource {
    fn character(&self, _: Uuid) -> CurrentFuture<'_> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            Ok(PublicCharacter {
                name: "<Public>".into(),
                permissions: Permissions {
                    visible: true,
                    skills: true,
                    guild: !self.guild || call < 4,
                    deaths: self.guild || call < 4,
                    online: true,
                },
                ranks: None,
            })
        })
    }
}
#[tokio::test]
async fn postgres_comparison_rejects_revoked_disclosures() -> Result<(), Box<dyn std::error::Error>>
{
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        return Ok(());
    };
    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let schema = format!("comparison_revoke_{}", Uuid::now_v7().simple());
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
    let ids = [Uuid::now_v7(), Uuid::now_v7()];
    let mut tx = db.begin().await?;
    store::partitions(&mut tx, day()).await?;
    for id in ids {
        for i in 0..2 {
            store::snapshot(
                &mut tx,
                &store::Snapshot {
                    character_ref: id,
                    day: day() + Duration::days(i),
                    level: 10,
                    experience: None,
                    skills: None,
                    achievement_points: None,
                    minutes_online: None,
                    name: "Observed".into(),
                    world: Uuid::now_v7(),
                    guild: Some(Uuid::now_v7()),
                    observed_at: i,
                },
            )
            .await?;
        }
        store::source_event(&mut tx,id,day(),"death",&Uuid::now_v7().to_string(),&json!({"death_occurrence_id":Uuid::now_v7().to_string(),"level":"10","occurred_at":time::OffsetDateTime::now_utc().unix_timestamp().to_string()})).await?;
    }
    tx.commit().await?;
    for guild in [false, true] {
        let service = Characters {
            db: db.clone(),
            enabled: true,
            current: Arc::new(RevokingSource {
                calls: std::sync::atomic::AtomicUsize::new(0),
                guild,
            }),
        };
        assert!(matches!(
            service
                .compare(&ids, day(), day() + Duration::days(1))
                .await,
            Err(Error::Unavailable)
        ));
    }
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&db)
        .await?;
    db.close().await;
    Ok(())
}

#[test]
fn postgres_configured_character_evidence() -> Result<(), Box<dyn std::error::Error + Send + Sync>>
{
    if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
        eprintln!(
            "Skipping configured character PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset"
        );
        return Ok(());
    }
    const CHILD: &str = "OTERYN_STATS_CONFIGURED_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(configured_character_evidence());
    }
    let status = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "character::tests::postgres_configured_character_evidence",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("OTERYN_ENV", "testing")
        .env("APP_ENV", "testing")
        .env("PORTAL_STAGING_SAMPLE_DATA", "false")
        .env("OTERYN_CHARACTER_PROFILES_ENABLED", "true")
        .env("OTERYN_LCFA_ENABLED", "true")
        .env("OTERYN_LCFA_SOURCE_AUTHORITY", "test:lcfa")
        .env("PORTAL_PUBLIC_PROJECTIONS_ENABLED", "true")
        .env("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY", "test:game")
        .env("PORTAL_PUBLIC_PROFILES_ENABLED", "true")
        .env("PORTAL_CHARACTER_STATS_ENABLED", "true")
        .env("PORTAL_G4_SKILLS_SERVING_ENABLED", "true")
        .status()?;
    assert!(status.success());
    Ok(())
}

async fn get(
    app: &axum::Router,
    path: &str,
) -> Result<(u16, String), Box<dyn std::error::Error + Send + Sync>> {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;
    let response = app
        .clone()
        .oneshot(Request::builder().uri(path).body(Body::empty())?)
        .await?;
    let status = response.status().as_u16();
    let body = String::from_utf8(to_bytes(response.into_body(), 65_536).await?.to_vec())?;
    Ok((status, body))
}

async fn configured_character_evidence() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let admin = PgPoolOptions::new().connect(&url).await?;
    let schema = format!("configured_stats_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let options = admin
        .connect_options()
        .as_ref()
        .clone()
        .options([("search_path", schema.as_str())]);
    let db = PgPoolOptions::new().connect_with(options).await?;
    let test_db = db.clone();
    let result = tokio::spawn(async move { configured_requests(&test_db).await }).await;
    db.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    result?
}

async fn configured_requests(db: &PgPool) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    oteryn_db::migrate(db).await?;
    let now = time::OffsetDateTime::now_utc();
    let observed = now.unix_timestamp();
    let today = now.date();
    let world = Uuid::now_v7();
    let ids = [Uuid::now_v7(), Uuid::now_v7()];
    let mut tx = db.begin().await?;
    sqlx::query("UPDATE public_projection_state SET highest_epoch=1")
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='test:lcfa',complete_through=$1,observed_at=$1").bind(observed).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO public_snapshots(family,subject,is_watermark,epoch,version,watermark,payload) VALUES ('character_profile','',true,1,1,$1,'null')").bind(observed).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO public_character_families_v2_watermarks VALUES ('character_skills','test:game',1,$1)").bind(observed).execute(&mut *tx).await?;
    store::partitions(&mut tx, today - Duration::days(7)).await?;
    for (id, name, skill) in [(ids[0], "Aldric", 113), (ids[1], "Carina", 227)] {
        let account = Uuid::now_v7();
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$1::text||'@example.test','x','active','en',now())").bind(account).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'test:lcfa','1','1',$2,decode(repeat('00',32),'hex'))").bind(account).bind(observed).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,$4,'AVAILABLE')").bind(account).bind(id).bind(world).bind(name).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO character_profiles(account_id,character_id,hidden,show_skills) VALUES($1,$2,false,true)").bind(account).bind(id).execute(&mut *tx).await?;
        let profile = json!({"profile":[{"world_id":world,"name":name,"level":"412","vocation":4,"guild_visible":false,"guild":[]}]});
        sqlx::query("INSERT INTO public_snapshots(family,subject,epoch,version,watermark,payload) VALUES('character_profile',$1,1,1,$2,$3)").bind(id.to_string()).bind(observed).bind(profile).execute(&mut *tx).await?;
        let skills = json!([{"world_id":world,"character_revision":"19","level":"412","total_experience":"11400000000","magic_level":12,"fist_level":10,"club_level":10,"sword_level":skill,"axe_level":10,"distance_level":90,"shielding_level":50,"fishing_level":10}]);
        sqlx::query("INSERT INTO public_character_families_v2 VALUES ('character_skills',$1,'test:game',1,1,$2,$3)").bind(id).bind(observed).bind(skills).execute(&mut *tx).await?;
    }
    sqlx::query("INSERT INTO stats_character_daily(character_ref,day,level,experience,skills,name,world,observed_at) SELECT $1,$2::date-n,10,77777777-n,'{\"sword_level\":999}','Old Copy',$3,$4-n*86400 FROM generate_series(0,7) n")
        .bind(ids[0]).bind(today).bind(world).bind(observed).execute(&mut *tx).await?;
    tx.commit().await?;

    let app = http::configured_router(db.clone());
    let detail = format!("/en/stats/characters/{}/experience?target=450", ids[0]);
    let progress = format!("/en/stats/characters/{}/progress", ids[0]);
    let compare = "/en/stats/compare?first=Aldric&second=Carina&metric=sword_level";
    let fresh = get(&app, &detail).await?;
    let progress_page = get(&app, &progress).await?;
    let comparison = get(&app, compare).await?;

    sqlx::query("UPDATE character_profiles SET show_skills=false WHERE character_id=$1")
        .bind(ids[0])
        .execute(db)
        .await?;
    let no_skills = get(&app, compare).await?;
    let no_xp = get(&app, &detail).await?;
    sqlx::query("UPDATE character_profiles SET hidden=true WHERE character_id=$1")
        .bind(ids[1])
        .execute(db)
        .await?;
    let hidden = get(&app, compare).await?;
    sqlx::query("UPDATE character_profiles SET hidden=false,show_skills=true")
        .execute(db)
        .await?;
    sqlx::query("UPDATE public_character_families_v2_watermarks SET complete_through=$1")
        .bind(observed - 31)
        .execute(db)
        .await?;
    let stale_skills = get(&app, compare).await?;
    let stale_xp = get(&app, &detail).await?;
    let level = get(
        &app,
        "/en/stats/compare?first=Aldric&second=Carina&metric=level",
    )
    .await?;
    sqlx::query("UPDATE public_projection_state SET highest_epoch=2")
        .execute(db)
        .await?;
    let stale_profile = get(&app, &detail).await?;
    let stale_comparison = get(&app, compare).await?;

    assert_eq!(fresh.0, 200);
    assert!(fresh.1.contains(">11400000000</td>"));
    assert!(
        fresh
            .1
            .contains("Estimated target date</th><td>Unavailable</td>")
    );
    assert!(!fresh.1.contains("77777777"));
    assert_eq!(progress_page.0, 200);
    assert!(progress_page.1.contains(">113</td>"));
    assert_eq!(comparison.0, 200);
    assert!(comparison.1.contains(">113</td>") && comparison.1.contains(">227</td>"));
    assert_eq!(no_skills.0, 200);
    assert!(!no_skills.1.contains(">113</td>") && no_skills.1.contains(">227</td>"));
    assert_eq!(no_xp.0, 200);
    assert!(!no_xp.1.contains("11400000000") && !no_xp.1.contains("77777777"));
    assert_eq!(hidden.0, 404);
    assert!(!hidden.1.contains(">113</td>") && !hidden.1.contains(">227</td>"));
    assert_eq!(stale_skills.0, 200);
    assert!(!stale_skills.1.contains(">113</td>") && !stale_skills.1.contains(">227</td>"));
    assert_eq!(stale_xp.0, 200);
    assert!(!stale_xp.1.contains("11400000000") && !stale_xp.1.contains("77777777"));
    assert_eq!(level.0, 200);
    assert_eq!(level.1.matches(">412</td>").count(), ids.len());
    assert_eq!(stale_profile.0, 503);
    assert!(!stale_profile.1.contains("Aldric") && !stale_profile.1.contains("77777777"));
    assert_eq!(stale_comparison.0, 503);
    assert!(!stale_comparison.1.contains("Aldric") && !stale_comparison.1.contains("Carina"));
    Ok(())
}
