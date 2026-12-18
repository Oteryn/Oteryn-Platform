use super::{
    schema::{self, Snapshot},
    *,
};
use prost::Message;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};

pub(super) const WRITE_LOCK_TIMEOUT: &str = "100ms";

/// Bound pool admission and each transaction's database waits.
pub(super) async fn begin(pool: &PgPool) -> Result<Transaction<'_, Postgres>> {
    begin_with_lock_timeout(pool, WRITE_LOCK_TIMEOUT).await
}

pub(super) async fn begin_read(pool: &PgPool) -> Result<Transaction<'_, Postgres>> {
    // Serving reads can wait briefly for the publisher to commit its projection.
    begin_with_lock_timeout(pool, "300ms").await
}

/// Take the exclusive League publication fence. The longer wait keeps the
/// exclusive request queued while brief shared serving reads drain; later
/// statements return to the ordinary write lock wait.
pub(super) async fn begin_publication(pool: &PgPool) -> Result<Transaction<'_, Postgres>> {
    let mut tx = begin_with_lock_timeout(pool, "500ms").await?;
    sqlx::query("SELECT pg_advisory_xact_lock('league_subjects'::regclass::oid::int, 94000003)")
        .execute(&mut *tx)
        .await?;
    set_lock_timeout(&mut tx, WRITE_LOCK_TIMEOUT).await?;
    Ok(tx)
}

pub(super) async fn set_lock_timeout(
    tx: &mut Transaction<'_, Postgres>,
    timeout: &str,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query("SELECT set_config('lock_timeout', $1, true)")
        .bind(timeout)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn begin_with_lock_timeout(
    pool: &PgPool,
    lock_timeout: &str,
) -> Result<Transaction<'static, Postgres>> {
    let mut tx = tokio::time::timeout(std::time::Duration::from_millis(250), pool.begin())
        .await
        .map_err(|_| Error::Unavailable)??;
    tokio::time::timeout(std::time::Duration::from_millis(250), async {
        sqlx::query("SELECT set_config('lock_timeout', $1, true)")
            .bind(lock_timeout)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SET LOCAL statement_timeout = '2s'")
            .execute(&mut *tx)
            .await?;
        Ok::<(), sqlx::Error>(())
    })
    .await
    .map_err(|_| Error::Unavailable)??;
    Ok(tx)
}
// All league consumers scope advisory fences to the resolved table, so schema
// fixtures (or independent tenants) never contend. Using its OID rather than
// current_schema also preserves coordination across equivalent search paths.
pub(super) const SERVING_LIMIT: usize = 128;

