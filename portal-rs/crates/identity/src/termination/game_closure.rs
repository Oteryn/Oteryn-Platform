//! Pinned PLAT3 candidate adapter. Transport and owner acceptance remain explicit seams.
//! No network I/O runs under an account lock. Commands/replay evidence are durable;
//! timeouts, partial detach and unauthenticated input never establish closure eligibility.
pub mod http;
pub mod reconcile;
pub mod runtime;
mod wire;
use super::*;
use ed25519_dalek::{Signature, VerifyingKey};
use prost::Message;
use sha2::{Digest, Sha256, Sha512};
pub use wire::{AccountClosureDecisionV1, Intent, Projection, Receipt, Watermark};

/// Each owner question is independent. No environment flag silently answers one.
#[derive(Debug, Clone, Copy, Default)]
pub struct Settings {
    pub enabled: bool,
    pub v2_qualified: bool,
    pub reversible_quarantine_accepted: bool,
    pub disposition_and_retention_accepted: bool,
    pub conflict_operator_configured: bool,
}
impl Settings {
    fn ready(self) -> Result<()> {
        if self.enabled
            && self.v2_qualified
            && self.reversible_quarantine_accepted
            && self.disposition_and_retention_accepted
            && self.conflict_operator_configured
        {
            Ok(())
        } else {
            Err(Error::Disabled)
        }
    }
}
/// Conservative owner override: retain reversible quarantine instead of issuing
/// permanent disposition. This is a policy value, not another activation flag.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FinalDisposition {
    #[default]
    GameVerified,
    Hold,
}
/// Operational bounds accepted by the owner; overrides can only tighten the
/// contract's work/freshness/TTL ceilings.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub ttl_seconds: u64,
    pub max_pending: i64,
    pub stale_seconds: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            ttl_seconds: 300,
            max_pending: 40,
            stale_seconds: 30,
        }
    }
}
impl Limits {
    pub fn validate(self) -> Result<Self> {
        if !(1..=300).contains(&self.ttl_seconds)
            || !(1..=40).contains(&self.max_pending)
            || !(2..=30).contains(&self.stale_seconds)
        {
            return Err(Error::InvalidInput);
        }
        Ok(self)
    }
}
pub type RecoveryFuture<'a> = Pin<Box<dyn Future<Output = Result<u64>> + Send + 'a>>;
/// Trusted reconciler must lock its nonrollback fence in this transaction. A restore
/// cannot race proof use. Native session/security generations are not this fence.
pub trait RecoveryFence: std::fmt::Debug + Send + Sync {
    fn current<'a>(&'a self, tx: &'a mut Transaction<'_, Postgres>) -> RecoveryFuture<'a>;
}
#[derive(Debug)]
pub struct UnavailableRecoveryFence;
impl RecoveryFence for UnavailableRecoveryFence {
    fn current<'a>(&'a self, _: &'a mut Transaction<'_, Postgres>) -> RecoveryFuture<'a> {
        Box::pin(async { Err(Error::UnknownState) })
    }
}
/// Wrap the existing sudo/blocker/credential adapter. Never substitute an account
/// identifier for ActorProof. Default application wiring remains unchanged.
#[derive(Debug)]
pub struct GameBoundary {
    settings: Settings,
    limits: Limits,
    final_disposition: FinalDisposition,
    local: Arc<dyn Boundary>,
    recovery: Arc<dyn RecoveryFence>,
    publisher: Option<VerifyingKey>,
    authority: String,
    portfolio_authority: String,
}
impl GameBoundary {
    pub fn new(
        settings: Settings,
        local: Arc<dyn Boundary>,
        recovery: Arc<dyn RecoveryFence>,
        publisher: impl Into<Option<VerifyingKey>>,
        authority: String,
    ) -> Result<Self> {
        if authority.is_empty()
            || authority.len() > 128
            || !authority
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        {
            return Err(Error::InvalidInput);
        }
        Ok(Self {
            settings,
            limits: Limits::default(),
            final_disposition: FinalDisposition::default(),
            local,
            recovery,
            publisher: publisher.into(),
            portfolio_authority: authority.clone(),
            authority,
        })
    }
    fn with_portfolio_authority(mut self, authority: String) -> Self {
        self.portfolio_authority = authority;
        self
    }
    pub fn with_final_disposition(mut self, policy: FinalDisposition) -> Self {
        self.final_disposition = policy;
        self
    }
    pub fn with_limits(mut self, limits: Limits) -> Result<Self> {
        self.limits = limits.validate()?;
        Ok(self)
    }
    fn verify(&self, raw: &[u8], signature: &[u8], max: usize) -> Result<()> {
        self.settings.ready()?;
        if raw.is_empty() || raw.len() > max {
            return Err(Error::InvalidInput);
        }
        let signature = Signature::from_slice(signature).map_err(|_| Error::Unauthorized)?;
        self.publisher
            .as_ref()
            .ok_or(Error::Unauthorized)?
            .verify_strict(raw, &signature)
            .map_err(|_| Error::Unauthorized)
    }
    async fn recovery(&self, tx: &mut Transaction<'_, Postgres>) -> Result<u64> {
        let generation = self.recovery.current(tx).await?;
        if generation == 0 {
            return Err(Error::UnknownState);
        }
        Ok(generation)
    }
    /// Compatibility entry point for callers that authenticate with a detached signature.
    pub async fn ingest_receipt(&self, pool: &PgPool, raw: &[u8], signature: &[u8]) -> Result<()> {
        self.verify(raw, signature, 2048)?;
        self.store_receipt(pool, raw).await.map(|_| ())
    }
    async fn store_receipt(&self, pool: &PgPool, raw: &[u8]) -> Result<(AccountId, Uuid)> {
        self.settings.ready()?;
        let receipt = Receipt::parse(raw)?;
        if receipt.source_authority != self.authority {
            return Err(Error::Unauthorized);
        }
        let mut tx = pool.begin().await?;
        let operation = wire::id(&receipt.operation_id)?;
        let command: Option<(Vec<u8>,Vec<u8>,AccountId)>=sqlx::query_as("SELECT c.intent,c.intent_sha256,w.account_id FROM plat3_closure_commands c JOIN plat3_closure_work w USING(termination_id) WHERE c.operation_id=$1")
            .bind(operation).fetch_optional(&mut *tx).await?;
        let (intent_raw, intent_hash, account) = command.ok_or(Error::NoPending)?;
        lock(&mut tx, account).await?.ok_or(Error::UnknownState)?;
        let existing: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT receipt FROM plat3_closure_receipts WHERE operation_id=$1")
                .bind(operation)
                .fetch_optional(&mut *tx)
                .await?;
        if existing.as_deref() == Some(raw) {
            // These immutable bytes were validated in the original generation.
            tx.commit().await?;
            return Ok((account, operation));
        }
        let current = self.recovery(&mut tx).await?;
        if wire::number(&receipt.decided_at, false)? > now(&mut tx).await?.saturating_add(5) {
            return Err(Error::UnknownState);
        }
        let intent = Intent::parse(&intent_raw)?;
        // A delayed receipt binds to its original decision. Using a historical
        // Close as proof still requires independently refreshed projections.
        let decided_generation = wire::number(&receipt.recovery_generation, true)?;
        receipt.bind(&intent, decided_generation.min(current))?;
        if digest(&intent_raw) != intent_hash {
            return Err(Error::UnknownState);
        }
        if existing.is_some() {
            let recorded = sqlx::query(
                "INSERT INTO plat3_closure_receipt_conflicts(operation_id,receipt_sha256,receipt)
                 VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
            )
            .bind(operation)
            .bind(digest(raw))
            .bind(raw)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if recorded == 0 {
                // A byte-identical conflict replay adds no evidence after review.
                return Err(Error::Conflict);
            }
            sqlx::query(
                "UPDATE plat3_closure_work SET invalid=true,
                    receipt_conflict_operation_id=CASE
                        WHEN NOT invalid OR receipt_conflict_operation_id=$2 THEN $2 END
                 WHERE termination_id=$1",
            )
            .bind(wire::id(&intent.termination_id)?)
            .bind(operation)
            .execute(&mut *tx)
            .await?;
            reconcile::archive_current_projection(&mut tx, account).await?;
            tx.commit().await?;
            return Err(Error::Conflict);
        }
        let hash = digest(raw);
        sqlx::query("INSERT INTO plat3_closure_receipts(operation_id,receipt,signature,receipt_sha256,recovery_generation) VALUES($1,$2,$3,$4,$5)")
            .bind(operation).bind(raw).bind(publication_digest(raw)).bind(&hash).bind(&receipt.recovery_generation).execute(&mut *tx).await?;
        let payload = AccountClosureDecisionV1 {
            intent_sha256: intent_hash,
            receipt: raw.to_vec(),
            receipt_sha256: hash,
            recovery_generation: decided_generation,
        }
        .encode_to_vec();
        let decided_at = OffsetDateTime::from_unix_timestamp(wire::time(&receipt.decided_at)?)
            .map_err(|_| Error::InvalidInput)?;
        sqlx::query("INSERT INTO plat3_closure_audit_outbox(operation_id,payload,expires_at) VALUES($1,$2,$3::timestamptz+interval '90 days')")
            .bind(operation)
            .bind(payload)
            .bind(decided_at)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok((account, operation))
    }
    pub async fn ingest_projection(
        &self,
        pool: &PgPool,
        raw: &[u8],
        signature: &[u8],
    ) -> Result<()> {
        self.verify(raw, signature, 2048)?;
        let (_, quarantined) = self.store_projection(pool, raw).await?;
        if quarantined {
            return Err(Error::UnknownState);
        }
        Ok(())
    }
    async fn store_projection(&self, pool: &PgPool, raw: &[u8]) -> Result<(AccountId, bool)> {
        self.settings.ready()?;
        let projection = Projection::parse(raw)?;
        if projection.source_authority != self.authority {
            return Err(Error::Unauthorized);
        }
        let mut tx = pool.begin().await?;
        let account = wire::id(&projection.account_id)?;
        lock(&mut tx, account).await?.ok_or(Error::UnknownState)?;
        let now = now(&mut tx).await?;
        if wire::number(&projection.source_observed_at, false)? > now + 5 {
            return Err(Error::InvalidInput);
        }
        let (epoch, invalid): (String, bool) = sqlx::query_as(
            "SELECT highest_epoch,invalid FROM plat3_closure_feed WHERE id=1 FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await?;
        let incoming = wire::number(&projection.projection_epoch, true)?;
        let highest = wire::number(&epoch, false)?;
        if invalid {
            return Err(Error::UnknownState);
        }
        let existing: Option<(Vec<u8>, String, String, bool)> = sqlx::query_as(
            "SELECT snapshot,epoch,revision,invalid FROM plat3_closure_snapshots
             WHERE account_id=$1 FOR UPDATE",
        )
        .bind(account)
        .fetch_optional(&mut *tx)
        .await?;
        let replay = existing
            .as_ref()
            .is_some_and(|(snapshot, _, _, invalid)| !invalid && snapshot == raw);
        if incoming < highest {
            // Acknowledge the retained terminal publication without restoring
            // its eligibility as proof in the current feed epoch.
            return if replay
                && projection.closures.first().is_some_and(|record| {
                    matches!(record.closure_state.as_str(), "CANCELLED" | "FINALIZED")
                }) {
                Ok((account, false))
            } else {
                Err(Error::UnknownState)
            };
        }
        // Cancellation, finalization and publication serialize on this account.
        // Keep collecting proof for issued resolutions until Game confirms them.
        // A confirmed result can be republished unchanged in a newer epoch.
        // The locked feed row serializes this decision with watermark advances.
        let has_work: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM plat3_closure_work w
                 JOIN account_terminations t ON t.id=w.termination_id AND t.account_id=w.account_id
                 WHERE w.account_id=$1
                   AND w.generation=(SELECT max(latest.generation) FROM plat3_closure_work latest WHERE latest.account_id=$1)
                   AND ((t.cancelled_at IS NULL AND t.finalized_at IS NULL AND w.resolution IS NULL)
                        OR (w.resolution IS NOT NULL AND w.close_operation_id IS NOT NULL
                            AND NOT EXISTS (
                               SELECT 1 FROM plat3_closure_commands c
                               JOIN plat3_closure_receipts r USING(operation_id)
                               JOIN plat3_closure_snapshots s ON s.account_id=w.account_id
                               CROSS JOIN LATERAL (
                                   SELECT convert_from(s.snapshot,'UTF8')::jsonb->'closures' AS closures,
                                          convert_from(r.receipt,'UTF8')::jsonb AS receipt
                               ) evidence
                               WHERE c.termination_id=w.termination_id
                                 AND c.command='ResolveAccountClosure'
                                 AND NOT EXISTS (
                                     SELECT 1 FROM plat3_closure_commands newer
                                     WHERE newer.termination_id=c.termination_id
                                       AND newer.command=c.command AND newer.source_revision>c.source_revision
                                 )
                                 AND NOT w.invalid AND NOT s.invalid
                                 AND evidence.receipt->>'outcome'='COMMITTED'
                                 AND evidence.closures->0->>'operation_id'=c.operation_id::text
                                 AND evidence.closures->0->>'receipt_digest'=encode(r.receipt_sha256,'hex')
                                 AND evidence.closures->0->>'termination_id'=t.id::text
                                 AND evidence.closures->0->>'closure_state'=
                                     CASE WHEN t.cancelled_at IS NOT NULL THEN 'CANCELLED'
                                          WHEN t.finalized_at IS NOT NULL THEN 'FINALIZED' END
                                 AND evidence.closures->0->>'closure_state'=
                                     evidence.receipt->'result_data'->>'closure_state'
                                 AND evidence.closures->0->>'lifecycle_generation'=
                                     evidence.receipt->'result_data'->>'lifecycle_generation'
                                 AND evidence.closures->0->>'proof_sha256'=
                                     evidence.receipt->'result_data'->>'proof_sha256'
                                 AND (s.epoch=$2 OR evidence.closures
                                                     <> convert_from($3,'UTF8')::jsonb->'closures')
                            )))
             )",
        )
        .bind(account)
        .bind(&projection.projection_epoch)
        .bind(raw)
        .fetch_one(&mut *tx)
        .await?;
        if !has_work {
            return if replay {
                Ok((account, false))
            } else {
                Err(Error::NoPending)
            };
        }
        if incoming > highest {
            sqlx::query("UPDATE plat3_closure_feed SET highest_epoch=$1,watermark=NULL,signature=NULL WHERE id=1")
                .bind(&projection.projection_epoch).execute(&mut *tx).await?;
        }
        let mut gap = false;
        if let Some((old, epoch, revision, invalid)) = existing {
            let pair = (wire::number(&epoch, true)?, wire::number(&revision, true)?);
            let new = (
                incoming,
                wire::number(&projection.projection_revision, true)?,
            );
            if new < pair {
                tx.commit().await?;
                return Ok((account, false));
            }
            if new == pair {
                let old = Projection::parse(&old)?;
                if old.closures != projection.closures {
                    reconcile::archive_current_projection(&mut tx, account).await?;
                    reconcile::archive_projection(&mut tx, account, &projection, raw).await?;
                    sqlx::query(
                        "UPDATE plat3_closure_snapshots SET invalid=true WHERE account_id=$1",
                    )
                    .bind(account)
                    .execute(&mut *tx)
                    .await?;
                    tx.commit().await?;
                    return Err(Error::Conflict);
                }
                tx.commit().await?;
                return Ok((account, invalid));
            }
            let missing_revision = new.0 == pair.0 && new.1 != pair.1.saturating_add(1);
            if missing_revision {
                reconcile::archive_current_projection(&mut tx, account).await?;
                reconcile::archive_projection(&mut tx, account, &projection, raw).await?;
            }
            gap = invalid || missing_revision;
        }
        sqlx::query("INSERT INTO plat3_closure_snapshots(account_id,snapshot,signature,epoch,revision,invalid) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(account_id) DO UPDATE SET snapshot=EXCLUDED.snapshot,signature=EXCLUDED.signature,epoch=EXCLUDED.epoch,revision=EXCLUDED.revision,invalid=EXCLUDED.invalid")
            .bind(account).bind(raw).bind(publication_digest(raw)).bind(&projection.projection_epoch).bind(&projection.projection_revision).bind(gap).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok((account, gap))
    }
    /// Watermark freshness alone never repairs a revision conflict or recovery cut.
    pub async fn ingest_watermark(
        &self,
        pool: &PgPool,
        raw: &[u8],
        signature: &[u8],
    ) -> Result<()> {
        self.verify(raw, signature, 512)?;
        self.store_watermark(pool, raw).await
    }
    async fn store_watermark(&self, pool: &PgPool, raw: &[u8]) -> Result<()> {
        self.settings.ready()?;
        let watermark = Watermark::parse(raw)?;
        if watermark.source_authority != self.authority {
            return Err(Error::Unauthorized);
        }
        let mut tx = pool.begin().await?;
        let (epoch, old, invalid): (String, Option<Vec<u8>>, bool) = sqlx::query_as(
            "SELECT highest_epoch,watermark,invalid FROM plat3_closure_feed WHERE id=1 FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await?;
        let now = now(&mut tx).await?;
        if wire::number(&watermark.observed_at, false)? > now.saturating_add(1) {
            return Err(Error::UnknownState);
        }
        if wire::number(&watermark.projection_epoch, true)? > wire::number(&epoch, false)? {
            // Observing a newer authenticated epoch withdraws every old proof,
            // even when the resync snapshots have not reached Platform yet.
            sqlx::query("UPDATE plat3_closure_feed SET highest_epoch=$1,watermark=NULL,signature=NULL WHERE id=1")
                .bind(&watermark.projection_epoch).execute(&mut *tx).await?;
            tx.commit().await?;
            return Err(Error::UnknownState);
        }
        if invalid || epoch != watermark.projection_epoch {
            return Err(Error::UnknownState);
        }
        if let Some(old) = old {
            let old = Watermark::parse(&old)?;
            if wire::number(&watermark.complete_through, false)?
                < wire::number(&old.complete_through, false)?
            {
                return Err(Error::UnknownState);
            }
        }
        sqlx::query("UPDATE plat3_closure_feed SET watermark=$1,signature=$2 WHERE id=1")
            .bind(raw)
            .bind(publication_digest(raw))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    /// Durable CC outbox access for an authenticated, rate-limited Character
    /// transport adapter. No background sender or page-render network call exists.
    /// Expiry never removes an unreceipted command from the pending rescan.
    pub async fn pending_intents(
        &self,
        pool: &PgPool,
        after_revision: i64,
        limit: i64,
    ) -> Result<Vec<Vec<u8>>> {
        self.settings.ready()?;
        if after_revision < 0 || !(1..=40).contains(&limit) {
            return Err(Error::InvalidInput);
        }
        self.reconcile_resolutions(pool, limit).await?;
        Ok(sqlx::query_scalar("SELECT c.intent FROM plat3_closure_commands c WHERE c.source_revision>$1 AND NOT EXISTS(SELECT 1 FROM plat3_closure_receipts r WHERE r.operation_id=c.operation_id) ORDER BY c.source_revision LIMIT $2")
            .bind(after_revision).bind(limit).fetch_all(pool).await?)
    }
    pub async fn read_intent(&self, pool: &PgPool, operation: Uuid) -> Result<Option<Vec<u8>>> {
        self.settings.ready()?;
        wire::id(&operation.to_string())?;
        Ok(
            sqlx::query_scalar("SELECT intent FROM plat3_closure_commands WHERE operation_id=$1")
                .bind(operation)
                .fetch_optional(pool)
                .await?,
        )
    }
    async fn enqueue(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        termination: &Termination,
        decision: Option<&str>,
    ) -> Result<()> {
        self.settings.ready()?;
        let (generation,close,resolution):(i64,Option<Uuid>,Option<String>)=sqlx::query_as("SELECT generation,close_operation_id,resolution FROM plat3_closure_work WHERE termination_id=$1 AND account_id=$2 AND NOT invalid FOR UPDATE")
            .bind(termination.id).bind(termination.account_id).fetch_optional(&mut **tx).await?.ok_or(Error::UnknownState)?;
        let mut retry_generation = None;
        if let Some(resolution) = &resolution {
            if Some(resolution.as_str()) != decision {
                return Err(Error::UnknownState);
            }
            let previous: Option<(Vec<u8>, Option<Vec<u8>>)> = sqlx::query_as("SELECT c.intent,r.receipt FROM plat3_closure_commands c LEFT JOIN plat3_closure_receipts r USING(operation_id) WHERE c.termination_id=$1 AND c.command='ResolveAccountClosure' ORDER BY c.source_revision DESC LIMIT 1").bind(termination.id).fetch_optional(&mut **tx).await?;
            let Some((intent, Some(receipt))) = previous else {
                return Ok(());
            };
            let receipt = Receipt::parse(&receipt)?;
            if receipt.outcome != "REJECTED"
                || !matches!(
                    receipt.result_code.as_str(),
                    "CHAR_CMD_INTENT_EXPIRED" | "CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION"
                )
            {
                return Ok(());
            }
            retry_generation = Some(
                i64::try_from(wire::number(
                    &Intent::parse(&intent)?.lifecycle_generation,
                    true,
                )?)
                .map_err(|_| Error::UnknownState)?,
            );
        }
        // Cancellation before a close intent has no remote effect to reverse.
        if decision == Some("CANCEL") && close.is_none() {
            advance(tx, termination.account_id, generation).await?;
            sqlx::query(
                "UPDATE plat3_closure_work SET resolution='CANCEL' WHERE termination_id=$1",
            )
            .bind(termination.id)
            .execute(&mut **tx)
            .await?;
            return Ok(());
        }
        let recovery = self.recovery(tx).await?;
        if decision.is_none()
            && let Some(operation) = close
        {
            let previous: Option<Vec<u8>> = sqlx::query_scalar(
                "SELECT receipt FROM plat3_closure_receipts WHERE operation_id=$1",
            )
            .bind(operation)
            .fetch_optional(&mut **tx)
            .await?;
            let Some(previous) = previous else {
                return Ok(());
            };
            let receipt = Receipt::parse(&previous)?;
            if receipt.outcome != "REJECTED"
                || !matches!(
                    receipt.result_code.as_str(),
                    "CHAR_CMD_INTENT_EXPIRED" | "CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION"
                )
            {
                return Ok(());
            }
            // Only an authenticated terminal refusal plus the locked reconciled
            // recovery floor can authorize a fresh attempt; never a timeout.
            if wire::number(&receipt.recovery_generation, true)? > recovery {
                return Err(Error::UnknownState);
            }
        }
        let current: i64 = sqlx::query_scalar(
            "SELECT generation FROM plat3_closure_lifecycle WHERE account_id=$1 FOR UPDATE",
        )
        .bind(termination.account_id)
        .fetch_one(&mut **tx)
        .await?;
        let generation = retry_generation.unwrap_or(generation);
        if current != generation {
            return Err(Error::UnknownState);
        }
        let now = now(tx).await?;
        let operation = Uuid::now_v7();
        let next = if decision.is_some() {
            if retry_generation.is_some() {
                generation
            } else {
                generation.checked_add(1).ok_or(Error::UnknownState)?
            }
        } else {
            generation
        };
        // Serialize issuance/backlog across accounts; resolution and close use the
        // same CC queue. Cancellation must remain possible at capacity.
        sqlx::query("SELECT id FROM plat3_closure_feed WHERE id=1 FOR UPDATE")
            .execute(&mut **tx)
            .await?;
        let pending:i64=sqlx::query_scalar("SELECT count(*) FROM plat3_closure_commands c WHERE NOT EXISTS(SELECT 1 FROM plat3_closure_receipts r WHERE r.operation_id=c.operation_id)").fetch_one(&mut **tx).await?;
        if decision != Some("CANCEL") && pending >= self.limits.max_pending {
            return Err(Error::UnknownState);
        }
        let mut intent = Intent::new(termination, operation, next, recovery, now, close, decision)?;
        let revision: i64 = sqlx::query_scalar("SELECT nextval('plat3_closure_source_revision')")
            .fetch_one(&mut **tx)
            .await?;
        let highest: Option<i64> =
            sqlx::query_scalar("SELECT max(source_revision) FROM plat3_closure_commands")
                .fetch_one(&mut **tx)
                .await?;
        if highest.is_some_and(|highest| revision <= highest) {
            return Err(Error::UnknownState);
        }
        intent.source_revision = revision.to_string();
        intent.expires_at_source = now
            .checked_add(self.limits.ttl_seconds)
            .ok_or(Error::UnknownState)?
            .to_string();
        let bytes = intent.bytes()?;
        sqlx::query("INSERT INTO plat3_closure_commands(operation_id,termination_id,command,intent,intent_sha256,source_revision) VALUES($1,$2,$3,$4,$5,$6)")
            .bind(operation).bind(termination.id).bind(&intent.command).bind(&bytes).bind(digest(&bytes)).bind(revision).execute(&mut **tx).await?;
        if let Some(decision) = decision {
            if retry_generation.is_none() {
                advance(tx, termination.account_id, generation).await?;
            }
            sqlx::query("UPDATE plat3_closure_work SET resolution=$2 WHERE termination_id=$1")
                .bind(termination.id)
                .bind(decision)
                .execute(&mut **tx)
                .await?;
        } else {
            sqlx::query(
                "UPDATE plat3_closure_work SET close_operation_id=$2 WHERE termination_id=$1",
            )
            .bind(termination.id)
            .bind(operation)
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }
    /// Bounded independent reconciliation of terminal semantic decisions.
    pub async fn reconcile_resolutions(&self, pool: &PgPool, limit: i64) -> Result<()> {
        self.settings.ready()?;
        let rows: Vec<Termination> = sqlx::query_as("SELECT t.* FROM account_terminations t JOIN plat3_closure_work w ON w.termination_id=t.id WHERE w.resolution IS NOT NULL AND NOT w.invalid AND EXISTS(SELECT 1 FROM plat3_closure_commands c JOIN plat3_closure_receipts r USING(operation_id) WHERE c.termination_id=t.id AND c.command='ResolveAccountClosure') ORDER BY w.next_resolution_attempt,t.id LIMIT $1").bind(limit.clamp(1,1000)).fetch_all(pool).await?;
        for termination in rows {
            let mut tx = pool.begin().await?;
            lock(&mut tx, termination.account_id)
                .await?
                .ok_or(Error::UnknownState)?;
            let decision: String = sqlx::query_scalar("UPDATE plat3_closure_work SET next_resolution_attempt=clock_timestamp() WHERE termination_id=$1 RETURNING resolution").bind(termination.id).fetch_one(&mut *tx).await?;
            match self.enqueue(&mut tx, &termination, Some(&decision)).await {
                Ok(()) => tx.commit().await?,
                Err(Error::UnknownState) => tx.commit().await?,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
    async fn resnapshot_requirement(
        &self,
        pool: &PgPool,
        account: AccountId,
        operation: Option<Uuid>,
    ) -> Result<Option<(i64, bool)>> {
        let mut tx = pool.begin().await?;
        let candidate: Option<(String, Option<Vec<u8>>)> = sqlx::query_as(
            "SELECT r.recovery_generation,s.snapshot
             FROM account_terminations t
             JOIN plat3_closure_work w ON w.termination_id=t.id AND w.account_id=t.account_id
             JOIN plat3_closure_receipts r ON r.operation_id=w.close_operation_id
             LEFT JOIN plat3_closure_snapshots s ON s.account_id=w.account_id
               AND convert_from(s.snapshot,'UTF8')::jsonb #>> '{closures,0,operation_id}'=r.operation_id::text
             WHERE t.account_id=$1 AND t.cancelled_at IS NULL AND t.finalized_at IS NULL
               AND w.resolution IS NULL AND ($2::uuid IS NULL OR r.operation_id=$2)
               AND convert_from(r.receipt,'UTF8')::jsonb->>'outcome'='COMMITTED'",
        )
        .bind(account)
        .bind(operation)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((generation, raw)) = candidate else {
            return Ok(None);
        };
        let current = match self.recovery(&mut tx).await {
            Ok(current) => current,
            Err(Error::UnknownState) => return Ok(None),
            Err(error) => return Err(error),
        };
        let historical = wire::number(&generation, true)? < current;
        let floor = match self
            .historical_proof_floor(&mut tx, current, historical)
            .await
        {
            Ok(floor) => floor,
            Err(Error::UnknownState) => return Ok(None),
            Err(error) => return Err(error),
        };
        // Inspect persisted evidence. A different observation time on an
        // equal-revision retry is deliberately ignored at ingestion.
        floor
            .map(|floor| {
                let too_early = if let Some(raw) = raw {
                    wire::time(&Projection::parse(&raw)?.source_observed_at)? < floor
                } else {
                    false
                };
                Ok((floor, too_early))
            })
            .transpose()
    }
    async fn historical_proof_floor(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        current: u64,
        historical_close: bool,
    ) -> Result<Option<i64>> {
        if !historical_close {
            return Ok(None);
        }
        // The recovery fence is already held. Epochs order each feed, but
        // neither feed carries the recovery generation. Require observations
        // after the acknowledgement, allowing up to five seconds of source
        // clock uncertainty and rounding to whole wire seconds.
        let floor = sqlx::query_scalar(
            "SELECT floor(extract(epoch FROM acknowledged_at))::bigint + 6
             FROM character_restore_notices
             WHERE new_recovery_generation=$1 AND acknowledged_at IS NOT NULL",
        )
        .bind(format!("{current:020}"))
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Error::UnknownState)?;
        Ok(Some(floor))
    }

    async fn proof(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        termination: &Termination,
    ) -> Result<()> {
        self.settings.ready()?;
        if self.final_disposition == FinalDisposition::Hold {
            return Err(Error::UnknownState);
        }
        let current = self.recovery(tx).await?;
        let (generation,operation):(i64,Uuid)=sqlx::query_as("SELECT w.generation,w.close_operation_id FROM plat3_closure_work w JOIN plat3_closure_lifecycle l ON l.account_id=w.account_id AND l.generation=w.generation WHERE w.termination_id=$1 AND w.account_id=$2 AND w.resolution IS NULL AND NOT w.invalid AND w.close_operation_id IS NOT NULL FOR UPDATE OF w,l")
            .bind(termination.id).bind(termination.account_id).fetch_optional(&mut **tx).await?.ok_or(Error::UnknownState)?;
        let (intent_raw,receipt_raw,signature,hash):(Vec<u8>,Vec<u8>,Vec<u8>,Vec<u8>)=sqlx::query_as("SELECT c.intent,r.receipt,r.signature,r.receipt_sha256 FROM plat3_closure_commands c JOIN plat3_closure_receipts r USING(operation_id) WHERE c.operation_id=$1")
            .bind(operation).fetch_optional(&mut **tx).await?.ok_or(Error::UnknownState)?;
        if publication_digest(&receipt_raw) != signature.as_slice() {
            return Err(Error::UnknownState);
        }
        let intent = Intent::parse(&intent_raw)?;
        let receipt = Receipt::parse(&receipt_raw)?;
        let decided_generation = wire::number(&receipt.recovery_generation, true)?;
        let historical = decided_generation < current;
        receipt.bind(&intent, decided_generation.min(current))?;
        if receipt.source_authority != self.authority
            || receipt.outcome != "COMMITTED"
            || digest(&receipt_raw) != hash
        {
            return Err(Error::UnknownState);
        }
        if intent.command != "CloseAccount"
            || intent.operation_id != operation.to_string()
            || intent.account_id != termination.account_id.to_string()
            || intent.termination_id != termination.id.to_string()
            || intent.scheduled_for != termination.scheduled_for.unix_timestamp().to_string()
            || intent.lifecycle_generation != generation.to_string()
        {
            return Err(Error::UnknownState);
        }
        let result = receipt.result_data.as_ref().ok_or(Error::UnknownState)?;
        let proof_floor = self.historical_proof_floor(tx, current, historical).await?;
        let (wm, now) = self.fresh_watermark(tx).await?;
        let (raw,signature,invalid):(Vec<u8>,Vec<u8>,bool)=sqlx::query_as("SELECT snapshot,signature,invalid FROM plat3_closure_snapshots WHERE account_id=$1 FOR UPDATE").bind(termination.account_id).fetch_optional(&mut **tx).await?.ok_or(Error::UnknownState)?;
        if publication_digest(&raw) != signature.as_slice() {
            return Err(Error::UnknownState);
        }
        let projection = Projection::parse(&raw)?;
        if invalid {
            return Err(Error::UnknownState);
        }
        reconcile::require_matching_projection(
            &projection,
            &wm,
            &receipt,
            result,
            &hash,
            proof_floor,
        )?;
        self.require_detached_portfolio(
            tx,
            termination.account_id,
            &receipt,
            result,
            now,
            proof_floor,
        )
        .await
    }

    async fn require_detached_portfolio(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: AccountId,
        receipt: &Receipt,
        result: &wire::ClosureResult,
        now: u64,
        proof_floor: Option<i64>,
    ) -> Result<()> {
        if self.portfolio_authority.is_empty() {
            return Err(Error::UnknownState);
        }
        // LCFA is independently authenticated by its owning adapter. Lock both feed
        // and complete snapshot so a withdrawal cannot race the final commit.
        sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR UPDATE")
            .execute(&mut **tx)
            .await?;
        sqlx::query(
            "SELECT account_id FROM account_character_snapshots WHERE account_id=$1 FOR UPDATE",
        )
        .bind(account)
        .execute(&mut **tx)
        .await?;
        // For an older receipt, the current LCFA epoch must supersede the cut
        // in the receipt. A refreshed watermark alone cannot renew that cut.
        let valid: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM account_character_feed f
                JOIN account_character_snapshots s ON s.account_id=$1
                WHERE f.id=1 AND f.highest_epoch=f.watermark_epoch
                    AND s.projection_epoch=f.highest_epoch
                    AND CASE WHEN $8::bigint IS NOT NULL THEN
                             f.highest_epoch::numeric > $2::text::numeric AND s.source_observed_at >= $8
                             ELSE f.highest_epoch=$2 AND s.projection_revision=$3 END
                    AND f.source_authority=$4 AND s.source_authority=$4 AND NOT s.invalid
                    AND f.complete_through >= s.source_observed_at AND f.complete_through >= $5
                    AND f.complete_through <= $6+1 AND f.observed_at <= $6+1
                    AND f.observed_at >= f.complete_through AND $6+1-f.complete_through <= $7
             ) AND NOT EXISTS(SELECT 1 FROM account_characters WHERE account_id=$1)",
        )
        .bind(account)
        .bind(&result.projection_epoch)
        .bind(&result.projection_revision)
        .bind(&self.portfolio_authority)
        .bind(wire::time(&receipt.decided_at)?)
        .bind(i64::try_from(now).map_err(|_| Error::UnknownState)?)
        .bind(i64::try_from(self.limits.stale_seconds).map_err(|_| Error::InvalidInput)?)
        .bind(proof_floor)
        .fetch_one(&mut **tx)
        .await?;
        if !valid {
            return Err(Error::UnknownState);
        }
        // The feed lock serializes all LCFA ingests in the owning adapter.
        Ok(())
    }
}
impl Boundary for GameBoundary {
    fn reconcile<'a>(&'a self, pool: &'a PgPool, limit: i64) -> BoundaryFuture<'a> {
        Box::pin(async move { self.reconcile_resolutions(pool, limit).await })
    }
    fn authorize<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
        proof: &'a ActorProof,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            self.settings.ready()?;
            self.local.authorize(tx, account, proof).await
        })
    }
    fn check_blockers<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            self.settings.ready()?;
            self.local.check_blockers(tx, account).await
        })
    }
    fn requested<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        termination: &'a Termination,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            self.settings.ready()?;
            // The caller holds the account lock, as do cancellation and receipt
            // ingestion. Preserve CANCEL's generation while restoration is still
            // in flight: no receipt yet, or only a rejection that reconciliation
            // re-issues. A committed or terminally rejected restoration, or an
            // invalid row, no longer holds the generation.
            let restoration_pending: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1 FROM plat3_closure_work w
                    WHERE w.account_id=$1 AND w.resolution='CANCEL'
                      AND w.close_operation_id IS NOT NULL
                      AND NOT w.invalid
                      AND NOT EXISTS(
                        SELECT 1 FROM plat3_closure_commands c
                        JOIN plat3_closure_receipts r USING(operation_id)
                        WHERE c.termination_id=w.termination_id
                          AND c.command='ResolveAccountClosure'
                          AND (convert_from(r.receipt,'UTF8')::jsonb->>'outcome'<>'REJECTED'
                            OR convert_from(r.receipt,'UTF8')::jsonb->>'result_code' NOT IN
                              ('CHAR_CMD_INTENT_EXPIRED','CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION'))
                      )
                )",
            )
            .bind(termination.account_id)
            .fetch_one(&mut **tx)
            .await?;
            if restoration_pending {
                return Err(Error::UnknownState);
            }
            let generation:i64=sqlx::query_scalar("INSERT INTO plat3_closure_lifecycle(account_id,generation) VALUES($1,1) ON CONFLICT(account_id) DO UPDATE SET generation=plat3_closure_lifecycle.generation+1 RETURNING generation").bind(termination.account_id).fetch_one(&mut **tx).await?;
            sqlx::query("INSERT INTO plat3_closure_work(termination_id,account_id,generation) VALUES($1,$2,$3)").bind(termination.id).bind(termination.account_id).bind(generation).execute(&mut **tx).await?;
            Ok(())
        })
    }
    fn prepare<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        termination: &'a Termination,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move { self.enqueue(tx, termination, None).await })
    }
    fn cancelled<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        termination: &'a Termination,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move { self.enqueue(tx, termination, Some("CANCEL")).await })
    }
    fn revoke<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
        finalizing: bool,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            self.settings.ready()?;
            if finalizing {
                let termination = pending(tx, account).await?.ok_or(Error::NoPending)?;
                self.proof(tx, &termination).await?;
                self.enqueue(tx, &termination, Some("FINALIZE")).await?;
                crate::recovery_key::revoke_authorizations(tx, account).await?;
                for statement in [
                    "DELETE FROM account_passkeys WHERE account_id=$1",
                    "DELETE FROM passkey_ceremonies WHERE account_id=$1",
                    "DELETE FROM account_mfa_totp WHERE account_id=$1",
                    "DELETE FROM account_recovery_codes WHERE account_id=$1",
                    "DELETE FROM account_email_tokens WHERE account_id=$1",
                    "UPDATE account_password_resets SET used_at=coalesce(used_at,now()),updated_at=now() WHERE account_id=$1",
                    "UPDATE account_recovery_keys SET revoked_at=coalesce(revoked_at,now()),updated_at=now() WHERE account_id=$1",
                    "DELETE FROM web_known_devices WHERE account_id=$1",
                ] {
                    sqlx::query(statement)
                        .bind(account)
                        .execute(&mut **tx)
                        .await?;
                }
            }
            // Reuse all credential-family revocation, never the old finalization refusal.
            self.local.revoke(tx, account, false).await
        })
    }
}
// The existing signature columns are 64 bytes. They retain a checksum of the
// authenticated publication for integrity checks when finalizing.
fn publication_digest(raw: &[u8]) -> Vec<u8> {
    Sha512::digest(raw).to_vec()
}

