//! Authorize annotations against retained G-9 sessions under current fences.
use super::{
    Drop, Error, JournalSource, Result, Session, Snapshot, SourceFuture, Target, TargetKind, Week,
    counter,
};
use crate::authority::{self, Ownership, OwnershipCut};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use std::collections::{HashMap, hash_map::Entry};
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug)]
pub(super) struct SessionSource {
    pub authority: String,
}

impl JournalSource for SessionSource {
    fn snapshot(&self, _: Uuid, _: Week) -> SourceFuture<'_, Snapshot> {
        // G-9 attests to a revision prefix, with no time watermark or time
        // ordering guarantee. Even a reconciled prefix cannot close a UTC week.
        Box::pin(async { Err(Error::Unavailable) })
    }

    fn authorize<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: Uuid,
        target: Target,
    ) -> SourceFuture<'a, OffsetDateTime> {
        Box::pin(async move {
            let (character, ownership_since) = self.read_target(tx, account, target).await?;
            let changed: Option<OffsetDateTime> = sqlx::query_scalar(
                "SELECT GREATEST(
                    (SELECT max(acknowledged_at) FROM character_restore_notices),
                    (SELECT max(updated_at) FROM character_commands
                     WHERE command='TransferCharacterOwnership' AND state='TERMINAL'
                       AND binding_json::jsonb->>'character_id'=$1
                       AND receipt_json::jsonb->>'outcome'='COMMITTED'
                       AND receipt_json::jsonb->>'result_code'='CHAR_CMD_OK'))",
            )
            .bind(character.to_string())
            .fetch_one(&mut **tx)
            .await?;
            let since = OffsetDateTime::from_unix_timestamp(
                i64::try_from(ownership_since).map_err(|_| Error::Unavailable)?,
            )
            .map_err(|_| Error::Unavailable)?;
            Ok(changed.map_or(since, |at| at.max(since)))
        })
    }
}

impl SessionSource {
    // This transaction-bound read is the integration point for the shared G-9
    // reader. Ingest and erasure take the same account lock; the stream row and
    // authority fences cover generation changes, transfer, closure and restore.
    async fn read_target(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        target: Target,
    ) -> Result<(Uuid, u64)> {
        if self.authority.is_empty() {
            return Err(Error::Unavailable);
        }
        oteryn_characters::ownership::shared_restore_fence(tx)
            .await
            .map_err(|_| Error::Unavailable)?;
        crate::store::lock_account(tx, &account.to_string())
            .await
            .map_err(|_| Error::Unavailable)?;
        let (generation, stream_recovery): (Uuid, String) = sqlx::query_as(
            "SELECT stream_generation, recovery_generation::text
             FROM pd_g9_streams WHERE source_authority=$1 AND account_id=$2 AND admitted
               AND NOT blocked AND NOT conflicted AND retention_floor<=applied_through FOR SHARE",
        )
        .bind(&self.authority)
        .bind(account)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Error::Denied)?;

        let recovery = authority::session_fence(tx, account)
            .await
            .map_err(|_| Error::Unavailable)?;
        let stream_recovery: u64 = stream_recovery.parse().map_err(|_| Error::Unavailable)?;
        if stream_recovery < recovery.max(1) {
            return Err(Error::Denied);
        }
        let active: bool = sqlx::query_scalar(
            "SELECT status='active' AND email_verified_at IS NOT NULL FROM accounts WHERE id=$1",
        )
        .bind(account)
        .fetch_one(&mut **tx)
        .await?;
        if !active {
            return Err(Error::Denied);
        }
        authority::account_epoch(tx, account)
            .await
            .map_err(|_| Error::Unavailable)?;

        let (session, character) = match target.kind {
            TargetKind::Session => (Some(target.id), None),
            TargetKind::Character => (None, Some(target.id)),
        };
        let now: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(&mut **tx)
                .await?;