#[derive(Debug)]
pub struct League<A> {
    pub(super) pool: PgPool,
    pub(super) flags: Flags,
    pub(super) authority: A,
    invalid_owner_policy: bool,
    read_clock: fn() -> Result<u64>,
    #[cfg(test)]
    read_lock_timeout: Option<&'static str>,
}
impl<A: Authority> League<A> {
    pub fn new(pool: PgPool, flags: Flags, authority: A) -> Self {
        Self {
            pool,
            flags,
            authority,
            invalid_owner_policy: false,
            read_clock: super::runtime::now,
            #[cfg(test)]
            read_lock_timeout: None,
        }
    }
    pub(super) fn from_owner_policy(
        pool: PgPool,
        policy: config::OwnerPolicy,
        authority: A,
    ) -> Self {
        Self {
            invalid_owner_policy: policy.invalid,
            ..Self::new(pool, policy.flags, authority)
        }
    }
    #[cfg(test)]
    pub(super) fn with_read_clock(mut self, clock: fn() -> Result<u64>) -> Self {
        self.read_clock = clock;
        self
    }
    #[cfg(test)]
    pub(super) fn with_read_lock_timeout(mut self, timeout: &'static str) -> Self {
        self.read_lock_timeout = Some(timeout);
        self
    }
    pub async fn ingest(&self, d: Delivery<'_>, now: u64) -> Result<()> {
        if !self.flags.ready() || !self.flags.ingest {
            return Err(Error::Unavailable);
        }
        schema::id(&d.envelope_id.to_string())?;
        schema::id(&d.transaction_id.to_string())?;
        schema::ensure(
            d.ordinal > 0
                && d.ordinal <= d.count
                && d.count <= i32::MAX as u32
                && !d.signature.is_empty()
                && d.recovery_generation > 0
                && matches!(d.event_type, 10 | 11),
        )?;
        schema::ensure(
            d.occurred_at_unix_ms > 0
                && u64::try_from(d.occurred_at_unix_ms)
                    .is_ok_and(|t| t <= now.saturating_add(1).saturating_mul(1000)),
        )?;
        if (d.occurred_at_unix_ms as u64 / 1000).saturating_add(90 * 86400) <= now {
            return Err(Error::Expired);
        }
        let s = Snapshot::decode(d.wire, d.event_type == 11, now)?;
        check_payload(&d, &s)?;
        schema::ensure(
            !s.final_state()
                || d.finalized_at
                    .is_some_and(|t| t > 0 && t <= now.saturating_add(1)),
        )?;
        let record = s.record()?;
        let record_hash = schema::hash(&record);
        let content_hash = schema::hash(&s.content()?);
        // Receipt identity includes all immutable metadata and exact payload/wire.
        let mut h = Sha256::new();
        h.update(d.transaction_id.as_bytes());
        h.update(d.ordinal.to_be_bytes());
        h.update(d.count.to_be_bytes());
        h.update(d.event_type.to_be_bytes());
        h.update(d.occurred_at_unix_ms.to_be_bytes());
        h.update(d.recovery_generation.to_be_bytes());
        h.update(d.finalized_at.unwrap_or(0).to_be_bytes());
        h.update(Sha256::digest(d.payload));
        h.update(Sha256::digest(d.wire));
        let fingerprint = schema::hash(&h.finalize());
        // One lock order for all league writes, receipt identities and final controls.
        let mut tx = begin_publication(&self.pool).await?;
        let fence = self.authority.admission_fence(&mut tx, now).await?;
        if fence.epoch == 0
            || fence.recovery_generation == 0
            || fence.epoch != schema::number(s.epoch(), false)?
            || fence.recovery_generation != d.recovery_generation
        {
            return Err(Error::Unavailable);
        }
        self.authority.verify(&mut tx, &d, &s).await?;
        let receipt: Option<(Uuid,String)> = sqlx::query_as("SELECT envelope_id,fingerprint FROM league_receipts WHERE envelope_id=$1 OR (transaction_id=$2 AND ordinal=$3)")
            .bind(d.envelope_id).bind(d.transaction_id).bind(d.ordinal as i32).fetch_optional(&mut *tx).await?;
        if let Some((id, old)) = receipt {
            if id == d.envelope_id && old == fingerprint {
                return Ok(());
            }
            // Global receipt collision invalidates the affected feed, not just this request.
            sqlx::query("UPDATE league_subjects SET quarantined=true")
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Err(Error::Conflict);
        }
        let world = schema::id(s.world())?;
        let subject = schema::id(s.subject())?;
        let old = sqlx::query("SELECT wire,epoch::text,revision::text,recovery_generation::text,record_hash,content_hash,final_state,finalized_at,quarantined FROM league_subjects WHERE authority=$1 AND family=$2 AND world_id=$3 AND subject_id=$4 FOR UPDATE")
            .bind(s.authority()).bind(s.family()).bind(world).bind(subject).fetch_optional(&mut *tx).await?;
        let mut same_observation = false;
        if let Some(old) = &old {
            if old
                .try_get::<Option<i64>, _>("finalized_at")?
                .is_some_and(|t| {
                    t <= i64::try_from(now.saturating_sub(90 * 86400)).unwrap_or(i64::MAX)
                })
            {
                return Err(Error::Expired);
            }
            if old.try_get::<bool, _>("quarantined")? {
                return Err(Error::Unavailable);
            }
            let epoch: String = old.try_get("epoch")?;
            let revision: String = old.try_get("revision")?;
            let generation: String = old.try_get("recovery_generation")?;
            let old_epoch = schema::number(&epoch, false)?;
            let old_revision = schema::number(&revision, false)?;
            let next_epoch = schema::number(s.epoch(), false)?;
            let next_revision = schema::number(s.revision(), false)?;
            // Epoch installation/resync requires a separate accepted adapter protocol.
            let recovery =
                next_epoch != old_epoch || generation != d.recovery_generation.to_string();
            if recovery
                && (!self.authority.reconciled_recovery()
                    || next_epoch < old_epoch
                    || schema::number(&generation, false)? > d.recovery_generation)
            {
                return Err(Error::Unavailable);
            }
            if !recovery && next_revision < old_revision {
                return Err(Error::Superseded);
            }
            if !recovery && next_revision > old_revision.saturating_add(1) {
                return Err(Error::MissingPredecessor);
            }
            same_observation = !recovery && next_revision == old_revision;
            let conflict = if same_observation {
                content_hash != old.try_get::<String, _>("content_hash")?
            } else if record_hash == old.try_get::<String, _>("record_hash")? {
                false
            } else if old.try_get::<bool, _>("final_state")? {
                record_hash != old.try_get::<String, _>("record_hash")?
            } else {
                let bytes: Vec<u8> = old.try_get("wire")?;
                let prior = Snapshot::decode(&bytes, d.event_type == 11, now)?;
                transition(&prior, &s).is_err()
            };
            if conflict {
                sqlx::query("UPDATE league_subjects SET quarantined=true WHERE authority=$1 AND family=$2 AND world_id=$3 AND subject_id=$4")
                    .bind(s.authority()).bind(s.family()).bind(world).bind(subject).execute(&mut *tx).await?;
                tx.commit().await?;
                return Err(Error::Conflict);
            }
        } else if !s.correction().is_empty() {
            return Err(Error::MissingPredecessor);
        }
        // Native occurrence cannot acquire a second question identity, including after expiry.
        if let Snapshot::Event(e) = &s
            && let Some(r) = e.event.first()
        {
            let existing: Option<Uuid> = sqlx::query_scalar("SELECT subject_id FROM league_occurrences WHERE authority=$1 AND world_id=$2 AND occurrence_id=$3")
                    .bind(s.authority()).bind(world).bind(schema::id(&r.occurrence_id)?).fetch_optional(&mut *tx).await?;
            if existing.is_some_and(|id| id != subject) {
                return Err(Error::Conflict);
            }
            sqlx::query("INSERT INTO league_occurrences(authority,world_id,occurrence_id,subject_id) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING")
                    .bind(s.authority()).bind(world).bind(schema::id(&r.occurrence_id)?).bind(subject).execute(&mut *tx).await?;
        }
        sqlx::query("INSERT INTO league_receipts(envelope_id,transaction_id,ordinal,event_count,fingerprint) VALUES($1,$2,$3,$4,$5)")
            .bind(d.envelope_id).bind(d.transaction_id).bind(d.ordinal as i32).bind(d.count as i32).bind(fingerprint).execute(&mut *tx).await?;
        if same_observation {
            tx.commit().await?;
            return Ok(());
        }
        // A recovery generation can reuse the pair; keep the first immutable audit.
        sqlx::query("INSERT INTO league_audit(envelope_id,authority,family,world_id,subject_id,epoch,revision,recovery_generation,wire,payload,signature,received_at,occurred_at_unix_ms) VALUES($1,$2,$3,$4,$5,$6::numeric,$7::numeric,$8::numeric,$9,$10,$11,$12,$13) ON CONFLICT(authority,family,world_id,subject_id,epoch,revision) DO NOTHING")
            .bind(d.envelope_id).bind(s.authority()).bind(s.family()).bind(world).bind(subject).bind(s.epoch()).bind(s.revision()).bind(d.recovery_generation.to_string()).bind(d.wire).bind(d.payload).bind(d.signature).bind(i64::try_from(now).map_err(|_| Error::Invalid)?).bind(d.occurred_at_unix_ms).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO league_subjects(authority,family,world_id,subject_id,epoch,revision,recovery_generation,wire,content_hash,record_hash,final_state,finalized_at) VALUES($1,$2,$3,$4,$5::numeric,$6::numeric,$7::numeric,$8,$9,$10,$11,$12) ON CONFLICT(authority,family,world_id,subject_id) DO UPDATE SET epoch=EXCLUDED.epoch,recovery_generation=EXCLUDED.recovery_generation,revision=EXCLUDED.revision,wire=EXCLUDED.wire,content_hash=EXCLUDED.content_hash,record_hash=EXCLUDED.record_hash,final_state=EXCLUDED.final_state,finalized_at=COALESCE(league_subjects.finalized_at,EXCLUDED.finalized_at)")
            .bind(s.authority()).bind(s.family()).bind(world).bind(subject).bind(s.epoch()).bind(s.revision()).bind(d.recovery_generation.to_string()).bind(d.wire).bind(content_hash).bind(record_hash).bind(s.final_state()).bind(if s.final_state() { Some(i64::try_from(d.finalized_at.ok_or(Error::Unavailable)?).map_err(|_| Error::Invalid)?) } else { None }).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    /// Read the projection using the store's clock. The existing route passes
    /// its request timestamp for compatibility with this signature.
    pub async fn read(&self, _request_time: u64) -> Result<Vec<Snapshot>> {
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            self.read_inner(self.read_clock),
        )
        .await
        .map_err(|_| Error::Unavailable)?
    }
    async fn read_inner(&self, clock: impl FnOnce() -> Result<u64>) -> Result<Vec<Snapshot>> {
        self.check_public_policy()?;
        let mut tx = begin_read(&self.pool).await?;
        let (fence, watermarks, now) = self.serving_fence_with_clock(&mut tx, clock).await?;
        let snapshots = self.read_decisions(&mut tx, fence, watermarks, now).await?;
        tx.commit().await?;
        Ok(snapshots)
    }

