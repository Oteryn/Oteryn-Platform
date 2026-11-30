//! Read-only enforcement journal scan for the E7 operator alarm.

use sqlx::PgPool;
use std::sync::atomic::{AtomicI64, Ordering};
use uuid::Uuid;

const PAGE_SIZE: i64 = 1024;

#[derive(Debug)]
pub struct Scan {
    pool: PgPool,
    after: AtomicI64,
}

impl Scan {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            after: AtomicI64::new(0),
        }
    }

    /// Examine one indexed page and wrap at the end to revisit unresolved operations.
    pub async fn overdue(&self) -> Result<Vec<Uuid>, sqlx::Error> {
        let after = self.after.load(Ordering::Relaxed);
        // Publication time is the journal's created_at. As in reconciliation,
        // only receipts in the active restore epoch can satisfy the deadline.
        let rows: Vec<(i64, Option<Uuid>)> = sqlx::query_as(
            "SELECT c.position,
                    CASE WHEN c.created_at <= statement_timestamp() - interval '5 minutes'
                         AND (SELECT r.receipt_revision FROM support_enforcement_current_results r
                              WHERE r.operation_id = c.operation_id
                              ORDER BY r.receipt_revision DESC LIMIT 1) IS NULL
                         THEN c.operation_id END
             FROM (SELECT position, operation_id, created_at FROM support_enforcement_commands
                   WHERE position > $1 ORDER BY position LIMIT $2) c
             ORDER BY c.position",
        )
        .bind(after)
        .bind(PAGE_SIZE)
        .fetch_all(&self.pool)
        .await?;
        let next = if rows.len() == PAGE_SIZE as usize {
            rows.last().map_or(0, |row| row.0)
        } else {
            0
        };
        // Concurrent claims can repeat an alarm, but a late scan must not
        // replace progress made by another scan from the same cursor.
        let _ = self
            .after
            .compare_exchange(after, next, Ordering::Relaxed, Ordering::Relaxed);
        Ok(rows
            .into_iter()
            .filter_map(|(_, operation)| operation)
            .collect())
    }
}
