use super::*;

#[derive(Debug)]
pub struct Decision<'a> {
    pub character: Uuid,
    pub stream: Uuid,
    pub revision: i64,
    pub state: &'a str,
    pub reason: &'a str,
    pub expires_at: Option<&'a str>,
}

/// Called only after verifying the Game decision, or by [`issue`] and its siblings for
/// a Platform decision. Publication also serializes first insertion with owner issuance
/// and replacement receipts.
pub async fn apply(
    tx: &mut Transaction<'_, Postgres>,
    decision: Decision<'_>,
) -> Result<(), Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
        .execute(&mut **tx)
        .await?;
    let accepted = sqlx::query(
        "INSERT INTO character_namelocks AS n
         (character_id,stream_id,decision_revision,state,reason_code,expires_at)
         VALUES ($1,$2,$3,$4,$5,$6::text::timestamptz)
         ON CONFLICT (stream_id) DO UPDATE SET
            decision_revision=excluded.decision_revision,state=excluded.state,
            reason_code=excluded.reason_code,expires_at=excluded.expires_at
         WHERE n.character_id=excluded.character_id AND n.decision_revision<excluded.decision_revision")
        .bind(decision.character).bind(decision.stream).bind(decision.revision)
        .bind(decision.state).bind(decision.reason).bind(decision.expires_at)
        .execute(&mut **tx).await?;
    if accepted.rows_affected() == 0 {
        let compatible: bool = sqlx::query_scalar(
            "SELECT character_id=$1 AND (decision_revision>$3 OR
             (decision_revision=$3 AND state=$4 AND reason_code=$5
               AND expires_at IS NOT DISTINCT FROM $6::text::timestamptz))
             FROM character_namelocks WHERE stream_id=$2",
        )
        .bind(decision.character)
        .bind(decision.stream)
        .bind(decision.revision)
        .bind(decision.state)
        .bind(decision.reason)
        .bind(decision.expires_at)
        .fetch_one(&mut **tx)
        .await?;
        if !compatible {
            return Err(Error::Conflict);
        }
    }
    Ok(())
}

/// The one mapping from a Platform name lock reason to the `reason_code` of
/// `OTERYN_GAME_NAME_LOCK_STREAM_V1`; `SOURCE.md` beside its fixtures repeats it for
/// the Game line. Numbers are never reused; add new ones at the end.
pub const REASONS: &[(u16, &str)] = &[
    (1, "OFFENSIVE_NAME"),
    (2, "IMPERSONATION"),
    (3, "NAME_RULE"),
    (4, "APPEAL_ACCEPTED"),
    (5, "DECIDED_BY_MISTAKE"),
    (6, CHARACTER_RENAMED),
];
/// Written when a committed rename ends a lock; staff do not choose it.
const CHARACTER_RENAMED: &str = "CHARACTER_RENAMED";

/// The staff member behind a decision, with a private note.
#[derive(Debug, Clone, Copy)]
pub struct DecidedBy<'a> {
    pub account: Uuid,
    pub note: &'a str,
}