    pub(super) fn check_public_policy(&self) -> Result<()> {
        if self.flags.invalid_policy || self.invalid_owner_policy {
            return Err(Error::InvalidPolicy);
        }
        if !self.flags.enabled || !self.flags.public {
            return Err(Error::Unavailable);
        }
        if !self.flags.ready() {
            return Err(Error::MissingGameData);
        }
        Ok(())
    }

    pub(super) async fn serving_fence(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> Result<(Fence, [u64; 2], u64)> {
        self.check_public_policy()?;
        self.serving_fence_with_clock(tx, self.read_clock).await
    }

    #[cfg(test)]
    pub(super) async fn read_with_clock(
        &self,
        deadline: tokio::time::Instant,
        clock: impl FnOnce() -> Result<u64>,
    ) -> Result<Vec<Snapshot>> {
        oteryn_db::check_deadline(deadline)?;
        tokio::time::timeout_at(deadline, self.read_inner(clock))
            .await
            .map_err(|_| Error::Unavailable)?
    }

    async fn serving_fence_with_clock(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        clock: impl FnOnce() -> Result<u64>,
    ) -> Result<(Fence, [u64; 2], u64)> {
        #[cfg(test)]
        if let Some(timeout) = self.read_lock_timeout {
            set_lock_timeout(tx, timeout).await?;
        }
        sqlx::query(
            "SELECT pg_advisory_xact_lock_shared('league_subjects'::regclass::oid::int, 94000003)",
        )
        .execute(&mut **tx)
        .await?;
        // Check freshness at the time we can read the locked projection.
        let now = clock()?;
        let (fence, [events, seasons]) = self.authority.serving_fence(tx, now).await?;
        if !fence.valid(now) {
            return Err(Error::Unavailable);
        }
        // Check feed-wide completeness independently of the serving bound.
        // Staging previews have their own read path and no Game audit evidence.
        let incomplete: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM league_subjects s
                WHERE ($6::text IS NULL OR s.authority=$6)
                  AND s.authority<>'staging-sample'
                  AND (s.finalized_at IS NULL OR s.finalized_at>$1)
                  AND NOT EXISTS(
                      SELECT 1 FROM league_feed_withdrawals w
                      WHERE w.authority=s.authority AND w.family=s.family AND w.world_id=s.world_id
                        AND w.subject_id=s.subject_id AND w.withdrawn
                  )
                  AND (
                      s.quarantined OR s.epoch<>$2::numeric OR s.recovery_generation<>$3::numeric
                      OR (convert_from(s.wire,'UTF8')::jsonb->>'source_observed_at')::numeric >
                          CASE s.family WHEN 'world_event_outcome' THEN $4::numeric
                                        WHEN 'guild_season' THEN $5::numeric ELSE 0 END
                      OR NOT EXISTS(
                          SELECT 1 FROM league_audit a
                          WHERE a.authority=s.authority AND a.family=s.family AND a.world_id=s.world_id
                            AND a.subject_id=s.subject_id AND a.epoch=s.epoch AND a.revision=s.revision
                            AND octet_length(a.signature)>0 AND a.occurred_at_unix_ms/1000>$1
                      )
                  )
            )",
        )
        .bind(i64::try_from(now.saturating_sub(90 * 86400)).map_err(|_| Error::Invalid)?)
        .bind(fence.epoch.to_string())
        .bind(fence.recovery_generation.to_string())
        .bind(events.to_string())
        .bind(seasons.to_string())
        .bind(self.authority.serving_authority()?)
        .fetch_one(&mut **tx)
        .await?;
        if incomplete {
            return Err(Error::Unavailable);
        }
        Ok((fence, [events, seasons], now))
    }

    pub(super) async fn read_decisions(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        fence: Fence,
        [events, seasons]: [u64; 2],
        now: u64,
    ) -> Result<Vec<Snapshot>> {
        let rows = sqlx::query(
            "SELECT s.family,s.wire,s.quarantined,s.epoch::text,s.recovery_generation::text,
                    s.content_hash,s.record_hash,EXISTS(
                        SELECT 1 FROM league_audit a
                        WHERE a.authority=s.authority AND a.family=s.family AND a.world_id=s.world_id
                          AND a.subject_id=s.subject_id AND a.epoch=s.epoch AND a.revision=s.revision
                          AND octet_length(a.signature)>0 AND a.occurred_at_unix_ms/1000>$1
                    ) AS audit_available
             FROM league_subjects s
             WHERE ($3::text IS NULL OR s.authority=$3)
               AND s.authority<>'staging-sample'
               AND (s.finalized_at IS NULL OR s.finalized_at>$1)
               AND NOT EXISTS(
                   SELECT 1 FROM league_feed_withdrawals w
                   WHERE w.authority=s.authority AND w.family=s.family AND w.world_id=s.world_id
                     AND w.subject_id=s.subject_id AND w.withdrawn
               )
             ORDER BY s.authority,s.family,s.world_id,s.subject_id LIMIT $2",
        )
        .bind(i64::try_from(now.saturating_sub(90 * 86400)).map_err(|_| Error::Invalid)?)
        .bind(SERVING_LIMIT as i64)
        .bind(self.authority.serving_authority()?)
        .fetch_all(&mut **tx)
        .await?;
        let mut out = vec![];
        for row in rows {
            if !row.try_get::<bool, _>("audit_available")?
                || row.try_get::<bool, _>("quarantined")?
                || row.try_get::<String, _>("epoch")? != fence.epoch.to_string()
                || row.try_get::<String, _>("recovery_generation")?
                    != fence.recovery_generation.to_string()
            {
                return Err(Error::Unavailable);
            }
            let wire: Vec<u8> = row.try_get("wire")?;
            let s = Snapshot::decode(
                &wire,
                row.try_get::<String, _>("family")? == "guild_season",
                now,
            )?;
            self.authority.verify_served(tx, &s, &wire).await?;
            if schema::hash(&s.content()?) != row.try_get::<String, _>("content_hash")?
                || schema::hash(&s.record()?) != row.try_get::<String, _>("record_hash")?
            {
                return Err(Error::Unavailable);
            }
            let complete = match s {
                Snapshot::Event(_) => events,
                Snapshot::Season(_) => seasons,
            };
            if s.observed()? > complete {
                return Err(Error::Unavailable);
            }
            if match &s {
                Snapshot::Event(e) => e
                    .event
                    .first()
                    .is_some_and(|r| matches!(r.state.as_str(), "SETTLED" | "VOID" | "CLOSED")),
                Snapshot::Season(e) => !e.season.is_empty(),
            } {
                out.push(s);
            }
        }
        Ok(out)
    }
    /// Scheduler-owned cleanup; never removes replay/final-state controls.
    pub async fn expire(&self, now: u64) -> Result<()> {
        if !self.flags.ready() {
            return Err(Error::Unavailable);
        }
        let cutoff = i64::try_from(now.saturating_sub(90 * 86400)).map_err(|_| Error::Invalid)?;
        let mut tx = begin_publication(&self.pool).await?;
        sqlx::query("DELETE FROM league_audit WHERE ctid IN (SELECT ctid FROM league_audit WHERE occurred_at_unix_ms / 1000 <= $1 ORDER BY occurred_at_unix_ms / 1000 LIMIT 256)")
            .bind(cutoff)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE league_subjects SET wire=''::bytea WHERE ctid IN (SELECT ctid FROM league_subjects WHERE finalized_at <= $1 AND octet_length(wire)>0 LIMIT 256)")
            .bind(cutoff)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
pub(super) fn check_payload(d: &Delivery<'_>, s: &Snapshot) -> Result<()> {
    let record = s.record()?;
    let hash = Sha256::digest(&record).to_vec();
    match s {
        Snapshot::Event(e) => {
            let p = WorldEventOutcomeDecidedV1::decode(d.payload).map_err(|_| Error::Invalid)?;
            schema::ensure(
                p.encode_to_vec() == d.payload
                    && p.record == record
                    && p.record_sha256 == hash
                    && p.subject_event_id == schema::id(s.subject())?.as_bytes()
                    && p.recovery_generation == d.recovery_generation,
            )?;
            let r = e.event.first().ok_or(Error::Unavailable)?;
            schema::ensure(
                r.evidence_sha256.len() == 1
                    && schema::hash_bytes_equal(&p.source_evidence_sha256, &r.evidence_sha256[0]),
            )
        }
        Snapshot::Season(e) => {
            let p = GuildSeasonStandingsDecidedV1::decode(d.payload).map_err(|_| Error::Invalid)?;
            schema::ensure(
                !e.season.is_empty()
                    && p.encode_to_vec() == d.payload
                    && p.record_sha256 == hash
                    && p.season_id == schema::id(s.subject())?.as_bytes()
                    && p.recovery_generation == d.recovery_generation,
            )
        }
    }
}
pub(super) fn nonterminal_transition(previous: &str, next: &schema::Event) -> bool {
    matches!(
        (previous, next.state.as_str()),
        ("SCHEDULED", "LOCKED" | "VOID") | ("LOCKED", "SETTLED" | "VOID")
    ) && next.correction_of.is_empty()
}

pub(super) fn transition(old: &Snapshot, new: &Snapshot) -> Result<()> {
    match (old, new) {
        (Snapshot::Event(a), Snapshot::Event(b)) => {
            let a = a.event.first().ok_or(Error::Unavailable)?;
            let b = b.event.first().ok_or(Error::Unavailable)?;
            let mut x = a.clone();
            let mut y = b.clone();
            for e in [&mut x, &mut y] {
                e.state.clear();
                e.outcome.clear();
                e.decided_at.clear();
                e.correction_of.clear();
                e.reason_code.clear();
                e.evidence_sha256.clear();
            }
            schema::ensure(x == y)?;
            let terminal = matches!(a.state.as_str(), "SETTLED" | "VOID");
            if b.state == "CLOSED" {
                schema::ensure(
                    terminal
                        && a.outcome == b.outcome
                        && a.decided_at == b.decided_at
                        && a.evidence_sha256 == b.evidence_sha256
                        && a.correction_of == b.correction_of,
                )
            } else if terminal {
                schema::ensure(
                    matches!(b.state.as_str(), "SETTLED" | "VOID")
                        && b.reason_code == "CORRECTION"
                        && b.correction_of == [schema::hash(&old.record()?)]
                        && a.evidence_sha256 != b.evidence_sha256,
                )
            } else {
                schema::ensure(nonterminal_transition(&a.state, b))
            }
        }
        (Snapshot::Season(a), Snapshot::Season(b)) => {
            let a = a.season.first().ok_or(Error::Unavailable)?;
            let b = b.season.first().ok_or(Error::Unavailable)?;
            schema::ensure(
                a.state == "OPEN"
                    && a.ruleset_revision == b.ruleset_revision
                    && a.starts_at == b.starts_at
                    && a.ends_at == b.ends_at
                    && a.freeze_at == b.freeze_at
                    && a.challenges == b.challenges,
            )?;
            schema::ensure(
                (a.standings == b.standings && a.correction_of == b.correction_of)
                    || b.correction_of == [schema::hash(&old.record()?)],
            )
        }
        _ => Err(Error::Invalid),
    }
}
