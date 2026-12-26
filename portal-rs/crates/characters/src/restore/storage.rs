use super::{Error, QueueItem, Restore, wire};
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

const EXCHANGE_UNAVAILABLE: &str = "character_authority.restore_notice_exchange_unavailable";
const STORE_EXCHANGE_UNAVAILABLE: &str =
    "character_authority.restore_notice_store_exchange_unavailable";

pub(super) async fn lock(tx: &mut Transaction<'_, Postgres>, exclusive: bool) -> Result<(), Error> {
    let sql = if exclusive {
        "SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE"
    } else {
        "SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE"
    };
    if sqlx::query(sql).fetch_optional(&mut **tx).await?.is_none() {
        return Err(Error::Unavailable);
    }
    Ok(())
}
pub(super) async fn alarm(
    pool: &PgPool,
    event: Option<Uuid>,
    operation: Option<Uuid>,
    reason: &str,
) -> Result<(), Error> {
    sqlx::query("INSERT INTO character_restore_queue(restore_event_id,operation_id,account_id,reason) VALUES ($1,$2,(SELECT account_id FROM character_commands WHERE id=$2),$3) ON CONFLICT DO NOTHING")
        .bind(event).bind(operation).bind(reason).execute(pool).await?;
    Ok(())
}
pub(super) async fn queue(pool: &PgPool) -> Result<Vec<QueueItem>, Error> {
    sqlx::query("SELECT id,restore_event_id,operation_id,account_id,reason FROM character_restore_queue WHERE resolved_at IS NULL ORDER BY id LIMIT 1000")
        .fetch_all(pool).await?.into_iter().map(|r| Ok(QueueItem { id:r.try_get("id")?, event_id:r.try_get("restore_event_id")?, operation_id:r.try_get("operation_id")?, account_id:r.try_get("account_id")?, reason:r.try_get("reason")? })).collect()
}
fn add_count(count: i64, additional: u64) -> Result<i64, Error> {
    count
        .checked_add(i64::try_from(additional).map_err(|_| Error::Unavailable)?)
        .ok_or(Error::Unavailable)
}

