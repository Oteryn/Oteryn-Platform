use oteryn_db::outbox;
use sqlx::{AssertSqlSafe, PgPool, postgres::PgPoolOptions};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

// Count tuples visited by the production transaction, independent of machine speed.
async fn visits(pool: &PgPool) -> Result<i64> {
    sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(pool)
        .await?;
    let count = sqlx::query_scalar(
        "SELECT seq_tup_read + idx_tup_fetch FROM pg_stat_all_tables
         WHERE relid = 'outbox'::regclass",
    )
    .fetch_one(pool)
    .await?;
    Ok(count)
}

async fn isolated_outbox(url: &str) -> Result<(PgPool, String)> {
    let pool = PgPoolOptions::new().max_connections(1).connect(url).await?;
    let schema = format!("backlog_{}", sqlx::types::Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&pool)
        .await?;
    sqlx::query("SELECT set_config('search_path',$1,false)")
        .bind(&schema)
        .execute(&pool)
        .await?;
    Ok((pool, schema))
}

async fn backlog(state: &str) -> Result {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED outbox backlog test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let (pool, schema) = isolated_outbox(&url).await?;
    oteryn_db::MIGRATOR.run(&pool).await?;
    sqlx::query(
        "INSERT INTO outbox (kind, payload, idempotency_key, state)
         SELECT 'task', '{}', 'schedule:' || i, $1 FROM generate_series(1, 20000) i",
    )
    .bind(state)
    .execute(&pool)
    .await?;
    sqlx::query("ANALYZE outbox").execute(&pool).await?;
    let before = visits(&pool).await?;
    let bound = if state == "pending" {
        assert_eq!(outbox::claim(&pool, 16, 60).await?.len(), 16);
        160
    } else {
        outbox::schedule(&pool, "task", 1).await?;
        4000
    };
    let read = visits(&pool).await? - before;
    if state == "done" {
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM outbox WHERE state='done'")
            .fetch_one(&pool)
            .await?;
        assert_eq!(remaining, 19000);
    }
    oteryn_db::test_support::drop_fixture_schema(&pool, &schema).await?;
    assert!(
        read <= bound,
        "visited {read} tuples for a single batch (limit {bound})"
    );
    Ok(())
}

#[tokio::test]
async fn claim_bounds_pending_backlog_reads() -> Result {
    backlog("pending").await
}

#[tokio::test]
async fn prune_bounds_legacy_backlog_reads() -> Result {
    backlog("done").await
}

#[tokio::test]
async fn scheduled_failure_remains_visible_until_health_window_expires() -> Result {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (pool, schema) = isolated_outbox(&url).await?;
    oteryn_db::MIGRATOR.run_to(20261202103000, &pool).await?;

    sqlx::query(
        "INSERT INTO outbox (kind, payload, idempotency_key, schedule_slot, max_attempts)
         VALUES ('cleanup.rate-limits', '{}', 'schedule:1', 1, 1)",
    )
    .execute(&pool)
    .await?;
    let jobs = oteryn_db::test_support::claim_pre_mail_accounting(&pool, 1, 60).await?;
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    assert_eq!(
        sqlx::query(
            "UPDATE outbox SET state='dead', leased_until=NULL, last_error='cleanup failed',
                updated_at=now()
             WHERE id=$1 AND attempts=$2 AND attempts>=max_attempts
               AND state='running' AND leased_until>now()",
        )
        .bind(job.id)
        .bind(job.attempts)
        .execute(&pool)
        .await?
        .rows_affected(),
        1,
    );

    // Recent legacy failures may already exist when the retention index is installed.
    sqlx::query(
        "INSERT INTO outbox (kind, payload, idempotency_key, state, updated_at)
         SELECT 'cleanup.rate-limits', '{}', 'schedule:' || i, 'dead', now() - interval '6 days 23 hours'
         FROM generate_series(2, 20001) i",
    )
    .execute(&pool)
    .await?;
    oteryn_db::MIGRATOR.run(&pool).await?;
    sqlx::query("ANALYZE outbox").execute(&pool).await?;

    let before = visits(&pool).await?;
    outbox::schedule(&pool, &job.kind, 60).await?;
    let read = visits(&pool).await? - before;
    let visible: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM outbox WHERE id = $1 AND state = 'dead'
                        AND updated_at > statement_timestamp() - interval '7 days')",
    )
    .bind(job.id)
    .fetch_one(&pool)
    .await?;
    assert!(
        visible,
        "the next slot removed an incident within the health window"
    );
    assert!(read <= 4000, "pruning visited {read} recent dead tuples");

    sqlx::query("UPDATE outbox SET updated_at = now() - interval '7 days 1 hour' WHERE id = $1")
        .bind(job.id)
        .execute(&pool)
        .await?;
    outbox::schedule(&pool, &job.kind, 60).await?;
    let dead: (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE id = $1) FROM outbox WHERE state = 'dead'",
    )
    .bind(job.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(dead, (20_000, 0));

    oteryn_db::test_support::drop_fixture_schema(&pool, &schema).await?;
    Ok(())
}
