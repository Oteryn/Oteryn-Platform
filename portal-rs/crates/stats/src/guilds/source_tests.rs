use super::*;
use crate::{
    guilds::{Config, Error, Source, history, http, list},
    store::{Snapshot, partitions, snapshot},
};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use oteryn_characters::{lcfa::Settings, profile::Service};
use serde_json::json;
use std::sync::Arc;
use time::{Date, OffsetDateTime};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const SOURCE: &str = "oteryn:game:primary";
const LCFA: &str = "oteryn:character-authority:primary";

#[tokio::test]
async fn postgres_g4_guild_disclosure_without_g8() -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping G-4 guild PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let db = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let schema = format!("guild_source_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&db)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SET search_path TO {schema}, public"
    )))
    .execute(&db)
    .await?;
    let result = exercise(&db).await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&db)
        .await?;
    result
}

async fn exercise(db: &PgPool) -> TestResult {
    oteryn_db::migrate(db).await?;
    let world = Uuid::now_v7();
    let guild = Uuid::now_v7();
    let account = Uuid::now_v7();
    let current = Uuid::now_v7();
    let former = Uuid::now_v7();
    let stale = Uuid::now_v7();
    let hidden = Uuid::now_v7();
    let now = OffsetDateTime::now_utc();
    let observed = now.unix_timestamp();
    let day = now.date();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
                 VALUES($1,'guild-stats@example.invalid','test-hash','active','en',now())",
    )
    .bind(account)
    .execute(db)
    .await?;
    sqlx::query(
        "UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',
                 source_authority=$1,complete_through=$2,observed_at=$2 WHERE id=1",
    )
    .bind(LCFA)
    .bind(observed)
    .execute(db)
    .await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,
                 projection_revision,source_observed_at,content_digest) VALUES($1,$2,'1','1',$3,$4)")
        .bind(account)
        .bind(LCFA)
        .bind(observed)
        .bind(vec![0u8; 32])
        .execute(db)
        .await?;
    sqlx::query("UPDATE public_projection_state SET highest_epoch=1 WHERE id=1")
        .execute(db)
        .await?;
    sqlx::query(
        "INSERT INTO public_snapshots(family,subject,is_watermark,epoch,version,watermark,payload)
                 VALUES ('guild','v2',true,1,1,$1,$2),('character_profile','',true,1,1,$1,'null')",
    )
    .bind(observed)
    .bind(json!({"contract_version":2, "source_authority":SOURCE}))
    .execute(db)
    .await?;
    let mut roster = Vec::new();
    for (id, name, in_roster, in_profile, public) in [
        (current, "Current", true, true, true),
        (former, "Former", false, false, true),
        (stale, "Unconfirmed", true, true, true),
        (hidden, "Hidden", true, true, false),
    ] {
        sqlx::query(
            "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
                     VALUES($1,$2,$3,$4,'AVAILABLE')",
        )
        .bind(account)
        .bind(id)
        .bind(world)
        .bind(name)
        .execute(db)
        .await?;
        sqlx::query(
            "INSERT INTO character_profiles(account_id,character_id,hidden,show_guild)
                     VALUES($1,$2,$3,true)",
        )
        .bind(account)
        .bind(id)
        .bind(!public)
        .execute(db)
        .await?;
        let membership = if in_profile {
            json!([{"guild_id":guild, "rank_level":1}])
        } else {
            json!([])
        };
        sqlx::query(
            "INSERT INTO public_snapshots(family,subject,epoch,version,watermark,payload)
                     VALUES('character_profile',$1,1,1,$2,$3)",
        )
        .bind(id.to_string())
        .bind(observed - 1 + if id == stale { 2 } else { 0 })
        .bind(json!({"character_id":id, "profile":[{
            "world_id":world, "name":name, "guild":membership, "guild_visible":true,
            "level":"42", "vocation":1
        }]}))
        .execute(db)
        .await?;
        if in_roster {
            roster.push(json!({"character_id":id, "name":name, "rank_level":1,
                               "joined_at":(observed - 100).to_string()}));
        }
        let recorded_name = if id == former {
            "Former before rename"
        } else {
            name
        };
        record(db, id, recorded_name, world, guild, day, observed).await?;
    }
    sqlx::query("INSERT INTO public_snapshots(family,subject,epoch,version,watermark,payload)
                 VALUES('guild',$1,1,1,$2,$3)")
        .bind(guild.to_string())
        .bind(observed - 1)
        .bind(json!({"contract_version":2, "guild_id":guild, "source_authority":SOURCE, "guild":[{
            "world_id":world, "name":"Rose", "state":"ACTIVE", "founded_at":(observed - 100).to_string(),
            "members":roster, "ranks":[{"level":1,"name":"Leader"},{"level":2,"name":"Vice Leader"},
                                    {"level":3,"name":"Member"}]
        }]}))
        .execute(db)
        .await?;
    let settings = Settings {
        enabled: true,
        environment: oteryn_core::Environment::Testing,
        source_authority: LCFA.into(),
        ..Settings::default()
    };
    let source = GuildSource {
        db: db.clone(),
        source_authority: SOURCE.into(),
        privacy: Authority::new(oteryn_characters::profile::authority::Authority {
            service: Service::new(db.clone(), settings, true),
        }),
    };
    let config = Config { enabled: true };
    let summaries = list(config, &source)
        .await
        .map_err(|err| format!("fresh G-4 roster: {err:?}"))?;
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].members, 1);
    assert_eq!(summaries[0].guild.members[0].id, current);
    assert_eq!(summaries[0].total_level, Some(42));
    assert_eq!(summaries[0].experience, None);

    let read_history = || async {
        history(db, config, &source, guild, day, day)
            .await
            .map(|report| {
                report
                    .observations
                    .into_iter()
                    .map(|row| row.member)
                    .collect::<Vec<_>>()
            })
            .map_err(|err| format!("guild observations: {err:?}"))
    };
    assert_eq!(read_history().await?, ["Current", "Former"]);
    let page = guild_page(db, &source, config).await?;
    assert!(page.contains("Daily member observations (UTC)"));
    assert!(page.contains("Former"));
    assert!(!page.contains("Former before rename"));
    assert!(!page.contains("Unconfirmed"));
    assert!(!page.contains("Hidden"));
    assert!(!page.contains(&former.to_string()));
    sqlx::query("UPDATE character_profiles SET show_guild=false WHERE character_id=$1")
        .bind(former)
        .execute(db)
        .await?;
    assert_eq!(read_history().await?, ["Current"]);
    assert!(!guild_page(db, &source, config).await?.contains("Former"));

    // LCFA can invalidate an account's snapshot without changing its feed row.
    let qualified = source.disclosure_cut(&[current]).await;
    assert!(qualified.is_ok());
    sqlx::query("UPDATE account_character_snapshots SET invalid=true WHERE account_id=$1")
        .bind(account)
        .execute(db)
        .await?;
    assert_eq!(
        source.disclosure_cut(&[current]).await.err(),
        Some(Error::Unavailable)
    );
    sqlx::query("UPDATE account_character_snapshots SET invalid=false WHERE account_id=$1")
        .bind(account)
        .execute(db)
        .await?;

    for (family, marker) in [("guild", "v2"), ("character_profile", "")] {
        sqlx::query("UPDATE public_snapshots SET watermark=$3 WHERE family=$1 AND subject=$2 AND is_watermark")
            .bind(family).bind(marker).bind(observed - 30).execute(db).await?;
        assert_eq!(list(config, &source).await.err(), Some(Error::Unavailable));
        assert_eq!(
            history(db, config, &source, guild, day, day).await.err(),
            Some(Error::Unavailable)
        );
        sqlx::query("UPDATE public_snapshots SET watermark=$3 WHERE family=$1 AND subject=$2 AND is_watermark")
            .bind(family).bind(marker).bind(observed).execute(db).await?;
    }

    sqlx::query(
        "INSERT INTO public_projection_conflicts(family,subject,epoch,revision)
                 VALUES ('guild',$1,1,1)",
    )
    .bind(guild.to_string())
    .execute(db)
    .await?;
    assert_eq!(list(config, &source).await.err(), Some(Error::Unavailable));
    Ok(())
}

async fn guild_page(
    db: &PgPool,
    source: &GuildSource,
    config: Config,
) -> Result<String, Box<dyn std::error::Error>> {
    let app = http::router::<()>(db.clone(), config, Arc::new(source.clone()));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/en/stats/guilds?guild=Rose&days=1")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 100_000).await?.to_vec(),
    )?)
}

async fn record(
    db: &PgPool,
    id: Uuid,
    name: &str,
    world: Uuid,
    guild: Uuid,
    day: Date,
    observed: i64,
) -> TestResult {
    let mut tx = db.begin().await?;
    partitions(&mut tx, day).await?;
    snapshot(
        &mut tx,
        &Snapshot {
            character_ref: id,
            day,
            level: 42,
            experience: None,
            skills: None,
            achievement_points: None,
            minutes_online: None,
            name: name.into(),
            world,
            guild: Some(guild),
            observed_at: observed,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}