impl Restore {
    pub(crate) async fn alarm_missing_intent(
        tx: &mut Transaction<'_, Postgres>,
        operation: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO character_restore_queue (operation_id,reason)
             VALUES ($1,'character_authority.command_receipt_without_intent')
             ON CONFLICT DO NOTHING",
        )
        .bind(operation)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    pub(super) async fn record(&self, notice: wire::Notice, raw: &[u8]) -> Result<String, Error> {
        let raw = std::str::from_utf8(raw).map_err(|_| Error::BadInput)?;
        let mut tx = self.pool.begin().await?;
        lock(&mut tx, true).await?;
        let store_installed: bool =
            sqlx::query_scalar("SELECT to_regclass('store_operations') IS NOT NULL")
                .fetch_one(&mut *tx)
                .await?;
        let new_notice = if let Some(row) = sqlx::query(
            "SELECT notice_json,reopened_count,acknowledged_at IS NOT NULL AS acknowledged FROM character_restore_notices WHERE restore_event_id=$1",
        )
        .bind(notice.id)
        .fetch_optional(&mut *tx)
        .await?
        {
            if row.try_get::<String, _>("notice_json")? != raw {
                tx.rollback().await?;
                alarm(
                    &self.pool,
                    Some(notice.id),
                    None,
                    "character_authority.restore_notice_conflict",
                )
                .await?;
                return Err(Error::Conflict);
            }
            // Legacy receipt triggers could acknowledge before every participant
            // finished. Check persisted evidence even with enforcement disabled.
            if self.enforcement.is_none()
                && row.try_get::<bool, _>("acknowledged")?
                && !sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT FROM character_restore_reopens
                     WHERE restore_event_id=$1 AND new_receipt_id IS NULL)",
                ).bind(notice.id).fetch_one(&mut *tx).await?
                && (!store_installed || store_outstanding(&mut tx, notice.id).await? == 0)
                && !enforcement_outstanding(&mut tx, Some(notice.id)).await?
            {
                let response = wire::status(notice.id, row.try_get("reopened_count")?, 0);
                tx.commit().await?;
                return Ok(response);
            }
            false
        } else {
            // Game can have lost either closure operation at the restored generation.
            let (has_eligible, has_view, has_table, has_conflicts): (bool, bool, bool, bool) = sqlx::query_as(
                "SELECT to_regclass('plat3_closure_eligible_receipts') IS NOT NULL,
                        to_regclass('plat3_closure_current_receipts') IS NOT NULL,
                        to_regclass('plat3_closure_receipts') IS NOT NULL,
                        to_regclass('plat3_closure_receipt_conflicts') IS NOT NULL",
            )
            .fetch_one(&mut *tx)
            .await?;
            let closure_check = if has_eligible {
                Some("SELECT EXISTS(SELECT 1 FROM plat3_closure_eligible_receipts WHERE recovery_generation::numeric >= $1::text::numeric)")
            } else if has_view {
                Some("SELECT EXISTS(SELECT 1 FROM plat3_closure_current_receipts WHERE recovery_generation::numeric >= $1::text::numeric)")
            } else if has_table {
                Some("SELECT EXISTS(SELECT 1 FROM plat3_closure_receipts WHERE recovery_generation::numeric >= $1::text::numeric)")
            } else {
                None
            };
            if let Some(check) = closure_check
                && sqlx::query_scalar::<_, bool>(check)
                    .bind(&notice.restored)
                    .fetch_one(&mut *tx)
                    .await?
            {
                return Err(Error::Unavailable);
            }
            if !has_eligible && has_conflicts
                && sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM plat3_closure_receipt_conflicts
                     WHERE (convert_from(receipt,'UTF8')::jsonb->>'recovery_generation')::numeric >= $1::text::numeric)",
                ).bind(&notice.restored).fetch_one(&mut *tx).await?
            {
                return Err(Error::Unavailable);
            }
            let stale:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM character_restore_notices WHERE new_recovery_generation >= $1)").bind(&notice.new_generation).fetch_one(&mut *tx).await?;
            if stale {
                tx.rollback().await?;
                alarm(
                    &self.pool,
                    Some(notice.id),
                    None,
                    "character_authority.restore_notice_stale",
                )
                .await?;
                return Err(Error::Conflict);
            }
            // Missing or unreadable history is unknown state: retain it for staff,
            // deny the notice, and never guess a generation from a timestamp.
            let ambiguous=sqlx::query("SELECT c.id FROM character_commands c LEFT JOIN character_restore_receipts r ON r.operation_id=c.id AND r.superseded_at IS NULL WHERE c.state='TERMINAL' AND (r.id IS NULL OR r.recovery_generation IS NULL OR r.receipt_json IS DISTINCT FROM c.receipt_json OR character_restore_generation(r.receipt_json) IS DISTINCT FROM r.recovery_generation) OR (c.state='PENDING' AND r.id IS NOT NULL) UNION SELECT c.id FROM character_restore_reopens reopen JOIN character_commands c ON c.id=reopen.operation_id WHERE reopen.new_receipt_id IS NULL AND (c.state<>'PENDING' OR c.receipt_json IS NOT NULL) UNION SELECT operation_id AS id FROM character_restore_reopens WHERE new_receipt_id IS NULL GROUP BY operation_id HAVING count(DISTINCT superseded_receipt_id)>1 ORDER BY id LIMIT 32").fetch_all(&mut *tx).await?;
            if !ambiguous.is_empty() {
                tx.rollback().await?;
                for row in ambiguous {
                    alarm(
                        &self.pool,
                        Some(notice.id),
                        Some(row.try_get("id")?),
                        "character_authority.restore_state_ambiguous",
                    )
                    .await?;
                }
                return Err(Error::Unavailable);
            }
            sqlx::query("INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation) VALUES ($1,$2,$3)").bind(notice.id).bind(raw).bind(&notice.new_generation).execute(&mut *tx).await?;
            let restored = notice.restored.parse().map_err(|_| Error::BadInput)?;
            let generation = notice.new_generation.parse().map_err(|_| Error::BadInput)?;
            let store_count = if let Some(store) = &self.store {
                store.reopen(&mut tx, notice.id, restored, generation).await?
            } else {
                if store_installed && store_needs_exchange(&mut tx, &notice.restored).await? {
                    return self.reject_unavailable_exchange(tx, notice.id, STORE_EXCHANGE_UNAVAILABLE).await;
                }
                0
            };
            let enforcement_count = if let Some(exchange) = &self.enforcement {
                exchange
                    .participant
                    .reopen(&mut tx, notice.id, restored, generation)
                    .await?
            } else {
                0
            };
            sqlx::query("INSERT INTO character_restore_reopens(restore_event_id,operation_id,superseded_receipt_id) SELECT DISTINCT ON (r.operation_id) $1,r.operation_id,r.superseded_receipt_id FROM character_restore_reopens r JOIN character_commands c ON c.id=r.operation_id WHERE r.new_receipt_id IS NULL AND c.state='PENDING' ORDER BY r.operation_id,r.created_at,r.restore_event_id ON CONFLICT DO NOTHING").bind(notice.id).execute(&mut *tx).await?;
            // Held placement still needs a qualified replacement and staff review
            // even if its conflict or unreviewed replacement predates this cut.
            sqlx::query(
                "INSERT INTO character_restore_reopens(restore_event_id,operation_id,superseded_receipt_id)
                 SELECT $1,c.id,r.id FROM character_commands c
                 JOIN character_restore_receipts r ON r.operation_id=c.id AND r.superseded_at IS NULL
                 WHERE c.state='TERMINAL' AND (r.recovery_generation >= $2 OR (
                     c.command IN ('TransferCharacterWorld','ChangeCharacterSex')
                     AND r.recovery_generation < $3
                     AND EXISTS(SELECT FROM character_restore_queue q WHERE q.operation_id=c.id
                       AND q.reason='character_authority.operation_conflict' AND q.resolved_at IS NULL)
                 )) ON CONFLICT DO NOTHING",
            ).bind(notice.id).bind(&notice.restored).bind(&notice.new_generation).execute(&mut *tx).await?;
            // A pre-fix pending placement may recover its lost history by
            // authenticated conflict replay. An explicit notice can then
            // authorize a replacement without treating that old replay as current.
            sqlx::query(
                "INSERT INTO character_restore_reopens(restore_event_id,operation_id,superseded_receipt_id)
                 SELECT DISTINCT ON (c.id) $1,c.id,r.id FROM character_commands c
                 JOIN character_restore_receipts r ON r.operation_id=c.id
                 WHERE c.state='PENDING' AND c.command IN ('TransferCharacterWorld','ChangeCharacterSex')
                   AND r.superseded_at IS NOT NULL AND r.recovery_generation<$2
                   AND CASE WHEN r.receipt_json IS JSON OBJECT
                       THEN r.receipt_json::jsonb->>'result_code'='CHAR_CMD_OPERATION_CONFLICT'
                       ELSE false END
                   AND EXISTS(SELECT FROM character_restore_queue q WHERE q.operation_id=c.id
                     AND q.reason='character_authority.operation_conflict' AND q.resolved_at IS NULL)
                   AND NOT EXISTS(SELECT FROM character_restore_reopens x WHERE x.operation_id=c.id
                     AND x.new_receipt_id IS NULL)
                 ORDER BY c.id,r.id DESC ON CONFLICT DO NOTHING",
            ).bind(notice.id).bind(&notice.new_generation).execute(&mut *tx).await?;
            let creates: Vec<(Uuid, String)> = sqlx::query_as(
                "SELECT c.id,c.intent_json FROM character_restore_reopens r
                 JOIN character_commands c ON c.id=r.operation_id
                 WHERE r.restore_event_id=$1 AND c.command=$2 ORDER BY c.id",
            )
            .bind(notice.id)
            .bind(crate::commands::CREATE)
            .fetch_all(&mut *tx)
            .await?;
            if let Some((operation, _)) = creates
                .into_iter()
                .find(|(_, intent)| crate::commands::create_intent(intent.as_bytes()).is_err())
            {
                tx.rollback().await?;
                alarm(&self.pool, Some(notice.id), Some(operation),
                      "character_authority.restore_retired_create_unavailable").await?;
                return Err(Error::Unavailable);
            }
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM character_restore_reopens WHERE restore_event_id=$1",
            )
            .bind(notice.id)
            .fetch_one(&mut *tx)
            .await?;
            if enforcement_count > 0
                && self.enforcement.as_ref().is_some_and(|exchange| !exchange.available)
            {
                return self.reject_unavailable_exchange(tx, notice.id, EXCHANGE_UNAVAILABLE).await;
            }
            // The participant registered the notice above; that alone reopens IP bans.
            // Their results cannot carry a generation beyond the signed range.
            let ip_ban_count = ip_ban_reopened(&mut tx, notice.id).await?;
            if ip_ban_count > 0
                && (i64::try_from(generation).is_err()
                    || self.enforcement.as_ref().is_some_and(|exchange| !exchange.ip_bans_available))
            {
                return self.reject_unavailable_exchange(tx, notice.id, EXCHANGE_UNAVAILABLE).await;
            }
            sqlx::query("UPDATE character_commands SET receipt_json=NULL,state='PENDING',updated_at=clock_timestamp() WHERE state='TERMINAL' AND id IN (SELECT operation_id FROM character_restore_reopens WHERE restore_event_id=$1)").bind(notice.id).execute(&mut *tx).await?;
            let reopened = add_count(
                add_count(add_count(count, store_count)?, enforcement_count)?,
                ip_ban_count,
            )?;
            sqlx::query(
                "UPDATE character_restore_notices SET reopened_count=$2 WHERE restore_event_id=$1",
            )
            .bind(notice.id)
            .bind(reopened)
            .execute(&mut *tx)
            .await?;
            true
        };
        let row = sqlx::query(
            "SELECT n.reopened_count, count(r.operation_id) AS outstanding,
                    count(*) FILTER (WHERE c.command IN ('CreateCharacter','TransferCharacterOwnership')) AS v1,
                    count(*) FILTER (WHERE c.command IN ('RenameCharacter','ScheduleCharacterDeletion',
                        'CancelCharacterDeletion','TransferCharacterWorld','ChangeCharacterSex')) AS v2
             FROM character_restore_notices n
             LEFT JOIN character_restore_reopens r ON r.restore_event_id=n.restore_event_id
                 AND r.new_receipt_id IS NULL
             LEFT JOIN character_commands c ON c.id=r.operation_id
             WHERE n.restore_event_id=$1 GROUP BY n.reopened_count",
        )
        .bind(notice.id)
        .fetch_one(&mut *tx)
        .await?;
        let mut outstanding: i64 = row.try_get("outstanding")?;
        let v1: i64 = row.try_get("v1")?;
        let v2: i64 = row.try_get("v2")?;
        if v1.checked_add(v2) != Some(outstanding)
            || (v1 > 0
                && (!self.settings.exchange_available
                    || unservable_create(&mut tx, notice.id).await?))
            || (v2 > 0 && !self.services_exchange_available)
        {
            return self
                .reject_unavailable_exchange(tx, notice.id, EXCHANGE_UNAVAILABLE)
                .await;
        }
        if store_installed {
            let pending = store_outstanding(&mut tx, notice.id).await?;
            if pending > 0 {
                let reachable = if let Some(store) = &self.store {
                    store.outstanding_reachable(&mut tx, notice.id).await?
                } else {
                    false
                };
                if !reachable {
                    return self
                        .reject_unavailable_exchange(tx, notice.id, STORE_EXCHANGE_UNAVAILABLE)
                        .await;
                }
            }
            outstanding = outstanding.checked_add(pending).ok_or(Error::Unavailable)?;
        }
        if let Some(exchange) = &self.enforcement {
            let pending = exchange.participant.outstanding(&mut tx, notice.id).await?;
            if pending > 0 && !exchange.available {
                return self
                    .reject_unavailable_exchange(tx, notice.id, EXCHANGE_UNAVAILABLE)
                    .await;
            }
            let ip_bans = ip_ban_outstanding(&mut tx, Some(notice.id)).await?;
            if ip_bans > 0 && !exchange.ip_bans_available {
                return self
                    .reject_unavailable_exchange(tx, notice.id, EXCHANGE_UNAVAILABLE)
                    .await;
            }
            outstanding = add_count(add_count(outstanding, pending)?, ip_bans)?;
        } else {
            // Replays keep the original set of reopened operations.
            let needs_exchange = if new_notice {
                enforcement_needs_exchange(&mut tx, &notice.restored).await?
            } else {
                enforcement_outstanding(&mut tx, Some(notice.id)).await?
            };
            if needs_exchange {
                return self
                    .reject_unavailable_exchange(tx, notice.id, EXCHANGE_UNAVAILABLE)
                    .await;
            }
        }
        if outstanding == 0 {
            sqlx::query("UPDATE character_restore_notices SET acknowledged_at=clock_timestamp() WHERE restore_event_id=$1 AND acknowledged_at IS NULL").bind(notice.id).execute(&mut *tx).await?;
        }
        let response = wire::status(notice.id, row.try_get("reopened_count")?, outstanding);
        tx.commit().await?;
        Ok(response)
    }

    async fn reject_unavailable_exchange(
        &self,
        tx: Transaction<'_, Postgres>,
        event: Uuid,
        reason: &str,
    ) -> Result<String, Error> {
        tx.rollback().await?;
        alarm(&self.pool, Some(event), None, reason).await?;
        Err(Error::Unavailable)
    }
}