fn digest(raw: &[u8]) -> Vec<u8> {
    Sha256::digest(raw).to_vec()
}
async fn now(tx: &mut Transaction<'_, Postgres>) -> Result<u64> {
    let now: i64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
        .fetch_one(&mut **tx)
        .await?;
    u64::try_from(now).map_err(|_| Error::UnknownState)
}
async fn advance(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
    generation: i64,
) -> Result<()> {
    let next = generation.checked_add(1).ok_or(Error::UnknownState)?;
    if sqlx::query(
        "UPDATE plat3_closure_lifecycle SET generation=$3 WHERE account_id=$1 AND generation=$2",
    )
    .bind(account)
    .bind(generation)
    .bind(next)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        != 1
    {
        return Err(Error::UnknownState);
    }
    Ok(())
}

/// Only finite local audit copies expire. Immutable authoritative receipts and
/// non-reuse/generation evidence remain available for replay and proof requery.
#[derive(Debug)]
pub struct AuditRetention(pub PgPool);
impl oteryn_db::outbox::Cleanup for AuditRetention {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async {
            sqlx::query(
                "WITH expired AS MATERIALIZED (
                    SELECT a.operation_id FROM plat3_closure_audit_outbox a
                    JOIN plat3_closure_receipts r USING (operation_id)
                    WHERE a.expires_at <= now() OR
                        to_timestamp((convert_from(r.receipt,'UTF8')::jsonb->>'decided_at')::double precision)
                            <= now() - interval '90 days'
                    ORDER BY a.operation_id LIMIT 100 FOR UPDATE OF a SKIP LOCKED
                )
                DELETE FROM plat3_closure_audit_outbox a USING expired
                WHERE a.operation_id = expired.operation_id",
            )
                .execute(&self.0).await.map(|_|()).map_err(|_|"account closure audit retention failed".into())
        })
    }
}

#[cfg(test)]
mod tests;
