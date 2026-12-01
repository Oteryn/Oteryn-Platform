use super::Retention;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const ACCOUNT: Uuid = Uuid::from_u128(1);
const OTHER: Uuid = Uuid::from_u128(2);
const CHARACTER: Uuid = Uuid::from_u128(3);
const OTHER_CHARACTER: Uuid = Uuid::from_u128(4);
const DERIVED_MIGRATION: i64 = 20261128122400;

async fn with_db(test: impl AsyncFnOnce(sqlx::PgPool) -> TestResult) -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping PostgreSQL derived erasure test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let admin = PgPoolOptions::new().connect(&url).await?;
    let schema = format!("pd_retention_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let path = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    let result = test(pool.clone()).await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    result
}

async fn seed_account(pool: &sqlx::PgPool, id: Uuid) -> TestResult {
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale)
                 VALUES($1,$1::text || '@example.test','test','active','en')",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Seed linked hunt, access, drop, goal and report-note rows for each session.
async fn seed_session(
    pool: &sqlx::PgPool,
    account: Uuid,
    character: Uuid,
    revision: i64,
    count: i64,
) -> TestResult {
    sqlx::query(
        "WITH hunts AS (
            INSERT INTO pd_hunt_sessions
                (account_id,session_id,stream_generation,character_revision,character_id,
                 started_at,ended_at,expires_at,has_party,facts)
            SELECT $1,uuidv7(),uuidv7(),$3,$2,10,20,30,false,'{}'
            FROM generate_series(1,$4)
            RETURNING account_id,session_id,stream_generation,character_revision
         ), access AS (
            INSERT INTO pd_hunt_access
                (account_id,session_id,stream_generation,character_revision,complete,allowed)
            SELECT account_id,session_id,stream_generation,character_revision,true,true FROM hunts
         ), drops AS (
            INSERT INTO pd_drop_sessions
                (account_id,character_id,session_id,character_revision,projection_revision,
                 projection_epoch,recovery_generation,payload)
            SELECT $1,$2,session_id,$3,1,1,1,'{}' FROM hunts
         ), goals AS (
            INSERT INTO pd_progress_goals(id,account_id,character_id,ownership_cut,kind,entity_key,target)
            SELECT uuidv7(),$1,$2,'1:1:1:' || $3::text,'level','level',100 FROM hunts
         )
         INSERT INTO pd_report_notes(account_id,target_kind,target_id,body)
         SELECT $1,'session',session_id,'hunt note' FROM hunts",
    )
    .bind(account)
    .bind(character)
    .bind(revision)
    .bind(count)
    .execute(pool)
    .await?;
    Ok(())
}

async fn counts(
    pool: &sqlx::PgPool,
    account: Uuid,
) -> Result<(i64, i64, i64, i64, i64, i64), sqlx::Error> {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM pd_erasure_jobs WHERE account_id=$1::text),
                (SELECT count(*) FROM pd_hunt_sessions WHERE account_id=$1),
                (SELECT count(*) FROM pd_hunt_access WHERE account_id=$1),
                (SELECT count(*) FROM pd_drop_sessions WHERE account_id=$1),
                (SELECT count(*) FROM pd_progress_goals WHERE account_id=$1),
                (SELECT count(*) FROM pd_report_notes WHERE account_id=$1)",
    )
    .bind(account)
    .fetch_one(pool)
    .await
}