// Use the same create-intent decoder as commands/read. Receipt reconciliation
// can still settle a historical reopen, but Game cannot fetch this intent.
async fn unservable_create(tx: &mut Transaction<'_, Postgres>, event: Uuid) -> Result<bool, Error> {
    let intents: Vec<String> = sqlx::query_scalar(
        "SELECT c.intent_json FROM character_restore_reopens r
         JOIN character_commands c ON c.id=r.operation_id
         WHERE r.restore_event_id=$1 AND r.new_receipt_id IS NULL AND c.command=$2",
    )
    .bind(event)
    .bind(crate::commands::CREATE)
    .fetch_all(&mut **tx)
    .await?;
    Ok(intents
        .iter()
        .any(|intent| crate::commands::create_intent(intent.as_bytes()).is_err()))
}

async fn store_needs_exchange(
    tx: &mut Transaction<'_, Postgres>,
    restored: &str,
) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM store_operations o
            LEFT JOIN store_receipts r ON r.operation_id=o.operation_id
                AND r.superseded_by_restore_event_id IS NULL
            WHERE ((o.state='REOPENED' OR r.recovery_generation >= $1::text::numeric)
                    AND NOT EXISTS (SELECT FROM store_fulfilment_units refunded
                        WHERE refunded.entitlement_id=o.entitlement_id AND refunded.state='REFUNDED'))
                OR (o.state IN ('COMMITTED','REJECTED')) IS DISTINCT FROM (r.receipt_id IS NOT NULL)
                OR (r.receipt_id IS NOT NULL AND o.state<>r.outcome)
        )",
    )
    .bind(restored)
    .fetch_one(&mut **tx)
    .await?)
}

