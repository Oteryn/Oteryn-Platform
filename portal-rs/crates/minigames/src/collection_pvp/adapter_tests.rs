use super::{Collection, Deck, Flags};
use crate::collection_pvp::{self as pvp, PlatformCollection, Service, Unavailable};
use oteryn_world::{WorldOptions, WorldStore};
use serde_json::json;
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

const SOURCE: &str = "synthetic:t91";
type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn account(pool: &PgPool) -> TestResult<Uuid> {
    let id = sqlx::query_scalar(
        "INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale)
         SELECT id,id::text||'@example.invalid','unused','active',now(),'en' FROM (SELECT uuidv7() id) a
         RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    Ok(id)
}

async fn published_card(pool: &PgPool) -> TestResult<Uuid> {
    let version = Uuid::now_v7();
    let card = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO world_versions(id,source_commit,status) VALUES($1,repeat('a',40),'ready')",
    )
    .bind(version)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
        .bind(version)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES($1,'Creature','fox',$2,true)")
        .bind(version)
        .bind(json!({
            "definition":{"identity":{"family":"Creature","key":"fox"},"client_projection":"ClientSafe"},
            "authoring":{"profile":{"details":{"display_name":"Fox","bestiary":{}}}}
        }))
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES('Creature','fox',true)")
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO collection_cards(id,definition,sprite) VALUES($1,$2,decode('01','hex'))")
        .bind(card)
        .bind(json!({
            "id":card,"world_version":version,"kind":"Creature","key":"fox","race_key":"fox",
            "race_revision":"1","final_kill_threshold":10,"name":{"en":"Fox","pl":"Lis"},"appearance_id":1
        }))
        .execute(pool)
        .await?;
    Ok(card)
}

// The fixture represents an admitted, published T90 cut in a disposable schema.
async fn publish_cut(pool: &PgPool, owner: Uuid) -> TestResult<Uuid> {
    let character = Uuid::now_v7();
    let world = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,
             projection_revision,source_observed_at,content_digest)
         VALUES($1,$2,'1','1',0,decode(repeat('00',32),'hex'))",
    )
    .bind(owner)
    .bind(SOURCE)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
         VALUES($1,$2,$3,'Fox Keeper','AVAILABLE')",
    )
    .bind(owner)
    .bind(character)
    .bind(world)
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,
                 from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at)
                 VALUES($1,$2,$3,1,1,1,1,1,now()-interval '1 hour')")
        .bind(character)
        .bind(owner)
        .bind(world)
        .execute(pool)
        .await?;
    let stream = format!("{}:{SOURCE}|36:{owner}|1:1|8:bestiary", SOURCE.len());
    let subject = format!("36:{character}|36:{world}|1:1|1:1|1:1");
    sqlx::query("INSERT INTO pd_streams(stream_key,authority,account_id,family,progress,highest_seen,
                 stored_through,applied_through,published_through,observed_ms,baseline_complete,watermark_recovery)
                 VALUES($1,$2,$3,'bestiary',true,1,1,1,1,
                        floor(extract(epoch FROM clock_timestamp())*1000)::bigint,true,1)")
        .bind(&stream)
        .bind(SOURCE)
        .bind(owner.to_string())
        .execute(pool)
        .await?;
    let payload = serde_json::to_vec(&json!({
        "race_key":"fox","race_definition_revision":"1","kill_count":10,
        "final_kill_threshold":10,"charm_points_awarded":0
    }))?;
    sqlx::query("INSERT INTO pd_records(stream_key,source_revision,authority,recovery_generation,record_id,
                 entity_key,character_id,scope_key,kind,occurred_ms,coverage_ms,digest,payload,expires_ms,ownership_revision)
                 SELECT stream_key,1,authority,'',uuidv7()::text,'fox',$2,$3,'UPSERT',
                        observed_ms,observed_ms,decode(repeat('00',32),'hex'),$4,observed_ms+60000,'1'
                 FROM pd_streams WHERE stream_key=$1")
        .bind(stream)
        .bind(character.to_string())
        .bind(subject)
        .bind(payload)
        .execute(pool)
        .await?;
    Ok(character)
}

