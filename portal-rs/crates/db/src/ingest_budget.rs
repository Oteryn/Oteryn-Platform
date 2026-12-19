//! Shared per-publisher HTTP route admission across portal processes.
use sqlx::{PgPool, Postgres, Transaction};

pub const WINDOW_SECONDS: i32 = 60;

pub async fn admit(
    db: &PgPool,
    publisher: &[u8],
    route: &str,
    limit: u16,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let denied_window = admit_in(&mut tx, publisher, route, limit).await?;
    tx.commit().await?;
    Ok(denied_window.is_none())
}

/// Charge the rolling budget and return the start of the saturated window on denial.
/// The caller can persist denial evidence before releasing the budget row lock.
pub async fn admit_in(
    tx: &mut Transaction<'_, Postgres>,
    publisher: &[u8],
    route: &str,
    limit: u16,
) -> Result<Option<f64>, sqlx::Error> {
    sqlx::query("INSERT INTO community_ingest_budgets(publisher,route) VALUES ($1,$2) ON CONFLICT DO NOTHING")
        .bind(publisher).bind(route).execute(&mut **tx).await?;
    // Lock before sampling time so waiting requests use the actual admission time.
    sqlx::query(
        "SELECT 1 FROM community_ingest_budgets WHERE publisher=$1 AND route=$2 FOR UPDATE",
    )
    .bind(publisher)
    .bind(route)
    .execute(&mut **tx)
    .await?;
    sqlx::query_scalar(
        "WITH moment AS MATERIALIZED (
            SELECT extract(epoch FROM clock_timestamp())::double precision AS now
        ), live AS (
            SELECT ARRAY(SELECT t FROM unnest(admitted_at) t
                         WHERE t > moment.now - $4) AS times, moment.now
            FROM community_ingest_budgets, moment WHERE publisher=$1 AND route=$2
        )
        UPDATE community_ingest_budgets b
        SET admitted_at=CASE WHEN cardinality(live.times)<$3
            THEN array_append(live.times,live.now) ELSE live.times END
        FROM live WHERE b.publisher=$1 AND b.route=$2
        RETURNING CASE WHEN cardinality(live.times)>=$3
            THEN coalesce(live.times[1],live.now) END",
    )
    .bind(publisher)
    .bind(route)
    .bind(i32::from(limit))
    .bind(f64::from(WINDOW_SECONDS))
    .fetch_one(&mut **tx)
    .await
}
