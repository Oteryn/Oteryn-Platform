//! Transactional, at-least-once job delivery. Handlers must make their effects idempotent.

pub use sqlx::types::{Uuid, time::OffsetDateTime};
use sqlx::{Connection, QueryBuilder};
pub use sqlx::{Error, PgPool, Postgres, Transaction};
use std::time::Duration;

/// A claim's attempt number fences acknowledgements from expired owners.
#[derive(Debug, Clone)]
pub struct Job {
    pub id: Uuid,
    pub kind: String,
    /// JSON text, decoded and validated by the owning domain handler.
    pub payload: String,
    pub attempts: i32,
}

/// Enqueues atomically with the caller's domain changes. Duplicate keys preserve the original job.
/// Invalid JSON, blank kinds/keys and invalid attempt limits are refused by PostgreSQL.
pub async fn enqueue(
    tx: &mut Transaction<'_, Postgres>,
    kind: &str,
    payload: &str,
    key: &str,
    run_after: OffsetDateTime,
    max_attempts: i32,
) -> Result<Uuid, Error> {
    enqueue_on(tx, kind, payload, key, run_after, max_attempts).await
}

/// `enqueue` on the connection of a transaction the caller owns, such as a
/// budgeted `transaction::BudgetTx`.
pub async fn enqueue_on(
    connection: &mut sqlx::PgConnection,
    kind: &str,
    payload: &str,
    key: &str,
    run_after: OffsetDateTime,
    max_attempts: i32,
) -> Result<Uuid, Error> {
    sqlx::query_scalar(
        "INSERT INTO outbox (kind, payload, idempotency_key, run_after, max_attempts)
         VALUES ($1, $2::text::jsonb, $3, $4, $5)
         ON CONFLICT (kind, idempotency_key) DO UPDATE SET idempotency_key = outbox.idempotency_key
         RETURNING id",
    )
    .bind(kind)
    .bind(payload)
    .bind(key)
    .bind(run_after)
    .bind(max_attempts)
    .fetch_one(connection)
    .await
}

/// Claims a bounded batch without waiting for other workers' row locks.
pub async fn claim(pool: &PgPool, batch: i64, lease_seconds: i32) -> Result<Vec<Job>, Error> {
    claim_with_deadline(pool, batch, lease_seconds, Duration::from_secs(30)).await
}

/// Bounds acquisition, SQL execution and commit; timeout closes the dedicated connection.
pub async fn claim_with_deadline(
    pool: &PgPool,
    batch: i64,
    lease_seconds: i32,
    budget: Duration,
) -> Result<Vec<Job>, Error> {
    claim_excluding_with_deadline(pool, batch, lease_seconds, budget, &[]).await
}

/// Disabled consumers are excluded before claiming, without spending retries or
/// starving deliverable jobs behind a backlog of disabled work.
pub async fn claim_excluding_with_deadline(
    pool: &PgPool,
    batch: i64,
    lease_seconds: i32,
    budget: Duration,
    disabled: &[String],
) -> Result<Vec<Job>, Error> {
    claim_filtered_with_deadline(pool, batch, lease_seconds, budget, disabled, |_| {}).await
}

#[derive(Debug)]
pub struct CoinRefundScope {
    pub environment: String,
    pub merchant: Option<String>,
}

impl CoinRefundScope {
    /// Match the durable order and capture before consuming an attempt.
    pub fn restrict_claim(&self, query: &mut QueryBuilder<Postgres>) {
        query
            .push(
                " AND (kind <> 'payments.coin_refund' OR EXISTS (
                SELECT FROM coin_purchase_orders purchase
                WHERE purchase.id=CASE WHEN pg_input_is_valid(outbox.idempotency_key,'uuid')
                                       THEN outbox.idempotency_key::uuid END
                  AND purchase.environment=",
            )
            .push_bind(&self.environment)
            .push(" AND (")
            .push_bind(self.merchant.as_deref())
            .push(
                "::text IS NULL OR EXISTS (
                SELECT FROM stripe_capture_evidence capture
                WHERE capture.order_id=purchase.id AND capture.environment=purchase.environment
                    AND capture.merchant=",
            )
            .push_bind(self.merchant.as_deref())
            .push("))))");
    }
}