#[tokio::test]
async fn derived_erasure_backfills_legacy_closed_account_and_drains_in_batches() -> TestResult {
    with_db(async |pool| {
        let prior = oteryn_db::MIGRATOR
            .iter()
            .filter(|m| m.version < DERIVED_MIGRATION)
            .map(|m| m.version)
            .max()
            .ok_or("missing pre-upgrade migrations")?;
        oteryn_db::MIGRATOR.run_to(prior, &pool).await?;
        seed_account(&pool, ACCOUNT).await?;
        seed_account(&pool, OTHER).await?;
        seed_session(&pool, ACCOUNT, CHARACTER, 9, 513).await?;
        seed_session(&pool, OTHER, CHARACTER, 11, 1).await?;
        sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
            .bind(ACCOUNT)
            .execute(&pool)
            .await?;
        // A legacy worker already acknowledged the job.
        sqlx::query("DELETE FROM pd_erasure_jobs WHERE account_id=$1::text")
            .bind(ACCOUNT)
            .execute(&pool)
            .await?;
        oteryn_db::migrate(&pool).await?;
        let worker = Retention(pool.clone());
        let mut previous = counts(&pool, ACCOUNT).await?;
        assert_eq!(
            previous,
            (1, 513, 513, 513, 513, 513),
            "backfill only queues work"
        );
        for _ in 0..4 {
            worker.expire_batch().await?;
            let state = counts(&pool, ACCOUNT).await?;
            assert_eq!(
                state.0,
                i64::from(state.1 + state.2 + state.3 + state.4 + state.5 > 0)
            );
            assert!(previous.1 - state.1 <= 512);
            assert!(previous.3 - state.3 <= 512);
            assert!(previous.4 - state.4 <= 512);
            assert!(previous.5 - state.5 <= 512);
            if state.0 == 0 {
                break;
            }
            previous = state;
        }
        assert_eq!(counts(&pool, ACCOUNT).await?, (0, 0, 0, 0, 0, 0));
        assert_eq!(counts(&pool, OTHER).await?, (0, 1, 1, 1, 1, 1));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn derived_erasure_transfer_keeps_other_characters_and_post_cut_data() -> TestResult {
    with_db(async |pool| {
        oteryn_db::migrate(&pool).await?;
        seed_account(&pool, ACCOUNT).await?;
        seed_account(&pool, OTHER).await?;
        seed_session(&pool, ACCOUNT, CHARACTER, 9, 513).await?;
        seed_session(&pool, ACCOUNT, CHARACTER, 11, 1).await?;
        seed_session(&pool, ACCOUNT, OTHER_CHARACTER, 9, 1).await?;
        seed_session(&pool, OTHER, CHARACTER, 9, 1).await?;
        sqlx::query(
            "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,
             target_account_id,binding_json,intent_json,state,receipt_json)
             VALUES(uuidv7(),uuidv7(),'transfer','TransferCharacterOwnership',$1,$2,
                    jsonb_build_object('character_id',$3::uuid)::text,'{}',
                    'TERMINAL',jsonb_build_object('outcome','COMMITTED','result_code','CHAR_CMD_OK',
                    'from_account_id',$1,'to_account_id',$2,'character_id',$3::uuid,
                    'character_revision','10','decided_at','1795000000')::text)",
        )
        .bind(ACCOUNT)
        .bind(OTHER)
        .bind(CHARACTER)
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO pd_report_notes(account_id,target_kind,target_id,body,created_at,updated_at)
             VALUES ($1,'character',$2,'old character note',to_timestamp(1794999999),to_timestamp(1794999999)),
                    ($1,'character',$3,'other character note',to_timestamp(1794999999),to_timestamp(1794999999))",
        )
        .bind(ACCOUNT)
        .bind(CHARACTER)
        .bind(OTHER_CHARACTER)
        .execute(&pool)
        .await?;
        // The owner journal can supply session lineage without a hunt projection.
        sqlx::query(
            "WITH sessions AS (
                INSERT INTO pd_g9_records
                    (source_authority,account_id,stream_generation,source_revision,record_kind,
                     session_id,segment_id,business_id,segment_index,character_id,digest,canonical_bytes,record,expires_at)
                SELECT 'test',$1,uuidv7(),1,'HUNT_SEGMENT',uuidv7(),uuidv7(),uuidv7(),0,$2,
                       sha256('test'),'test',jsonb_build_object('character_revision',revision),
                       floor(extract(epoch FROM now()))::bigint + 86400
                FROM (VALUES ('9'),('11')) AS cuts(revision)
                RETURNING session_id,record
             )
             INSERT INTO pd_report_notes(account_id,target_kind,target_id,body)
             SELECT $1,'session',session_id,'journal note ' || (record->>'character_revision')
             FROM sessions",
        )
        .bind(ACCOUNT)
        .bind(CHARACTER)
        .execute(&pool)
        .await?;
        let worker = Retention(pool.clone());
        let before = counts(&pool, ACCOUNT).await?;
        worker.expire_batch().await?;
        let first = counts(&pool, ACCOUNT).await?;
        assert_eq!(first.0, 1, "affected derivatives must keep the job pending");
        assert_eq!(before.5 - first.5, 512, "the worker must make bounded progress");
        for _ in 0..3 {
            worker.expire_batch().await?;
        }
        assert_eq!(counts(&pool, ACCOUNT).await?, (0, 2, 2, 2, 2, 4));
        assert_eq!(counts(&pool, OTHER).await?, (0, 1, 1, 1, 1, 1));
        let survivors: Vec<(Uuid, i64)> = sqlx::query_as(
            "SELECT character_id,character_revision::bigint FROM pd_hunt_sessions
             WHERE account_id=$1 ORDER BY character_id",
        )
        .bind(ACCOUNT)
        .fetch_all(&pool)
        .await?;
        assert_eq!(survivors, [(CHARACTER, 11), (OTHER_CHARACTER, 9)]);
        let notes: Vec<String> = sqlx::query_scalar(
            "SELECT body FROM pd_report_notes WHERE account_id=$1 ORDER BY body",
        )
        .bind(ACCOUNT)
        .fetch_all(&pool)
        .await?;
        assert_eq!(notes, ["hunt note", "hunt note", "journal note 11", "other character note"]);
        Ok(())
    }).await
}
