use super::{Error, Postgres, Transaction, Uuid};

/// Result ingestion takes the shared lock before locking an operation; the
/// restore-notice owner takes it exclusively before changing any domain state.
pub(crate) async fn lock_restore(
    tx: &mut Transaction<'_, Postgres>,
    exclusive: bool,
) -> Result<(), Error> {
    let sql = if exclusive {
        "SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE"
    } else {
        "SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE"
    };
    sqlx::query(sql).fetch_one(&mut **tx).await?;
    Ok(())
}

/// Hold the restore lock through expiry publication. Take it before the
/// journal counter, in the same order as receipt ingestion. A false result
/// means that a restore notice is still being reconciled.
pub async fn lock_expiry_publication(tx: &mut Transaction<'_, Postgres>) -> Result<bool, Error> {
    lock_restore(tx, false).await?;
    // Character receipt reconciliation can set acknowledged_at while other
    // restore participants still have open work.
    Ok(sqlx::query_scalar(
        "SELECT NOT EXISTS (
             SELECT 1 FROM character_restore_notices WHERE acknowledged_at IS NULL
         ) AND NOT EXISTS (
             SELECT 1 FROM character_restore_notices n
             JOIN store_reconcile_state s USING (restore_event_id)
             WHERE s.resolved_receipt_id IS NULL
         ) AND NOT EXISTS (
             SELECT 1 FROM support_enforcement_reopens o WHERE NOT EXISTS (
                 SELECT 1 FROM support_enforcement_replacement_results r
                 WHERE r.operation_id=o.operation_id AND r.terminal
                   AND r.result_epoch >= o.new_generation
             )
         )",
    )
    .fetch_one(&mut **tx)
    .await?)
}