pub async fn claim_with_coin_refund_scope(
    pool: &PgPool,
    batch: i64,
    lease_seconds: i32,
    budget: Duration,
    disabled: &[String],
    refund_scope: Option<&CoinRefundScope>,
) -> Result<Vec<Job>, Error> {
    claim_filtered_with_deadline(pool, batch, lease_seconds, budget, disabled, |query| {
        if let Some(scope) = refund_scope {
            scope.restrict_claim(query);
        }
    })
    .await
}

/// Apply a trusted domain predicate to both claim and expired-lease eligibility.
/// The predicate appends a conjunct against the outer `outbox` row.
pub async fn claim_filtered_with_deadline(
    pool: &PgPool,
    batch: i64,
    lease_seconds: i32,
    budget: Duration,
    disabled: &[String],
    filter: impl Fn(&mut QueryBuilder<Postgres>),
) -> Result<Vec<Job>, Error> {
    if !(1..=1000).contains(&batch) || !(1..=86400).contains(&lease_seconds) {
        return Err(Error::Protocol(
            "invalid outbox batch or lease duration".into(),
        ));
    }
    let mut acquired = StageConnection(None);
    let result = tokio::time::timeout(budget, async {
        let connection = acquired.0.insert(pool.acquire().await?);
        let mut tx = connection.begin().await?;
        // Closing a client socket need not interrupt a PostgreSQL lock wait
        // immediately. A server-side timeout also cancels the blocked statement.
        sqlx::query("SELECT set_config('statement_timeout', $1, true), set_config('lock_timeout', $1, true)")
            .bind(format!("{}ms", budget.as_millis().max(1)))
            .execute(&mut *tx)
            .await?;
        // Exhausted jobs also become dead after a crash on their final attempt.
        let mut exhausted = QueryBuilder::new(
            "WITH exhausted AS (
           SELECT id FROM outbox WHERE state = 'running' AND leased_until <= now()
             AND attempts - mail_attempts_credited >= max_attempts AND NOT (kind = ANY(",
        );
        exhausted.push_bind(disabled).push("))");
        filter(&mut exhausted);
        exhausted
            .push(" ORDER BY leased_until FOR UPDATE SKIP LOCKED LIMIT ")
            .push_bind(batch)
            .push(
                ")
         UPDATE outbox o SET state = 'dead', leased_until = NULL,
           last_error = 'lease expired on final attempt', updated_at = now()
         FROM exhausted WHERE o.id = exhausted.id",
            )
            .build()
            .execute(&mut *tx)
            .await?;

        let mut due = QueryBuilder::new(
            "WITH due AS (
           SELECT id FROM outbox WHERE state IN ('pending','running') AND NOT (kind = ANY(",
        );
        due.push_bind(disabled).push(
            ")) AND ((state = 'pending' AND run_after <= now()) OR
             (state = 'running' AND leased_until <= now() AND attempts - mail_attempts_credited < max_attempts))",
        );
        filter(&mut due);
        let rows: Vec<(Uuid, String, String, i32)> = due
            .push(" ORDER BY run_after, id FOR UPDATE SKIP LOCKED LIMIT ")
            .push_bind(batch)
            .push(
                ")
         UPDATE outbox o SET state = 'running', attempts = attempts + 1,
           leased_until = now() + make_interval(secs => ",
            )
            .push_bind(f64::from(lease_seconds))
            .push(
                "), updated_at = now()
         FROM due WHERE o.id = due.id RETURNING o.id, o.kind, o.payload::text, o.attempts",
            )
            .build_query_as()
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows
            .into_iter()
            .map(|(id, kind, payload, attempts)| Job {
                id,
                kind,
                payload,
                attempts,
            })
            .collect())
    })
    .await;
    if result.is_ok() {
        // Completed work (including a rolled-back database error) can reuse
        // its pooled session. Cancellation instead closes it via the guard.
        drop(acquired.0.take());
    }
    result
        .map_err(|_| Error::Protocol("outbox claiming deadline exceeded".into()))?
        .map_err(|error| stage_error("claiming", error))
}

/// Extends a live lease only while its original claim still owns it.
/// Payment review uses `updated_at` to track delivery changes. A heartbeat only extends the lease.
pub async fn renew(pool: &PgPool, job: &Job, lease_seconds: i32) -> Result<bool, Error> {
    if !(1..=86400).contains(&lease_seconds) {
        return Err(Error::Protocol("invalid outbox lease duration".into()));
    }
    Ok(sqlx::query(
        "UPDATE outbox SET leased_until = now() + make_interval(secs => $3)
         WHERE id = $1 AND attempts = $2 AND state = 'running' AND leased_until > now()",
    )
    .bind(job.id)
    .bind(job.attempts)
    .bind(f64::from(lease_seconds))
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// Finishes a live claim. Unknown kinds bypass retries. Retry delay is capped at one hour,
/// with equal jitter in the upper half of the exponential window; errors are size bounded.
pub async fn finish(
    pool: &PgPool,
    job: &Job,
    error: Option<&str>,
    permanent: bool,
) -> Result<bool, Error> {
    sqlx::query_scalar(
        "WITH finished AS (
         UPDATE outbox SET
           state = CASE WHEN $3::text IS NULL THEN 'done'
                        WHEN $4 OR attempts - mail_attempts_credited >= max_attempts THEN 'dead' ELSE 'pending' END,
           run_after = CASE WHEN $3::text IS NULL THEN run_after ELSE
             now() + make_interval(secs => LEAST(3600.0, power(2.0, LEAST(attempts - mail_attempts_credited, 12))) * (0.5 + random() * 0.5)) END,
           leased_until = NULL, last_error = left($3, 2048), updated_at = now()
         WHERE id = $1 AND attempts = $2 AND state = 'running' AND leased_until > now()
         RETURNING kind, schedule_slot, updated_at
         ), recorded AS (
           INSERT INTO outbox_schedule_success (kind, completed_at)
           SELECT kind, updated_at FROM finished WHERE $3::text IS NULL AND schedule_slot IS NOT NULL
           ON CONFLICT (kind) DO UPDATE
           SET completed_at = greatest(outbox_schedule_success.completed_at, EXCLUDED.completed_at)
         )
         SELECT EXISTS(SELECT 1 FROM finished)",
    )
    .bind(job.id)
    .bind(job.attempts)
    .bind(error)
    .bind(permanent)
    .fetch_one(pool)
    .await
}

/// Record that this invitation claim is about to try SMTP. An expired or
/// replaced owner must never start delivery after losing its claim.
pub async fn start_invitation_delivery(pool: &PgPool, job: &Job) -> Result<bool, Error> {
    Ok(sqlx::query(
        "UPDATE outbox SET mail_delivery_attempt=attempts
         WHERE id=$1 AND kind=$3 AND mail_cancelled_at IS NULL
           AND attempts=$2 AND state='running' AND leased_until>clock_timestamp()",
    )
    .bind(job.id)
    .bind(job.attempts)
    .bind(&job.kind)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// Release an invitation claim without charging its delivery budget. The
/// monotonically increasing claim number remains the acknowledgement fence.
pub async fn defer_invitation(pool: &PgPool, job: &Job) -> Result<bool, Error> {
    defer_invitation_with_reason(pool, job, None).await
}

pub async fn defer_invitation_with_reason(
    pool: &PgPool,
    job: &Job,
    reason: Option<&str>,
) -> Result<bool, Error> {
    Ok(sqlx::query(
        "UPDATE outbox SET state='pending', mail_attempts_credited=mail_attempts_credited+1,
            run_after=CASE WHEN mail_wake_attempt=attempts THEN clock_timestamp()
                           ELSE clock_timestamp()+interval '1 minute' END,
            leased_until=NULL,last_error=$4,updated_at=clock_timestamp()
         WHERE id=$1 AND kind=$3 AND mail_cancelled_at IS NULL
           AND attempts=$2 AND state='running' AND leased_until>clock_timestamp()",
    )
    .bind(job.id)
    .bind(job.attempts)
    .bind(&job.kind)
    .bind(reason)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// Counts for metrics exporters, including zero values for empty states. No payloads or errors.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub pending: i64,
    pub running: i64,
    pub done: i64,
    pub dead: i64,
}

pub async fn counts(pool: &PgPool) -> Result<Counts, Error> {
    let (pending, running, done, dead) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE state = 'pending'), count(*) FILTER (WHERE state = 'running'),
         count(*) FILTER (WHERE state = 'done'), count(*) FILTER (WHERE state = 'dead') FROM outbox",
    ).fetch_one(pool).await?;
    Ok(Counts {
        pending,
        running,
        done,
        dead,
    })
}

/// A database-clock schedule slot makes concurrent schedulers and restarts deduplicate.
pub async fn schedule(pool: &PgPool, kind: &str, interval_seconds: i32) -> Result<(), Error> {
    schedule_with_deadline(pool, kind, interval_seconds, Duration::from_secs(30)).await
}

/// Bounds the complete scheduling transaction, including acquisition and commit.
pub async fn schedule_with_deadline(
    pool: &PgPool,
    kind: &str,
    interval_seconds: i32,
    budget: Duration,
) -> Result<(), Error> {
    if interval_seconds <= 0 {
        return Err(Error::Protocol("schedule interval must be positive".into()));
    }
    let mut acquired = StageConnection(None);
    let result = tokio::time::timeout(budget, async {
        let connection = acquired.0.insert(pool.acquire().await?);
        let mut tx = connection.begin().await?;
        // Closing a client socket need not interrupt a PostgreSQL lock wait
        // immediately. A server-side timeout also cancels the blocked statement.
        sqlx::query("SELECT set_config('statement_timeout', $1, true), set_config('lock_timeout', $1, true)")
            .bind(format!("{}ms", budget.as_millis().max(1)))
            .execute(&mut *tx)
            .await?;
        // Compute the slot after earlier schedulers commit so a delayed scheduler
        // cannot recreate a completed slot that a newer scheduler already pruned.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('outbox-schedule:' || current_schema() || ':' || $1::text, 0))")
            .bind(kind)
            .execute(&mut *tx)
            .await?;
        // Delete the locked tuple locations directly so the delete itself also
        // stays bounded when the planner would favor a hash join on job IDs.
        // The operations health page reads dead jobs by updated_at for seven days.
        sqlx::query(
            "WITH slot AS (
             SELECT floor(extract(epoch FROM statement_timestamp()) / $2)::bigint AS current_slot
         ), expired AS (
             SELECT ctid FROM outbox
             WHERE kind = $1 AND state IN ('done', 'dead') AND (schedule_slot IS NOT NULL OR payload = '{}'::jsonb)
                 AND (CASE WHEN state = 'dead' THEN updated_at ELSE '-infinity'::timestamptz END)
                     <= statement_timestamp() - interval '7 days'
                 AND coalesce(schedule_slot::numeric, substring(idempotency_key FROM '^schedule:([0-9]+)$')::numeric)
                     < (SELECT current_slot FROM slot)
             ORDER BY (CASE WHEN state = 'dead' THEN updated_at ELSE '-infinity'::timestamptz END),
                      coalesce(schedule_slot::numeric, substring(idempotency_key FROM '^schedule:([0-9]+)$')::numeric)
             LIMIT 1000 FOR UPDATE SKIP LOCKED
         ), pruned AS (
             DELETE FROM outbox WHERE ctid = ANY(ARRAY(SELECT ctid FROM expired))
         )
         INSERT INTO outbox (kind, payload, idempotency_key, schedule_slot)
         SELECT $1, '{}'::jsonb, 'schedule:' || current_slot::text, current_slot FROM slot
         ON CONFLICT (kind, idempotency_key) DO NOTHING",
        )
        .bind(kind)
        .bind(interval_seconds)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    })
    .await;
    if result.is_ok() {
        drop(acquired.0.take());
    }
    result
        .map_err(|_| Error::Protocol("outbox scheduling deadline exceeded".into()))?
        .map_err(|error| stage_error("scheduling", error))
}

// Re-export the query and pool builders for domain repositories and integration harnesses.
pub use sqlx::{AssertSqlSafe, postgres::PgPoolOptions, query, query_as, query_scalar};

/// Shared asynchronous result used by periodic domain cleanup handlers.
pub type CleanupFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>;

/// Implemented by session, token and support retention repositories.
pub trait Cleanup: std::fmt::Debug + Send + Sync {
    fn clean(&self) -> CleanupFuture<'_>;
}

// Include the affected stage and retain the cause for server-side failures.
fn stage_error(stage: &str, error: Error) -> Error {
    if error
        .as_database_error()
        .is_some_and(|error| matches!(error.code().as_deref(), Some("57014" | "55P03")))
    {
        Error::Protocol(format!("outbox {stage} deadline exceeded: {error}"))
    } else {
        Error::Protocol(format!("outbox {stage} failed: {error}"))
    }
}

// Dropping a stage, whether for its deadline or worker shutdown, must never
// return still-blocked work to the shared pool. Keep the permit until that drop.
struct StageConnection(Option<sqlx::pool::PoolConnection<Postgres>>);
impl Drop for StageConnection {
    fn drop(&mut self) {
        if let Some(connection) = self.0.take() {
            drop(connection.detach());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn postgres_prunes_old_dead_scheduler_slots_only()
    -> Result<(), Box<dyn std::error::Error>> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let root = PgPool::connect(&url).await?;
        let schema = format!("outbox_retention_{}", Uuid::now_v7().simple());
        query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await?;
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        query("SELECT set_config('search_path',$1,false)")
            .bind(&schema)
            .execute(&pool)
            .await?;
        crate::migrate(&pool).await?;
        query(
            r#"INSERT INTO outbox(kind,payload,idempotency_key,state,schedule_slot) VALUES
            ('recurring','{}','schedule:1','dead',1),
            ('recurring','{}','schedule:2','dead',NULL),
            ('recurring','{}','schedule:3','pending',3),
            ('recurring','{}','domain-key','dead',NULL),
            ('recurring','{"domain":true}','schedule:4','dead',NULL),
            ('recurring','{}','schedule:9223372036854775807','dead',9223372036854775807),
            ('other','{}','schedule:1','dead',1)"#,
        )
        .execute(&pool)
        .await?;
        query("UPDATE outbox SET updated_at = now() - interval '8 days' WHERE state = 'dead'")
            .execute(&pool)
            .await?;
        schedule(&pool, "recurring", 60).await?;
        let retained: Vec<String> = query_scalar(
            "SELECT kind||':'||idempotency_key FROM outbox
            WHERE state='dead' OR idempotency_key='schedule:3' ORDER BY 1",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            retained,
            [
                "other:schedule:1",
                "recurring:domain-key",
                "recurring:schedule:3",
                "recurring:schedule:4",
                "recurring:schedule:9223372036854775807"
            ]
        );
        assert!(schedule(&pool, "recurring", 0).await.is_err());
        pool.close().await;
        crate::test_support::drop_fixture_schema(&root, &schema).await?;
        Ok(())
    }
}
