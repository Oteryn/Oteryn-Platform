use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{Error, Receipt};

pub(super) async fn receipt_below_fence(
    tx: &mut Transaction<'_, Postgres>,
    generation: i64,
) -> Result<bool, Error> {
    // Read the floor in a separate statement after acquiring the lock so it
    // includes any notice that committed while this transaction was waiting.
    sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE")
        .fetch_one(&mut **tx)
        .await?;
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM character_restore_notices WHERE new_recovery_generation > $1)",
    )
    .bind(format!("{generation:020}"))
    .fetch_one(&mut **tx)
    .await?)
}

/// Reopen affected operations and carry unanswered reopens into a new notice.
/// Call once, in the same transaction that inserts the validated notice, while
/// holding the exclusive character restore fence and before taking intent locks.
/// The caller includes this count in the notice and rolls back if the receipt
/// exchange is unavailable. The command and every receipt's evidence stay intact.
pub async fn reopen_in(
    tx: &mut Transaction<'_, Postgres>,
    event: Uuid,
    restored: u64,
) -> Result<u64, Error> {
    if restored == 0 {
        return Err(Error::Invalid);
    }
    sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE")
        .fetch_one(&mut **tx)
        .await?;
    let valid: bool = sqlx::query_scalar(
        "SELECT new_recovery_generation > $2 FROM character_restore_notices WHERE restore_event_id=$1",
    )
    .bind(event)
    .bind(format!("{restored:020}"))
    .fetch_one(&mut **tx)
    .await?;
    if !valid {
        return Err(Error::Invalid);
    }

    // Reopen an operation if its current (highest revision) result was lost.
    // Its earlier receipts remain history. If only a historical result was
    // lost, keep the surviving current result. The cut also carries any
    // previously reopened operation that has yet to receive a terminal result.
    let inserted = sqlx::query(
        "WITH affected AS (
             SELECT DISTINCT operation_id FROM support_enforcement_results
             WHERE superseded_by_restore_event_id IS NULL AND recovery_generation >= $2
         ), latest AS (
             SELECT a.operation_id, r.recovery_generation >= $2 AS reopen
             FROM affected a CROSS JOIN LATERAL (
                 SELECT recovery_generation FROM support_enforcement_results
                 WHERE operation_id=a.operation_id AND superseded_by_restore_event_id IS NULL
                 ORDER BY receipt_revision DESC LIMIT 1
             ) r
         ), superseded AS (
             UPDATE support_enforcement_results r SET superseded_by_restore_event_id=$1
             FROM latest l
             WHERE r.operation_id=l.operation_id AND r.superseded_by_restore_event_id IS NULL
               AND (l.reopen OR r.recovery_generation >= $2)
         )
         INSERT INTO support_enforcement_restore_reopens(restore_event_id,operation_id)
         SELECT $1, operation_id FROM latest WHERE reopen
         UNION
         SELECT $1, operation_id FROM support_enforcement_restore_reopens
         WHERE resolved_receipt_revision IS NULL",
    )
    .bind(event)
    // The notice permits uint64; a cut above int64 cannot select any A3 receipt.
    .bind(i64::try_from(restored).ok())
    .execute(&mut **tx)
    .await?;
    Ok(inserted.rows_affected())
}

/// Count enforcement operations still waiting for terminal evidence for a
/// notice. The caller holds the exclusive restore fence through acknowledgement.
pub async fn outstanding_in(tx: &mut Transaction<'_, Postgres>, event: Uuid) -> Result<i64, Error> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM support_enforcement_restore_reopens
         WHERE restore_event_id=$1 AND resolved_receipt_revision IS NULL",
    )
    .bind(event)
    .fetch_one(&mut **tx)
    .await?)
}

pub(super) async fn resolve_in(
    tx: &mut Transaction<'_, Postgres>,
    receipt: &Receipt,
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE support_enforcement_restore_reopens SET resolved_receipt_revision=$2
         WHERE operation_id=$1 AND resolved_receipt_revision IS NULL",
    )
    .bind(receipt.operation_id)
    .bind(receipt.receipt_revision)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