async fn lock_publication(tx: &mut Transaction<'_, Postgres>) -> Result<(), Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Apply one new Platform revision and append it to the stream the game reads, in
/// the caller's transaction.
async fn publish(
    tx: &mut Transaction<'_, Postgres>,
    decision: Decision<'_>,
    locked_name: &str,
    by: Option<DecidedBy<'_>>,
) -> Result<(), Error> {
    let reason = REASONS
        .iter()
        .find(|(_, code)| *code == decision.reason)
        .map(|(number, _)| i32::from(*number))
        .ok_or(Error::BadInput)?;
    let stream = decision.stream;
    apply(tx, decision).await?;
    sqlx::query(
        "INSERT INTO character_name_lock_revisions
           (position,stream_id,character_id,decision_revision,state,reason_code,expires_at_ms,
            locked_name,note,decided_by)
         SELECT coalesce((SELECT max(position) FROM character_name_lock_revisions),0)+1,
                stream_id,character_id,decision_revision,upper(state),$2,
                floor(extract(epoch FROM expires_at)*1000)::bigint,$3,$4,$5
           FROM character_namelocks WHERE stream_id=$1",
    )
    .bind(stream)
    .bind(reason)
    .bind(locked_name)
    .bind(by.map(|by| by.note))
    .bind(by.map(|by| by.account))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Lock the current name of a character, for whole days or without an end. A
/// character has at most one running Platform lock. The caller authorizes and audits.
pub async fn issue(
    tx: &mut Transaction<'_, Postgres>,
    (character, name): (Uuid, &str),
    reason: &str,
    days: Option<i32>,
    by: DecidedBy<'_>,
) -> Result<Uuid, Error> {
    lock_publication(tx).await?;
    let (locked, expires_at): (bool, Option<String>) = sqlx::query_as(
        "SELECT EXISTS(SELECT FROM character_namelocks n WHERE n.character_id=$1
                  AND n.state='active' AND (n.expires_at IS NULL OR n.expires_at>clock_timestamp())
                  AND EXISTS(SELECT FROM character_name_lock_revisions r WHERE r.stream_id=n.stream_id)),
                date_trunc('milliseconds',clock_timestamp()+make_interval(days=>$2))::text",
    )
    .bind(character)
    .bind(days)
    .fetch_one(&mut **tx)
    .await?;
    if locked {
        return Err(Error::Conflict);
    }
    let stream = Uuid::now_v7();
    publish(
        tx,
        Decision {
            character,
            stream,
            revision: 1,
            state: "active",
            reason,
            expires_at: expires_at.as_deref(),
        },
        name,
        Some(by),
    )
    .await?;
    Ok(stream)
}

/// Lift a Platform lock at the revision the staff member saw. A lifted lock stays
/// lifted; a new decision is a new stream. Returns the character.
pub async fn lift(
    tx: &mut Transaction<'_, Postgres>,
    (stream, expected): (Uuid, i64),
    reason: &str,
    by: DecidedBy<'_>,
) -> Result<Uuid, Error> {
    lock_publication(tx).await?;
    let (character, revision, state, expires_at, name): (
        Uuid,
        i64,
        String,
        Option<String>,
        String,
    ) = sqlx::query_as(
        "SELECT n.character_id,n.decision_revision,n.state,n.expires_at::text,r.locked_name
               FROM character_namelocks n JOIN character_name_lock_revisions r
                 ON r.stream_id=n.stream_id AND r.decision_revision=n.decision_revision
              WHERE n.stream_id=$1",
    )
    .bind(stream)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::NotFound)?;
    if state != "active" || revision != expected {
        return Err(Error::Conflict);
    }
    publish(
        tx,
        Decision {
            character,
            stream,
            revision: revision + 1,
            state: "lifted",
            reason,
            expires_at: expires_at.as_deref(),
        },
        &name,
        Some(by),
    )
    .await?;
    Ok(character)
}