async fn store_outstanding(tx: &mut Transaction<'_, Postgres>, event: Uuid) -> Result<i64, Error> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM store_reconcile_state
         WHERE restore_event_id=$1 AND resolved_receipt_id IS NULL",
    )
    .bind(event)
    .fetch_one(&mut **tx)
    .await?)
}

async fn enforcement_needs_exchange(
    tx: &mut Transaction<'_, Postgres>,
    restored: &str,
) -> Result<bool, Error> {
    let installed: bool =
        sqlx::query_scalar("SELECT to_regclass('support_enforcement_results') IS NOT NULL")
            .fetch_one(&mut **tx)
            .await?;
    if !installed {
        return Ok(false);
    }
    if enforcement_outstanding(tx, None).await? {
        return Ok(true);
    }
    if ip_bans_installed(tx).await?
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM ip_ban_current_results
              WHERE recovery_generation >= $1::text::numeric)",
        )
        .bind(restored)
        .fetch_one(&mut **tx)
        .await?
    {
        return Ok(true);
    }
    // Match Support's reopen selection. Only the highest current revision
    // defines the operation's state, including results from replacement epochs.
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (
           SELECT FROM support_enforcement_current_results candidate
           WHERE candidate.recovery_generation >= $1::text::numeric AND NOT EXISTS (
               SELECT FROM support_enforcement_current_results later
               WHERE later.operation_id=candidate.operation_id
                 AND later.receipt_revision>candidate.receipt_revision
           )
        )",
    )
    .bind(restored)
    .fetch_one(&mut **tx)
    .await?)
}