#[tokio::test]
async fn postgres_t90_decks_complete_tournament_only_with_current_eligible_evidence() -> TestResult
{
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED T90 PvP PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let admin = PgPool::connect(&url).await?;
    let schema = format!("t91_journal_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    let result = play_tournament(&pool).await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    result
}

async fn play_tournament(pool: &PgPool) -> TestResult {
    oteryn_db::migrate(pool).await?;
    let left = account(pool).await?;
    let right = account(pool).await?;
    let spectator = account(pool).await?;
    let card = published_card(pool).await?;
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',
                 source_authority=$1,complete_through=floor(extract(epoch FROM clock_timestamp()))::bigint,
                 observed_at=floor(extract(epoch FROM clock_timestamp()))::bigint WHERE id=1")
        .bind(SOURCE)
        .execute(pool)
        .await?;
    let catalogue = |collection| {
        Collection::with_journal(
            pool.clone(),
            WorldStore::new(pool.clone(), WorldOptions { enabled: true }),
            Some(SOURCE.to_owned()),
            Flags { collection },
        )
    };
    let mut decks = Vec::new();
    let now = u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000)?;
    for actor in [left, right] {
        let character = publish_cut(pool, actor).await?;
        let id = Uuid::now_v7();
        catalogue(true)
            .save_deck(
                actor,
                Deck {
                    id,
                    character,
                    name: "Fox".to_owned(),
                    cards: vec![card],
                },
                now,
            )
            .await?;
        decks.push(id);
    }
    let left_deck = decks[0];
    let right_deck = decks[1];
    let service = |collection, pvp| {
        Service::new(
            pool.clone(),
            pvp::Flags { pvp, sets: false },
            PlatformCollection::new(catalogue(collection), true),
            Unavailable,
        )
    };
    let disabled = service(false, true).challenge(left, right, left_deck).await;
    assert!(
        matches!(disabled, Err(pvp::Error::Unavailable)),
        "{disabled:?}"
    );
    assert!(matches!(
        service(true, false).challenge(left, right, left_deck).await,
        Err(pvp::Error::Unavailable)
    ));

    let service = service(true, true);
    assert!(matches!(
        service.challenge(left, right, right_deck).await,
        Err(pvp::Error::Refused)
    ));
    let tournament = service.create_tournament(left, 2).await?;
    service.join(left, tournament, left_deck).await?;
    service.join(right, tournament, right_deck).await?;
    service.start(left, tournament).await?;
    let id = sqlx::query_scalar("SELECT id FROM collection_pvp_battles WHERE tournament_id=$1")
        .bind(tournament)
        .fetch_one(pool)
        .await?;
    assert!(matches!(
        service.battle(spectator, id).await,
        Err(pvp::Error::Refused)
    ));
    let first = service.battle(left, id).await?;
    assert!(matches!(
        service.play(left, id, first.revision, json!("win")).await,
        Err(pvp::Error::Invalid)
    ));

    sqlx::query(
        "UPDATE pd_streams SET observed_ms=observed_ms-10001 WHERE account_id=$1 AND authority=$2",
    )
    .bind(right.to_string())
    .bind(SOURCE)
    .execute(pool)
    .await?;
    assert!(matches!(
        service
            .play(left, id, first.revision, json!("strike"))
            .await,
        Err(pvp::Error::Unavailable)
    ));
    sqlx::query("UPDATE pd_streams SET observed_ms=floor(extract(epoch FROM clock_timestamp())*1000)::bigint
                 WHERE account_id=$1 AND authority=$2")
        .bind(right.to_string())
        .bind(SOURCE)
        .execute(pool)
        .await?;

    service
        .play(left, id, first.revision, json!("strike"))
        .await?;
    let waiting = service.battle(left, id).await?;
    let opponent = service.battle(right, id).await?;
    let view = |waiting| json!({"round":0,"your_health":30,"opponent_health":30,"waiting":waiting});
    assert_eq!(waiting.state, view(true));
    assert_eq!(opponent.state, view(false));
    assert!(matches!(
        service
            .play(left, id, first.revision, json!("strike"))
            .await,
        Err(pvp::Error::Refused)
    ));
    assert!(matches!(
        service
            .play(left, id, waiting.revision, json!("guard"))
            .await,
        Err(pvp::Error::Refused)
    ));
    service
        .play(right, id, opponent.revision, json!("strike"))
        .await?;
    for _ in 0..4 {
        let current = service.battle(left, id).await?;
        if current.status == "completed" {
            break;
        }
        service
            .play(left, id, current.revision, json!("strike"))
            .await?;
        service
            .play(right, id, current.revision + 1, json!("strike"))
            .await?;
    }
    let finished = service.battle(left, id).await?;
    assert_eq!(finished.status, "completed");
    assert!(matches!(
        service
            .play(left, id, finished.revision, json!("strike"))
            .await,
        Err(pvp::Error::Refused)
    ));
    let rankings = service.rankings(Some(tournament)).await?;
    assert_eq!(rankings.len(), 2);
    for actor in [left, right] {
        let points = match finished.winner {
            None => 1,
            Some(winner) if winner == actor => 3,
            Some(_) => 0,
        };
        assert!(
            rankings
                .iter()
                .any(|row| row.account_id == actor && row.played == 1 && row.points == points)
        );
    }
    assert!(
        service
            .tournaments(left)
            .await?
            .iter()
            .any(|row| row.id == tournament && row.status == "completed")
    );
    Ok(())
}