/// The game committed a rename: lift every Platform lock decided for another name.
/// A lock already decided for the new name stays. Independent of any flag, because a
/// lock left active would lock the new name after the game reads the stream again.
pub async fn renamed(
    tx: &mut Transaction<'_, Postgres>,
    character: Uuid,
    new_name: &str,
) -> Result<(), Error> {
    // A receipt can arrive while the schema still precedes this stream.
    let installed: bool =
        sqlx::query_scalar("SELECT to_regclass('character_name_lock_revisions') IS NOT NULL")
            .fetch_one(&mut **tx)
            .await?;
    if !installed {
        return Ok(());
    }
    lock_publication(tx).await?;
    let ended: Vec<(Uuid, i64, Option<String>, String)> = sqlx::query_as(
        "SELECT n.stream_id,n.decision_revision,n.expires_at::text,r.locked_name
           FROM character_namelocks n JOIN character_name_lock_revisions r
             ON r.stream_id=n.stream_id AND r.decision_revision=n.decision_revision
          WHERE n.character_id=$1 AND n.state='active' AND lower(r.locked_name)<>lower($2)
          ORDER BY n.stream_id",
    )
    .bind(character)
    .bind(new_name)
    .fetch_all(&mut **tx)
    .await?;
    for (stream, revision, expires_at, name) in ended {
        publish(
            tx,
            Decision {
                character,
                stream,
                revision: revision + 1,
                state: "lifted",
                reason: CHARACTER_RENAMED,
                expires_at: expires_at.as_deref(),
            },
            &name,
            None,
        )
        .await?;
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) enum Lock {
    Clear,
    Active(Uuid, i64, &'static str),
    Held(&'static str),
}

impl Lock {
    pub(crate) fn quote(&self) -> Option<String> {
        match self {
            Self::Active(stream, revision, _) => Some(format!("{stream}:{revision}")),
            _ => None,
        }
    }
    pub(crate) fn message(&self, lang: &str) -> Option<String> {
        match self {
            Self::Clear => None,
            Self::Active(_, _, key) | Self::Held(key) => Some(browser_text(lang, key)),
        }
    }
    pub(super) fn confirm(
        &self,
        quote: Option<&str>,
        price: Option<i64>,
    ) -> Result<Option<(Uuid, i64)>, Error> {
        match self {
            Self::Clear if quote.is_none() => Ok(None),
            Self::Active(stream, revision, _)
                if price == Some(0) && quote == self.quote().as_deref() =>
            {
                Ok(Some((*stream, *revision)))
            }
            _ => Err(Error::Conflict),
        }
    }
}

fn category(code: &str) -> &'static str {
    match code {
        "IMPERSONATION" | "NAME_IMPERSONATION" => "namelock-impersonation",
        "OFFENSIVE_NAME" | "NAME_OFFENSIVE" => "namelock-offensive",
        _ => "namelock-general",
    }
}

fn clock_window(latest: u64, bound: u16) -> (u64, u64) {
    (latest.saturating_sub(2 * u64::from(bound)), latest)
}

impl Services {
    pub(super) async fn name_lock(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        character: Uuid,
    ) -> Result<Lock, Error> {
        if !self.settings.namelock {
            return Ok(Lock::Clear);
        }
        let latest = self.latest_game_time(tx).await?;
        let (earliest, latest) = clock_window(
            latest,
            self.settings
                .clock_uncertainty_seconds
                .ok_or(Error::Unavailable)?,
        );
        let locks = sqlx::query_as::<_, (Uuid, i64, String, bool)>(
            "SELECT stream_id,decision_revision,reason_code,
                    claimed OR COALESCE(expires_at<=to_timestamp($3),false)
             FROM character_namelock_status
             WHERE character_id=$1 AND state='active'
             AND (expires_at IS NULL OR expires_at>to_timestamp($2)) LIMIT 2",
        )
        .bind(character)
        .bind(earliest as f64)
        .bind(latest as f64)
        .fetch_all(&mut **tx)
        .await?;
        Ok(match locks.as_slice() {
            [] => Lock::Clear,
            [(_, _, _, true)] => Lock::Held("namelock-wait"),
            [(stream, revision, reason, false)] => {
                Lock::Active(*stream, *revision, category(reason))
            }
            _ => Lock::Held("namelock-multiple"),
        })
    }
}

/// A rejected attempt can reopen after another attempt has claimed this stream.
/// Preserve both orders for reconciliation before accepting the reversal.
pub(super) async fn hold_competing_claim(
    tx: &mut Transaction<'_, Postgres>,
    operation: Uuid,
) -> Result<bool, Error> {
    let conflict=sqlx::query("INSERT INTO character_restore_queue(restore_event_id,operation_id,account_id,reason)
        SELECT r.restore_event_id,o.operation_id,o.account_id,'character_authority.restore_outcome_reversed'
        FROM character_service_orders o JOIN character_restore_reopens r USING(operation_id)
        WHERE o.operation_id=$1 AND r.new_receipt_id IS NULL AND EXISTS (
            SELECT FROM character_service_orders other
            WHERE other.namelock_stream_id=o.namelock_stream_id AND other.operation_id<>o.operation_id
              AND other.namelock_claim IN ('pending','consumed'))
        ON CONFLICT (restore_event_id,operation_id,reason) DO UPDATE SET resolved_at=NULL")
        .bind(operation).execute(&mut **tx).await?;
    Ok(conflict.rows_affected() > 0)
}

pub(super) async fn rename_blocked(
    tx: &mut Transaction<'_, Postgres>,
    character: Uuid,
) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM bazaar_authority_assets a
        JOIN bazaar_listings l ON l.id=a.listing_id WHERE a.asset_id=$1::text::uuid
        AND l.kind='character' AND l.state IN ('active','matched','awaiting_delivery'))
        OR EXISTS(SELECT FROM admin_control_requests
        WHERE operation='character.transfer.placement' AND NOT dry_run
        AND target->>'character_id'=$1 AND status<>'succeeded'
        AND NOT (status='expired' AND delivered_at IS NULL))",
    )
    .bind(character.to_string())
    .fetch_one(&mut **tx)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn namelock_expiry_respects_clock_bound() {
        assert_eq!(clock_window(102, 2), (98, 102));
        assert_eq!(clock_window(100, 0), (100, 100));
    }

    #[test]
    fn namelock_quote_precedes_credit_and_price() {
        let stream = Uuid::now_v7();
        let lock = Lock::Active(stream, 2, category("OFFENSIVE_NAME"));
        let quote = lock.quote();
        assert!(matches!(lock.confirm(quote.as_deref(),Some(0)),Ok(Some((id,2))) if id==stream));
        assert!(lock.confirm(None, Some(0)).is_err());
        assert!(lock.confirm(quote.as_deref(), Some(70)).is_err());
        assert!(Lock::Clear.confirm(quote.as_deref(), Some(0)).is_err());
        assert!(
            Lock::Held("namelock-multiple")
                .confirm(None, Some(0))
                .is_err()
        );
    }
    #[test]
    fn namelock_owner_messages_render_in_both_locales() {
        for lang in ["pl", "en"] {
            for code in ["NAME_IMPERSONATION", "OFFENSIVE_NAME", "PRIVATE_CASE"] {
                let key = category(code);
                let message = browser_text(lang, key);
                assert!(!message.contains(code) && !message.is_empty() && message != key);
            }
            assert_eq!(category("PRIVATE_CASE"), "namelock-general");
        }
    }
}