        // Read all members of selected sessions in one statement so expiry and
        // retention cannot produce a partial session between queries.
        let rows = sqlx::query(
            "WITH candidates AS (
                SELECT session_id FROM pd_g9_records
                WHERE source_authority=$1 AND account_id=$2 AND stream_generation=$3
                  AND record_kind='HUNT_SEGMENT' AND (record->>'final_segment')::boolean
                  AND ($4::uuid IS NULL OR session_id=$4)
                  AND ($5::uuid IS NULL OR character_id=$5)
                  AND (record->>'ended_at')::bigint <= $6
                  AND expires_at>$6
                LIMIT 10001
            )
            SELECT r.session_id,r.segment_id,r.segment_index,r.character_id,r.business_id,
                   r.resolved AND r.source_revision>s.retention_floor
                       AND r.source_revision<=s.applied_through AND r.expires_at>$6
                       AND r.record IS NOT NULL AND r.purged_at IS NULL AS ready,
                   r.record->>'character_revision' AS revision,
                   (r.record->>'final_segment')::boolean AS final_segment,
                   (r.record->>'started_at')::bigint AS started_at,
                   (r.record->>'ended_at')::bigint AS ended_at,
                   r.record->>'duration_seconds' AS duration,
                   r.record->>'experience_gained' AS gained,
                   r.record->>'experience_lost' AS lost,
                   (r.record->>'world_id')::uuid AS world,
                   (r.record->>'rare_drop_count')::integer AS sealed_drops,
                   (r.record->>'occurred_at')::bigint AS occurred_at,
                   r.record->>'item_key' AS item_key,r.record->>'quantity' AS quantity,
                   r.record->'party' = 'null'::jsonb AS solo
            FROM pd_g9_records r
            JOIN pd_g9_streams s USING(source_authority,account_id,stream_generation)
            WHERE r.source_authority=$1 AND r.account_id=$2 AND r.stream_generation=$3
              AND r.session_id IN (SELECT session_id FROM candidates)
            ORDER BY r.session_id,r.segment_index NULLS LAST,r.source_revision
            LIMIT 60001",
        )
        .bind(&self.authority)
        .bind(account)
        .bind(generation)
        .bind(session)
        .bind(character)
        .bind(now)
        .fetch_all(&mut **tx)
        .await?;
        if rows.len() > 60000 {
            return Err(Error::Unavailable);
        }

        let mut owners = HashMap::new();
        let rows = rows
            .into_iter()
            .map(|row| Ok((row.try_get::<Uuid, _>("session_id")?, row)))
            .collect::<Result<Vec<_>>>()?;
        for (position, rows) in rows.chunk_by(|a, b| a.0 == b.0).enumerate() {
            if position >= 10000 {
                return Err(Error::Unavailable);
            }
            let (_, first) = rows.first().ok_or(Error::Unavailable)?;
            let id: Uuid = first.try_get("character_id")?;
            let cut = match owners.entry(id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(owner(tx, account, id).await?),
            };
            let Some(cut) = cut else { continue };
            if cut.recovery > stream_recovery {
                return Err(Error::Unavailable);
            }
            match project(rows, first, cut) {
                Ok(Some((session, _))) => return Ok((session.character_id, cut.decided_at)),
                Ok(None) | Err(Error::Denied) => {}
                Err(error) => return Err(error),
            }
        }
        Err(Error::Denied)
    }
}

async fn owner(
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
    character: Uuid,
) -> Result<Option<OwnershipCut>> {
    let Ownership::Owner(cut) = authority::ownership(tx, account, character)
        .await
        .map_err(|_| Error::Unavailable)?
    else {
        return Ok(None);
    };
    if crate::sessions::erased(tx, account, character, cut.character_revision).await? {
        return Ok(None);
    }
    Ok(Some(cut))
}

fn project(
    rows: &[(Uuid, PgRow)],
    first: &PgRow,
    cut: &OwnershipCut,
) -> Result<Option<(Session, Vec<Drop>)>> {
    let revision = cut.character_revision.to_string();
    let cutoff = i64::try_from(cut.decided_at).map_err(|_| Error::Unavailable)?;
    let first_revision: Option<String> = first.try_get("revision")?;
    let start: Option<i64> = first.try_get("started_at")?;
    if first_revision.as_deref().is_some_and(|r| r != revision)
        || start.is_some_and(|start| start < cutoff)
    {
        // The session was captured under a previous ownership cut.
        return Ok(None);
    }
    let character: Uuid = first.try_get("character_id")?;
    let mut session = Session {
        id: first.try_get("session_id")?,
        character_id: character,
        character_revision: cut.character_revision,
        started_at: start.ok_or(Error::Denied)?,
        ended_at: 0,
        duration_seconds: 0,
        experience_gained: String::new(),
        experience_lost: String::new(),
    };
    let mut gained = 0_u128;
    let mut lost = 0_u128;
    let mut sealed = HashMap::new();
    let mut drops = Vec::new();
    let mut finished = false;
    for (_, row) in rows {
        if !row.try_get::<bool, _>("ready")? || row.try_get::<Uuid, _>("character_id")? != character
        {
            return Err(Error::Denied);
        }
        let row_revision: String = row.try_get("revision")?;
        if row_revision != revision {
            return Err(Error::Denied);
        }
        let segment_id: Uuid = row.try_get("segment_id")?;
        if let Some(index) = row.try_get::<Option<i32>, _>("segment_index")? {
            let start: i64 = row.try_get("started_at")?;
            if finished
                || index as usize != sealed.len()
                || start < session.ended_at
                || row.try_get::<Uuid, _>("world")? != cut.world
                || !row.try_get::<bool, _>("solo")?
            {
                return Err(Error::Denied);
            }
            session.ended_at = row.try_get("ended_at")?;
            session.duration_seconds = session
                .duration_seconds
                .checked_add(counter(&row.try_get::<String, _>("duration")?)?)
                .ok_or(Error::Unavailable)?;
            gained += u128::from(counter(&row.try_get::<String, _>("gained")?)?);
            lost += u128::from(counter(&row.try_get::<String, _>("lost")?)?);
            finished = row.try_get("final_segment")?;
            sealed.insert(segment_id, row.try_get::<i32, _>("sealed_drops")?);
        } else {
            let Some(count) = sealed.get_mut(&segment_id) else {
                return Err(Error::Denied);
            };
            *count -= 1;
            drops.push(Drop {
                event_id: row.try_get("business_id")?,
                session_id: session.id,
                occurred_at: row.try_get("occurred_at")?,
                item_key: row.try_get("item_key")?,
                quantity: row.try_get("quantity")?,
            });
        }
    }
    if !finished || sealed.values().any(|count| *count != 0) {
        return Err(Error::Denied);
    }
    session.experience_gained = gained.to_string();
    session.experience_lost = lost.to_string();
    Ok(Some((session, drops)))
}