async fn ip_bans_installed(tx: &mut Transaction<'_, Postgres>) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT to_regclass('ip_ban_outstanding_restore_operations') IS NOT NULL")
        .fetch_one(&mut **tx)
        .await
}

/// IP ban operations that this notice reopened.
async fn ip_ban_reopened(tx: &mut Transaction<'_, Postgres>, event: Uuid) -> Result<u64, Error> {
    if !ip_bans_installed(tx).await? {
        return Ok(0);
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ip_ban_restore_operations WHERE restore_event_id=$1",
    )
    .bind(event)
    .fetch_one(&mut **tx)
    .await?;
    u64::try_from(count).map_err(|_| Error::Unavailable)
}

/// Reopened IP ban operations without a final result yet, of one notice or of all.
async fn ip_ban_outstanding(
    tx: &mut Transaction<'_, Postgres>,
    event: Option<Uuid>,
) -> Result<u64, sqlx::Error> {
    if !ip_bans_installed(tx).await? {
        return Ok(0);
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT operation_id) FROM ip_ban_outstanding_restore_operations
         WHERE $1::uuid IS NULL OR restore_event_id=$1",
    )
    .bind(event)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count.unsigned_abs())
}

pub(crate) async fn enforcement_outstanding(
    tx: &mut Transaction<'_, Postgres>,
    event: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    let installed: bool =
        sqlx::query_scalar("SELECT to_regclass('support_enforcement_restore_events') IS NOT NULL")
            .fetch_one(&mut **tx)
            .await?;
    if !installed {
        return Ok(false);
    }
    if ip_ban_outstanding(tx, event).await? > 0 {
        return Ok(true);
    }
    // Match Support's terminal replacement rule, including replacement from a
    // later generation that also settles this earlier reopen.
    sqlx::query_scalar(
        "SELECT EXISTS (
           SELECT FROM support_enforcement_restore_events e
           JOIN support_enforcement_reopens o USING (new_generation)
           WHERE ($1::uuid IS NULL OR e.restore_event_id=$1) AND NOT EXISTS (
               SELECT FROM support_enforcement_replacement_results r
               WHERE r.operation_id=o.operation_id AND r.terminal AND r.result_epoch>=o.new_generation
           )
        )",
    )
    .bind(event)
    .fetch_one(&mut **tx)
    .await
}
