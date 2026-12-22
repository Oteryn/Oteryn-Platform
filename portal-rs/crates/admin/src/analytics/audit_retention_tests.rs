use crate::audit::control_tests::close;
use sqlx::{AssertSqlSafe, PgPool, postgres::PgPoolOptions};
use std::time::Duration;
use uuid::Uuid;

async fn seed<'e>(
    db: impl sqlx::PgExecutor<'e>,
    action: &str,
    age_hours: i32,
    count: i32,
) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "INSERT INTO audit_log (action, target, before, after, request_id, created_at)
         SELECT $1, '/admin/analytics', 'null', '{}', uuidv7(), now() - $2 * interval '1 hour'
         FROM generate_series(1, $3)
         RETURNING id",
    )
    .bind(action)
    .bind(age_hours)
    .bind(count)
    .fetch_all(db)
    .await
}

fn assert_refused(result: sqlx::Result<sqlx::postgres::PgQueryResult>) {
    let code = result.err().and_then(|error| {
        error
            .as_database_error()?
            .code()
            .map(|code| code.into_owned())
    });
    assert_eq!(code.as_deref(), Some("42501"));
}

#[tokio::test]
async fn expires_only_analytics_access_audit_in_bounded_batches()
-> Result<(), Box<dyn std::error::Error>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("analytics_retention_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let pool = PgPoolOptions::new()
        .connect_with(
            root.connect_options()
                .as_ref()
                .clone()
                .options([("search_path", &schema)]),
        )
        .await?;

    let result = async {
        let migrator = &oteryn_db::MIGRATOR;
        // Seed against the staging schema to exercise an upgrade.
        migrator.run_to(20261126110000, &pool).await?;
        let mut expired_ids = seed(&pool, "admin.analytics.read", 9624, 1000).await?;
        expired_ids.extend(seed(&pool, "admin.analytics.denied", 9624, 1).await?);
        let mut surviving = seed(&pool, "admin.analytics.read", 9599, 1).await?;
        surviving.extend(seed(&pool, "admin.analytics.denied", 9599, 1).await?);
        surviving.extend(seed(&pool, "admin.roles.changed", 9624, 1).await?);

        // The existing evidence writer assigns backdated repeatable-read
        // inserts to the current evidence day.
        let mut backfill = pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut *backfill)
            .await?;
        surviving.extend(seed(&mut *backfill, "admin.analytics.denied", 9648, 1).await?);
        backfill.commit().await?;
        surviving.sort_unstable();

        migrator.run(&pool).await?;
        // A statement touching a protected row fails atomically. The server reports
        // the error before it releases the row locks, and prune skips locked rows,
        // so end each refused statement with a rollback that is awaited.
        let mut refused = pool.begin().await?;
        assert_refused(
            sqlx::query("DELETE FROM audit_log WHERE id = ANY($1) OR id = ANY($2)")
                .bind(&surviving)
                .bind(&expired_ids[..1])
                .execute(&mut *refused)
                .await,
        );
        refused.rollback().await?;
        let mut refused = pool.begin().await?;
        assert_refused(
            sqlx::query("DELETE FROM audit_log WHERE id = ANY($1)")
                .bind(&expired_ids)
                .execute(&mut *refused)
                .await,
        );
        refused.rollback().await?;

        assert_eq!(super::audit_retention::prune(&pool).await?, 1000);

        // The timer must clear the remaining batch without any feed requests.
        super::audit_retention::start(pool.clone());
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut poll = tokio::time::interval(Duration::from_millis(25));
            loop {
                poll.tick().await;
                let old_entries_remain: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM audit_log WHERE id = ANY($1))",
                )
                .bind(&expired_ids)
                .fetch_one(&pool)
                .await?;
                if !old_entries_remain {
                    return Ok::<(), sqlx::Error>(());
                }
            }
        })
        .await??;
        assert_eq!(super::audit_retention::prune(&pool).await?, 0);
        let remaining: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM audit_log ORDER BY id")
            .fetch_all(&pool)
            .await?;
        assert_eq!(remaining, surviving);

        let evidence_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM audit_evidence_records WHERE id = ANY($1)")
                .bind(&expired_ids)
                .fetch_one(&pool)
                .await?;
        assert_eq!(evidence_count as usize, expired_ids.len());
        Ok(())
    }
    .await;

    close(pool, root, schema).await;
    result
}
