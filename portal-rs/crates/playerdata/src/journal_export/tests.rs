use crate::journal_export::{Error, Settings, assemble_with};
use crate::store::{self, http::Clock};
use oteryn_internal_api::playerdata::Scope;
use serde_json::json;
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn exercise(db: &PgPool, large: bool) -> TestResult {
    let owner = Uuid::now_v7();
    let other = Uuid::now_v7();
    let current = Uuid::now_v7();
    let sold = Uuid::now_v7();
    let world = Uuid::now_v7();
    let generation = Uuid::now_v7();
    let foreign_generation = Uuid::now_v7();
    let source = "fixture.journal";
    let now_ms = crate::authority::DbClock::new(db.clone())
        .trusted_time()
        .await?
        .unix_ms as i64;
    let now = now_ms / 1000;
    for actor in [owner, other] {
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
                     VALUES($1,$2,'x','active','en',now())",
        )
        .bind(actor)
        .bind(format!("{actor}@example.test"))
        .execute(db)
        .await?;
        sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest)
                     VALUES($1,'test','1','12',0,decode(repeat('00',32),'hex'))")
            .bind(actor).execute(db).await?;
    }
    sqlx::query(
        "UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',
                 source_authority='test',complete_through=$1,observed_at=$1 WHERE id=1",
    )
    .bind(now)
    .execute(db)
    .await?;
    for character in [current, sold] {
        sqlx::query(
            "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
                     VALUES($1,$2,$3,'Hero','AVAILABLE')",
        )
        .bind(owner)
        .bind(character)
        .bind(world)
        .execute(db)
        .await?;
        sqlx::query("INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at)
                     VALUES($1,$2,$3,1,12,12,1,3,now()-interval '1 hour')")
            .bind(character).bind(owner).bind(world).execute(db).await?;
    }
    let transfer = Uuid::now_v7();
    let receipt = json!({
        "contract_version":1, "operation":"PublishCharacterCommandReceiptV1", "source_authority":"test",
        "command":"TransferCharacterOwnership", "operation_id":transfer, "outcome":"COMMITTED",
        "result_code":"CHAR_CMD_OK", "character_id":sold, "from_account_id":owner, "to_account_id":other,
        "character_revision":"2", "projection_epoch":"1", "from_projection_revision":"12",
        "to_projection_revision":"12", "recovery_generation":"3", "decided_at":(now-10).to_string()
    });
    sqlx::query("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json,receipt_json,state)
                 VALUES($1,$1,$1::text,'TransferCharacterOwnership',$2,$3,$4,'',$5,'TERMINAL')")
        .bind(transfer).bind(owner).bind(other).bind(json!({"character_id":sold}).to_string())
        .bind(receipt.to_string()).execute(db).await?;
    sqlx::query("UPDATE account_characters SET account_id=$1 WHERE character_id=$2")
        .bind(other)
        .bind(sold)
        .execute(db)
        .await?;

    let through = if large { 23_i64 } else { 3 };
    for (actor, stream, through, conflicted) in [
        (owner, generation, through, false),
        (other, foreign_generation, 1, true),
    ] {
        sqlx::query("INSERT INTO pd_g9_streams(source_authority,account_id,stream_generation,admitted,recovery_generation,conflicted,highest_seen,stored_through,applied_through)
                     VALUES($1,$2,$3,true,3,$4,$5::bigint+$6,$5::bigint,$5::bigint)")
            .bind(source).bind(actor).bind(stream).bind(conflicted).bind(through).bind(if large { 0_i64 } else { 2 }).execute(db).await?;
    }
    let mut excluded = Vec::new();
    for (actor, stream, revision, character, experience, purged) in [
        (owner, generation, 1_i64, current, 100, false),
        (owner, generation, 2, sold, 203, false),
        (owner, generation, 3, current, 301, true),
        (other, foreign_generation, 1, sold, 401, false),
        (owner, generation, 5, current, 503, false),
    ]
    .into_iter()
    .chain(
        (4..=through)
            .filter(|&n| n != 5)
            .map(|n| (owner, generation, n, current, 100, false)),
    ) {
        let session = Uuid::now_v7();
        let segment = Uuid::now_v7();
        let record = json!({
            "world_id":world, "catalog_revision":"fixture.v1", "rare_drop_count":0,
            "character_revision":"1", "started_at":(now-120).to_string(),
            "ended_at":(now-60).to_string(), "duration_seconds":"60",
            "experience_gained":experience.to_string(), "experience_lost":"0",
            "places":[{"place_key":"place:cave","duration_seconds":"60"}], "loot":[], "supplies":[], "damage_dealt":[], "damage_taken":[],
            "healing_done":"0", "healing_received":"0", "monsters_killed":[], "party":null,
            "final_segment":true, "scope_diagnostic":"internal-sentinel"
        });
        sqlx::query("INSERT INTO pd_g9_records(source_authority,account_id,stream_generation,source_revision,record_kind,session_id,segment_id,business_id,segment_index,character_id,digest,canonical_bytes,record,resolved,expires_at,purged_at)
                     VALUES($1,$2,$3,$4::bigint,'HUNT_SEGMENT',$5,$6,$6,0,$7,decode(repeat('00',32),'hex'),$8,$9,true,$10,$11)")
            .bind(source).bind(actor).bind(stream).bind(revision).bind(session).bind(segment).bind(character)
            .bind((!purged).then_some(b"raw-record-sentinel".as_slice())).bind((!purged).then_some(record))
            .bind(now+1000).bind(purged.then_some(now)).execute(db).await?;
        if revision != 1 || actor != owner {
            excluded.push(session.to_string());
        }
    }

    let scope = Scope {
        authority: source.into(),
        account: owner.to_string(),
        world: Some(world.to_string()),
        character: Some(current.to_string()),
        character_revision: Some("1".into()),
        from_projection_revision: None,
        projection_revision: Some("12".into()),
        epoch: Some("1".into()),
        recovery: "3".into(),
        family: "pvp".into(),
    };
    let key = store::stream_key(&scope);
    let published = if large { 202_i64 } else { 2 };
    let observed = if large { now_ms } else { now_ms - 20_000 };
    sqlx::query("INSERT INTO pd_streams(stream_key,authority,account_id,family,progress,highest_seen,stored_through,applied_through,published_through,observed_ms,baseline_complete,watermark_recovery,recovery_high_water)
                 VALUES($1,$2,$3,'pvp',true,$5::bigint,$5::bigint,$5::bigint,$5::bigint,$4,true,3,3)")
        .bind(&key).bind(source).bind(&scope.account).bind(observed).bind(published).execute(db).await?;
    let removed = Uuid::now_v7();
    for revision in 1..=published {
        let kind = if revision == published {
            "REMOVE"
        } else {
            "UPSERT"
        };
        let death = if large && (revision == 1 || revision == published) {
            removed
        } else {
            Uuid::now_v7()
        };
        let event = json!({
            "death_occurrence_id":death, "role":"KILL", "counterpart_character_id":sold,
            "justification":"JUSTIFIED", "points_milli":0
        });
        sqlx::query("INSERT INTO pd_records(stream_key,source_revision,authority,recovery_generation,record_id,entity_key,character_id,scope_key,kind,occurred_ms,coverage_ms,digest,payload,expires_ms,ownership_revision)
                     VALUES($1,$2::bigint,$3,'3',$11,$4,$5,$6,$7,$8,$8,decode(repeat('00',32),'hex'),$9,$10,'1')")
            .bind(&key).bind(revision).bind(source).bind(death.to_string()).bind(current.to_string())
            .bind(store::subject_key(&scope)).bind(kind).bind(observed)
            .bind((kind == "UPSERT").then(|| event.to_string().into_bytes()))
            .bind(now_ms+1_000_000).bind(Uuid::now_v7().to_string()).execute(db).await?;
    }

    let login_scope = Scope {
        family: "game_login".into(),
        ..scope
    };
    sqlx::query("INSERT INTO pd_streams(stream_key,authority,account_id,family,progress,highest_seen,stored_through,applied_through,published_through,observed_ms,baseline_complete,watermark_recovery,recovery_high_water)
                 VALUES($1,$2,$3,'game_login',true,1,1,1,1,$4,true,3,3)")
        .bind(store::stream_key(&login_scope)).bind(source).bind(&login_scope.account)
        .bind(now_ms).execute(db).await?;
    let login = Uuid::now_v7();
    sqlx::query("INSERT INTO pd_game_logins(account_id,login_event_id,projection_epoch,recovery_generation,source_revision,entered_at)
                 VALUES($1,$2,1,3,1,$3)")
        .bind(owner).bind(login).bind(observed).execute(db).await?;

    let mut settings = Settings::from_lookup(|key| match key {
        "OTERYN_PLAYERDATA_JOURNAL_EXPORT_ENABLED"
        | "OTERYN_PLAYERDATA_HUNTS_READ"
        | "OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED"
        | "OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED" => Some("true".into()),
        "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY" | "PORTAL_PLAYERDATA_PROGRESS_SOURCE_AUTHORITY" => {
            Some(source.into())
        }
        "PORTAL_PLAYERDATA_JOURNAL_FAMILIES" => Some("pvp,game_login".into()),
        _ => None,
    });
    let export = serde_json::to_value(if large {
        assemble_with(db, owner, &settings).await?
    } else {
        crate::authority::tests::across_restore(db, owner, assemble_with(db, owner, &settings))
            .await?
    })?;
    if large {
        let hunts = &export["g9"]["hunts"];
        let pvp = &export["g11"]["pvp"];
        assert_eq!(
            (
                hunts["records"].as_array().map(Vec::len),
                pvp["records"].as_array().map(Vec::len)
            ),
            (Some(21), Some(200))
        );
        assert_eq!(hunts["availability"], "available");
        assert_eq!(pvp["availability"], "available");
        assert!(!pvp.to_string().contains(&removed.to_string()));
        // Hunts stop at the byte budget and are marked partial instead of failing the download.
        let size = |section: &serde_json::Value| -> usize {
            section["records"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|record| record.to_string().len())
                .sum()
        };
        let full = size(hunts) + size(&export["g9"]["rare_drops"]);
        settings.hunts_budget = full / 2;
        let bounded = serde_json::to_value(assemble_with(db, owner, &settings).await?)?;
        let hunts = &bounded["g9"]["hunts"];
        let kept = hunts["records"].as_array().map_or(0, Vec::len);
        assert_eq!(hunts["availability"], "partial");
        assert_eq!(bounded["g9"]["rare_drops"]["availability"], "partial");
        assert!(kept > 0 && kept < 21, "kept {kept} of 21 hunts");
        assert!(size(hunts) + size(&bounded["g9"]["rare_drops"]) <= full / 2);
        return Ok(());
    }
    assert_eq!(export["g9"]["hunts"]["availability"], "gap");
    let hunts = export["g9"]["hunts"]["records"]
        .as_array()
        .ok_or("missing hunts")?;
    assert_eq!(hunts.len(), 1);
    assert_eq!(hunts[0]["experience_gained"], 100);
    assert_eq!(export["g10"]["items"]["availability"], "unavailable");
    assert_eq!(export["g11"]["pvp"]["availability"], "stale");
    let events = export["g11"]["pvp"]["records"]
        .as_array()
        .ok_or("missing PvP")?;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["facts"]["role"], "KILL");
    assert_eq!(export["g11"]["quest"]["availability"], "unavailable");
    assert_eq!(export["g11"]["game_login"]["availability"], "available");
    assert_eq!(
        export["g11"]["game_login"]["records"][0]["login_event_id"],
        login.to_string()
    );
    let output = export.to_string();
    for key in [
        "canonical",
        "scope_diagnostic",
        "raw-record-sentinel",
        "source_revision",
        "counterpart_character_id",
        "stream_generation",
        "internal-sentinel",
    ] {
        assert!(!output.contains(key), "found forbidden export field {key}");
    }
    assert!(!output.contains(&sold.to_string()));
    assert!(excluded.iter().all(|id| !output.contains(id)));

    let foreign = serde_json::to_value(assemble_with(db, other, &settings).await?)?;
    assert_eq!(foreign["g9"]["hunts"]["availability"], "unavailable");
    assert_eq!(foreign["g9"]["hunts"]["records"], json!([]));
    assert_eq!(foreign["g11"]["pvp"]["records"], json!([]));

    sqlx::query("UPDATE pd_g9_streams SET conflicted=true WHERE account_id=$1")
        .bind(owner)
        .execute(db)
        .await?;
    let quarantined = serde_json::to_value(assemble_with(db, owner, &settings).await?)?;
    assert_eq!(quarantined["g9"]["hunts"]["availability"], "unavailable");
    assert_eq!(quarantined["g9"]["hunts"]["records"], json!([]));

    sqlx::query(
        "INSERT INTO pd_deleted_scopes(scope_digest,deleted_ms,expires_ms) VALUES($1,$2,$3)",
    )
    .bind(store::scope_digest(&owner.to_string(), None))
    .bind(now_ms)
    .bind(now_ms + 1_000_000)
    .execute(db)
    .await?;
    assert!(matches!(
        assemble_with(db, owner, &settings).await,
        Err(Error::Denied)
    ));
    Ok(())
}

#[tokio::test]
async fn exports_only_current_serveable_journal_data() -> TestResult {
    run_export(false).await
}

#[tokio::test]
async fn exports_only_live_progress_and_all_hunt_pages() -> TestResult {
    run_export(true).await
}

async fn run_export(large: bool) -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED journal export PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let schema = format!("pd_export_{}", Uuid::now_v7().simple());
    let admin = PgPoolOptions::new().connect(&url).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let pool = PgPoolOptions::new()
        .after_connect({
            let schema = schema.clone();
            move |connection, _| {
                let schema = schema.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(schema)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            }
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let result = exercise(&pool, large).await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    result
}

#[tokio::test]
async fn disabled_export_short_circuits_before_database_access() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
    assert!(matches!(
        assemble_with(&pool, Uuid::now_v7(), &Settings::from_lookup(|_| None)).await,
        Err(Error::Disabled)
    ));
    Ok(())
}
