//! Read the retained, applied G-9 prefix under the journal's current fences.
use super::{
    Drop, Error, JournalSource, Result, Session, Snapshot, SourceFuture, Target, TargetKind, Week,
    counter,
};
use crate::authority::{self, Ownership, OwnershipCut};
use sqlx::{PgPool, Postgres, Row, Transaction, postgres::PgRow};
use std::collections::{HashMap, hash_map::Entry};
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug)]
pub(super) struct SessionSource {
    pub pool: PgPool,
    pub authority: String,
}

#[derive(Clone, Copy)]
enum Selection {
    Week(Week),
    Note(Target),
}

#[derive(Default)]
struct Projection {
    sessions: Vec<Session>,
    drops: Vec<Drop>,
    ownership_since: u64,
}

impl JournalSource for SessionSource {
    fn snapshot(&self, account: Uuid, week: Week) -> SourceFuture<'_, Snapshot> {
        Box::pin(async move {
            let mut tx = self.pool.begin().await?;
            let data = self.read(&mut tx, account, Selection::Week(week)).await?;
            tx.commit().await?;
            // The report is a view of the reconciled prefix at read time.
            // A complete prefix with no visible sessions is still unproven for a week.
            Ok(Snapshot {
                account_id: account,
                covered_start: week.start,
                covered_end: week.end,
                complete: true,
                sessions: data.sessions,
                drops: data.drops,
            })
        })
    }

    fn authorize<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: Uuid,
        target: Target,
    ) -> SourceFuture<'a, OffsetDateTime> {
        Box::pin(async move {
            let data = self.read(tx, account, Selection::Note(target)).await?;
            let character = data.sessions.first().ok_or(Error::Denied)?.character_id;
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
                i64::try_from(data.ownership_since).map_err(|_| Error::Unavailable)?,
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
    async fn read(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        selection: Selection,
    ) -> Result<Projection> {
        if self.authority.is_empty() {
            return Err(Error::Unavailable);
        }
        crate::store::lock_account(tx, &account.to_string())
            .await
            .map_err(|_| Error::Unavailable)?;
        let no_coverage = match selection {
            Selection::Week(_) => Error::Unavailable,
            Selection::Note(_) => Error::Denied,
        };
        let (generation, stream_recovery, can_scope_application): (Uuid, String, bool) =
            sqlx::query_as(
                "SELECT s.stream_generation, s.recovery_generation::text,
                    s.stored_through=s.highest_seen AND (
                        s.applied_through=s.stored_through OR EXISTS (
                            SELECT 1 FROM pd_g9_records r
                            WHERE r.source_authority=s.source_authority AND r.account_id=s.account_id
                              AND r.stream_generation=s.stream_generation
                              AND r.source_revision=s.applied_through+1 AND NOT r.resolved
                        )
                    )
             FROM pd_g9_streams s WHERE s.source_authority=$1 AND s.account_id=$2 AND s.admitted
               AND NOT s.blocked AND NOT s.conflicted AND s.retention_floor<=s.applied_through FOR SHARE",
            )
            .bind(&self.authority)
            .bind(account)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(no_coverage)?;

        let recovery = authority::session_fence(tx, account)
            .await
            .map_err(|_| Error::Unavailable)?;
        let stream_recovery: u64 = stream_recovery.parse().map_err(|_| Error::Unavailable)?;
        if stream_recovery < recovery.max(1) {
            return Err(no_coverage);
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

        let (week, session, character) = match selection {
            // Unseen revisions have no event-time proof. With a fully stored
            // prefix and a known application blocker, qualify each selected session.
            Selection::Week(week) if can_scope_application => (Some(week), None, None),
            Selection::Week(_) => return Err(Error::Unavailable),
            Selection::Note(Target {
                kind: TargetKind::Session,
                id,
            }) => (None, Some(id), None),
            Selection::Note(Target {
                kind: TargetKind::Character,
                id,
            }) => (None, None, Some(id)),
        };
        let now: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(&mut **tx)
                .await?;
        if let Some(week) = week {
            Week::new(week.start, now)?;
        }

        // Read all members of selected sessions in one statement so expiry and
        // retention cannot produce a partial session between queries. A party
        // segment excludes the entire session before applying the solo read limit.
        let rows = sqlx::query(
            "WITH candidates AS (
                SELECT DISTINCT c.session_id FROM pd_g9_records c
                WHERE c.source_authority=$1 AND c.account_id=$2 AND c.stream_generation=$3
                  AND ($6::uuid IS NULL OR c.session_id=$6)
                  AND ($7::uuid IS NULL OR c.character_id=$7)
                  AND c.expires_at>$8
                  AND (
                    (c.record_kind='HUNT_SEGMENT' AND (c.record->>'final_segment')::boolean
                     AND ($4::bigint IS NULL OR (c.record->>'ended_at')::bigint >= $4)
                     AND ($5::bigint IS NULL OR (c.record->>'ended_at')::bigint < $5)
                     AND (c.record->>'ended_at')::bigint <= $8)
                    OR
                    ($5::bigint IS NOT NULL AND NOT c.resolved
                     AND COALESCE(c.record->>'ended_at', c.record->>'occurred_at')::bigint < $5
                     AND NOT EXISTS (
                         SELECT 1 FROM pd_g9_records known
                         WHERE known.source_authority=$1 AND known.account_id=$2
                           AND known.stream_generation=$3 AND known.session_id=c.session_id
                           AND known.record_kind='HUNT_SEGMENT'
                           AND ((known.record->>'final_segment')::boolean
                                OR (known.record->>'ended_at')::bigint >= $5)
                     ))
                  )
                  AND NOT EXISTS (
                    SELECT 1 FROM pd_g9_records party
                    WHERE party.source_authority=$1 AND party.account_id=$2
                      AND party.stream_generation=$3 AND party.session_id=c.session_id
                      AND party.record_kind='HUNT_SEGMENT'
                      AND jsonb_typeof(party.record->'party')='object'
                  )
                LIMIT 10001
            )
            SELECT r.session_id,r.segment_id,r.segment_index,r.character_id,r.business_id,
                   r.resolved AND r.source_revision>s.retention_floor
                       AND (r.source_revision<=s.applied_through OR ($9 AND r.source_revision<=s.stored_through))
                       AND r.expires_at>$8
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
                   jsonb_typeof(r.record->'party') AS party_type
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
        .bind(week.map(|w| w.start))
        .bind(week.map(|w| w.end))
        .bind(session)
        .bind(character)
        .bind(now)
        .bind(can_scope_application)
        .fetch_all(&mut **tx)
        .await?;
        if rows.len() > 60000 {
            return Err(Error::Unavailable);
        }

        let mut projection = Projection::default();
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
                Ok(Some((session, drops))) => {
                    projection.ownership_since = cut.decided_at;
                    projection.sessions.push(session);
                    projection.drops.extend(drops);
                    if matches!(selection, Selection::Note(_)) {
                        return Ok(projection);
                    }
                }
                Ok(None) => {}
                Err(Error::Denied) if matches!(selection, Selection::Note(_)) => {}
                Err(Error::Denied) => return Err(Error::Unavailable),
                Err(error) => return Err(error),
            }
        }
        // G-9 has no time watermark that can prove an empty week.
        if projection.sessions.is_empty() {
            return Err(match selection {
                Selection::Week(_) => Error::Unavailable,
                Selection::Note(_) => Error::Denied,
            });
        }
        if projection.drops.len() > 50000 {
            return Err(Error::Unavailable);
        }
        Ok(projection)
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
                || row.try_get::<Option<String>, _>("party_type")?.as_deref() != Some("null")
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