/// Register the enforcement work for a verified notice in the notice owner's
/// transaction. The owner must already hold the exclusive restore lock and
/// have inserted the notice. Roll back the entire notice if this returns an
/// error. An exact retry returns the original number of reopened operations.
pub async fn reopen_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    event: Uuid,
    restored: u64,
    generation: u64,
) -> Result<i64, Error> {
    if restored == 0 || generation <= restored {
        return Err(Error::Invalid);
    }
    lock_restore(tx, true).await?;
    let Ok(generation) = i64::try_from(generation) else {
        // The character notice uses u64. A generation outside the A3 range
        // cannot carry enforcement reopens, but an unrelated restore can proceed.
        let affected: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM (
                    SELECT DISTINCT ON (operation_id) recovery_generation
                    FROM support_enforcement_current_results
                    ORDER BY operation_id, receipt_revision DESC
                ) latest WHERE recovery_generation >= $1::text::numeric
             ) OR EXISTS (
                SELECT 1 FROM support_enforcement_reopens reopen
                WHERE NOT EXISTS (
                    SELECT 1 FROM support_enforcement_replacement_results r
                    WHERE r.operation_id=reopen.operation_id AND r.terminal
                      AND r.result_epoch >= reopen.new_generation
                )
             )",
        )
        .bind(restored.to_string())
        .fetch_one(&mut **tx)
        .await?;
        return if affected { Err(Error::Invalid) } else { Ok(0) };
    };
    let restored = i64::try_from(restored).map_err(|_| Error::Invalid)?;
    if let Some(prior) = sqlx::query_as::<_, (i64, i64)>(
        "SELECT restored_generation, new_generation FROM support_enforcement_restore_events
         WHERE restore_event_id=$1",
    )
    .bind(event)
    .fetch_optional(&mut **tx)
    .await?
    {
        if prior != (restored, generation) {
            return Err(Error::Conflict);
        }
        return Ok(sqlx::query_scalar(
            "SELECT count(*) FROM support_enforcement_reopens WHERE new_generation=$1",
        )
        .bind(generation)
        .fetch_one(&mut **tx)
        .await?);
    }

    let registered = sqlx::query(
        "INSERT INTO support_enforcement_restore_events
             (restore_event_id, restored_generation, new_generation)
         SELECT restore_event_id, $2, $3 FROM character_restore_notices
         WHERE restore_event_id=$1 AND new_recovery_generation=$4
           AND acknowledged_at IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM character_restore_notices WHERE new_recovery_generation>$4
           )
         ON CONFLICT DO NOTHING",
    )
    .bind(event)
    .bind(restored)
    .bind(generation)
    .bind(format!("{generation:020}"))
    .execute(&mut **tx)
    .await?;
    if registered.rows_affected() != 1 {
        return Err(Error::Conflict);
    }

    // Only the highest revision defines the operation's current state. Losing
    // a late, lower revision does not undo a surviving result. Carry unresolved
    // reopens forward even when Game has not sent a replacement.
    let reopened = sqlx::query(
        "INSERT INTO support_enforcement_reopens (operation_id, new_generation)
         SELECT affected.operation_id, $1 FROM (
             SELECT candidate.operation_id FROM support_enforcement_current_results candidate
             WHERE candidate.recovery_generation >= $2 AND NOT EXISTS (
                 SELECT 1 FROM support_enforcement_current_results later
                 WHERE later.operation_id=candidate.operation_id
                   AND later.receipt_revision > candidate.receipt_revision
             )
             UNION
             SELECT reopen.operation_id FROM support_enforcement_reopens reopen
             WHERE NOT EXISTS (
                 SELECT 1 FROM support_enforcement_replacement_results r
                 WHERE r.operation_id=reopen.operation_id AND r.terminal
                   AND r.result_epoch >= reopen.new_generation
             )
         ) affected",
    )
    .bind(generation)
    .bind(restored)
    .execute(&mut **tx)
    .await?;
    // Original evidence retains the exact restore event which superseded it,
    // including a lost historical receipt whose operation did not reopen.
    sqlx::query(
        "UPDATE support_enforcement_results r SET superseded_by_restore_event_id=$1
         WHERE r.superseded_by_restore_event_id IS NULL
           AND (r.recovery_generation >= $2 OR EXISTS (
               SELECT 1 FROM support_enforcement_reopens o
               WHERE o.operation_id=r.operation_id AND o.new_generation=$3
           ))",
    )
    .bind(event)
    .bind(restored)
    .bind(generation)
    .execute(&mut **tx)
    .await?;
    i64::try_from(reopened.rows_affected()).map_err(|_| Error::Encoding)
}

/// Count operations still awaiting a terminal replacement for this notice.
/// The notice owner calls this under its exclusive restore lock before
/// acknowledging. A terminal receipt can resolve several overlapping notices.
pub async fn outstanding_count_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    event: Uuid,
) -> Result<i64, Error> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM support_enforcement_restore_events event
         JOIN support_enforcement_reopens reopen USING (new_generation)
         WHERE event.restore_event_id=$1 AND NOT EXISTS (
             SELECT 1 FROM support_enforcement_replacement_results r
             WHERE r.operation_id=reopen.operation_id AND r.terminal
               AND r.result_epoch >= reopen.new_generation
         )",
    )
    .bind(event)
    .fetch_one(&mut **tx)
    .await?)
}

/// Reopen enforcement using the generation stored on the verified notice.
pub async fn reopen_in(
    tx: &mut Transaction<'_, Postgres>,
    event: Uuid,
    restored: u64,
) -> Result<u64, Error> {
    lock_restore(tx, true).await?;
    let generation: String = sqlx::query_scalar(
        "SELECT new_recovery_generation FROM character_restore_notices WHERE restore_event_id=$1",
    )
    .bind(event)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::NotFound)?;
    let generation = generation.parse().map_err(|_| Error::Invalid)?;
    u64::try_from(reopen_in_tx(tx, event, restored, generation).await?).map_err(|_| Error::Encoding)
}

/// Count the operations still awaiting terminal evidence for the notice.
pub async fn outstanding_in(tx: &mut Transaction<'_, Postgres>, event: Uuid) -> Result<i64, Error> {
    outstanding_count_in_tx(tx, event).await
}
