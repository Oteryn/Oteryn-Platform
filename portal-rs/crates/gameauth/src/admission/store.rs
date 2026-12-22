use super::{AdmissionRequest, Error, GrantSigner, Material, grant, protocol3, wire};
use sqlx::{PgConnection, PgPool, Row};
use std::{future::Future as StdFuture, pin::Pin};
use subtle::ConstantTimeEq;
use uuid::Uuid;

pub type Future<'a, T> = Pin<Box<dyn StdFuture<Output = Result<T, Error>> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountState {
    Active,
    Suspended,
    Unknown,
}
/// Implementations must lock authoritative account state until transaction commit.
/// Missing, deleted, disabled or ambiguous accounts must return Unknown or Suspended.
pub trait AccountStateLookup: Send + Sync + std::fmt::Debug {
    fn state<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        account: Uuid,
    ) -> Future<'a, AccountState>;
}
#[derive(Debug, Clone, Copy)]
pub struct AuthorizedAccount {
    pub id: Uuid,
    pub security_generation: u64,
}
/// Ticket redemption and grant preparation are explicit dependencies owned by
/// their respective tasks. Every mutation must use this transaction connection;
/// no network side effects or independent commits are permitted. Redemption must
/// lock and validate audience, expiry, single use and account security generation.
/// Issue must validate character ownership, fresh runtime and Registry revisions,
/// and obtain the deterministic signed grant from the signing authority.
pub trait AdmissionAuthority: Send + Sync + std::fmt::Debug {
    fn redeem<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        request: &'a AdmissionRequest,
    ) -> Future<'a, AuthorizedAccount>;
    /// Revalidate the stored grant's binding, signing-key availability and current
    /// Registry route revision. Retired keys or corrupted bindings must return
    /// ReconciliationRequired; a changed Registry route returns RouteUnavailable.
    fn validate_replay<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        request: &'a AdmissionRequest,
        stored_response: &'a [u8],
    ) -> Future<'a, ()>;
    fn issue<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        request: &'a AdmissionRequest,
        account: AuthorizedAccount,
    ) -> Future<'a, Material>;
}
/// Fail-closed authority and lookup for compositions without a configured issuer.
#[derive(Debug)]
pub struct Unavailable;
impl AccountStateLookup for Unavailable {
    fn state<'a>(&'a self, _: &'a mut PgConnection, _: Uuid) -> Future<'a, AccountState> {
        Box::pin(async { Ok(AccountState::Unknown) })
    }
}
impl AdmissionAuthority for Unavailable {
    fn redeem<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: &'a AdmissionRequest,
    ) -> Future<'a, AuthorizedAccount> {
        Box::pin(async { Err(Error::Unavailable) })
    }
    fn validate_replay<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: &'a AdmissionRequest,
        _: &'a [u8],
    ) -> Future<'a, ()> {
        Box::pin(async { Err(Error::ReconciliationRequired) })
    }
    fn issue<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: &'a AdmissionRequest,
        _: AuthorizedAccount,
    ) -> Future<'a, Material> {
        Box::pin(async { Err(Error::Unavailable) })
    }
}
/// One round trip for the transaction and its lock wait limit.
pub(super) const BEGIN: &str =
    "BEGIN ISOLATION LEVEL READ COMMITTED; SET LOCAL lock_timeout = '2s'";
pub(super) async fn lock(connection: &mut PgConnection, key: &[u8]) -> Result<(), Error> {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&key[..8]);
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(i64::from_be_bytes(bytes))
        .execute(connection)
        .await
        .map_err(|_| Error::Unavailable)?;
    Ok(())
}
pub(super) async fn now(connection: &mut PgConnection) -> Result<i64, Error> {
    sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint")
        .fetch_one(connection)
        .await
        .map_err(|_| Error::Unavailable)
}
/// A refusal and, for a protocol 3 channel refusal, its §19.2.5 candidates.
#[derive(Debug)]
pub(super) struct Refusal {
    pub error: Error,
    pub channels: Vec<wire::Channel>,
}
impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        Self {
            error,
            channels: Vec::new(),
        }
    }
}
#[cfg(test)]
pub(super) async fn admit(
    pool: &PgPool,
    request: &AdmissionRequest,
    accounts: &dyn AccountStateLookup,
    authority: &dyn AdmissionAuthority,
    signer: Option<&dyn GrantSigner>,
    protocol3: Option<&protocol3::Protocol3>,
) -> Result<Vec<u8>, Refusal> {
    finish_attempt(
        tokio::time::Instant::now() + std::time::Duration::from_secs(5),
        prepare_admission(pool, request, accounts, authority, signer, protocol3),
    )
    .await
}
pub(super) async fn prepare_admission(
    pool: &PgPool,
    request: &AdmissionRequest,
    accounts: &dyn AccountStateLookup,
    authority: &dyn AdmissionAuthority,
    signer: Option<&dyn GrantSigner>,
    protocol3: Option<&protocol3::Protocol3>,
) -> Result<PreparedAttempt, Refusal> {
    // Protocol 3 is decoded only while its switch is on (§19.1).
    let v3 = match (request.protocol, protocol3) {
        (2, _) => None,
        (3, Some(settings)) => Some(settings),
        _ => return Err(Error::UnsupportedVersion.into()),
    };
    // The route reads must see a publisher that committed while we waited
    // for the World fence, even if the connection has a different default.
    let mut tx = pool
        .begin_with(BEGIN)
        .await
        .map_err(|_| Error::Unavailable)?;
    // A transaction lock also covers the absent-row case across all processes.
    lock(&mut tx, request.attempt_ref.as_bytes()).await?;
    // Locate without a row lock; account/security writers always lock the account first.
    // One attempt_ref namespace with §19.4 recoveries: every writer of either
    // table holds the attempt lock, so no row can appear after this read.
    let (located, recovered): (Option<Uuid>, bool) = sqlx::query_as(
        "SELECT (SELECT account_id FROM native_admissions WHERE attempt_ref=$1), EXISTS(SELECT 1 FROM native_recoveries WHERE attempt_ref=$1)",
    )
    .bind(request.attempt_ref)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| Error::Unavailable)?;
    let account_lock = match located {
        Some(account) => accounts.state(&mut tx, account).await.map(Some),
        None => Ok(None),
    };
    let existing = if located.is_some() {
        sqlx::query("SELECT account_id, security_generation, ticket_hash, request_digest, response_body, expires_at_ms FROM native_admissions WHERE attempt_ref = $1 FOR UPDATE")
            .bind(request.attempt_ref).fetch_optional(&mut *tx).await.map_err(|_| Error::Unavailable)?
    } else {
        None
    };
    if let Some(row) = existing {
        let ticket: Vec<u8> = row
            .try_get("ticket_hash")
            .map_err(|_| Error::ReconciliationRequired)?;
        let digest: Vec<u8> = row
            .try_get("request_digest")
            .map_err(|_| Error::ReconciliationRequired)?;
        if !bool::from(ticket.ct_eq(request.ticket_hash()) & digest.ct_eq(request.digest())) {
            return Err(Error::AttemptConflict.into());
        }
        let body: Vec<u8> = row
            .try_get("response_body")
            .map_err(|_| Error::ReconciliationRequired)?;
        let expires = row
            .try_get("expires_at_ms")
            .map_err(|_| Error::ReconciliationRequired)?;
        let account: Uuid = row
            .try_get("account_id")
            .map_err(|_| Error::ReconciliationRequired)?;
        if Some(account) != located {
            return Err(Error::ReconciliationRequired.into());
        }
        if account_lock? != Some(AccountState::Active) {
            return Err(Error::SecurityDenied.into());
        }
        // A credential revocation can expire this attempt while it waits for the
        // account lock. Report that terminal state before checking a live grant.
        let valid_for_seconds = wire::replay_validity(expires, now(&mut tx).await?)?;
        let committed: Option<i64> = row
            .try_get("security_generation")
            .map_err(|_| Error::ReconciliationRequired)?;
        // The account state lookup already holds the account lock. Check the
        // generation before either re-signing the grant or replacing a handle.
        let current: Option<i64> =
            sqlx::query_scalar("SELECT native_security_generation FROM accounts WHERE id=$1")
                .bind(account)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|_| Error::Unavailable)?;
        if committed.is_none() || committed != current {
            return Err(Error::SecurityDenied.into());
        }
        let response = wire::replay(&body, valid_for_seconds)?;
        authority.validate_replay(&mut tx, request, &body).await?;
        // A signed grant is stored as its signing input only (contract §6.1);
        // Ed25519 is deterministic, so re-signing returns the same token.
        let input = wire::token(&body)?;
        if input.matches('.').count() != 1 {
            let response = finish_replay(&mut tx, v3, request, &body, response).await?;
            let response = final_validity(&mut tx, request, &response, expires).await?;
            return Ok(PreparedAttempt {
                commit: v3.map(|_| tx),
                response,
            });
        }
        let signer = signer.ok_or(Error::ReconciliationRequired)?;
        signer
            .prepare_on(&mut tx)
            .await
            .map_err(|_| Error::ReconciliationRequired)?;
        let at_ms = now(&mut tx).await?;
        let response = wire::replay(&body, wire::replay_validity(expires, at_ms)?)?;
        let at = at_ms / 1000;
        let token = signer
            .resign_async(
                &input,
                u64::try_from(expires / 1000).map_err(|_| Error::ReconciliationRequired)?,
                u64::try_from(at).map_err(|_| Error::ReconciliationRequired)?,
            )
            .await?;
        let response = wire::with_token(&response, &token)?;
        let response = finish_replay(&mut tx, v3, request, &body, response).await?;
        let response = final_validity(&mut tx, request, &response, expires).await?;
        return Ok(PreparedAttempt {
            commit: v3.map(|_| tx),
            response,
        });
    }
    if recovered {
        return Err(Error::AttemptConflict.into());
    }
    lock(&mut tx, request.ticket_hash()).await?;
    let consumed: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM native_admissions WHERE ticket_hash = $1)")
            .bind(request.ticket_hash())
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| Error::Unavailable)?;
    if consumed {
        return Err(Error::TicketRejected.into());
    }
    let account = authority.redeem(&mut tx, request).await?;
    let security_generation =
        i64::try_from(account.security_generation).map_err(|_| Error::SecurityDenied)?;
    if security_generation == 0 || wire::uuid(&account.id.to_string()).is_err() {
        return Err(Error::SecurityDenied.into());
    }
    lock(&mut tx, account.id.as_bytes()).await?;
    if accounts.state(&mut tx, account.id).await? != AccountState::Active {
        return Err(Error::SecurityDenied.into());
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM native_admissions WHERE account_id = $1 AND created_at >= clock_timestamp() - interval '60 seconds'")
        .bind(account.id).fetch_one(&mut *tx).await.map_err(|_| Error::Unavailable)?;
    if count >= 10 {
        return Err(Error::RateLimited.into());
    }
    let material = match authority.issue(&mut tx, request, account).await {
        Ok(material) => material,
        Err(Error::ChannelUnavailable) => {
            let channels = match v3 {
                Some(settings) => refusal_channels(&mut tx, settings, request, account.id).await?,
                None => Vec::new(),
            };
            // §19.2.5: a refusal lists at least one candidate; the transaction
            // rolls back, so the ticket stays unused.
            if channels.is_empty() {
                return Err(Error::RouteUnavailable.into());
            }
            return Err(Refusal {
                error: Error::ChannelUnavailable,
                channels,
            });
        }
        Err(error) => return Err(error.into()),
    };
    let body = material.encode(request, now(&mut tx).await?)?;
    // A §8.1 grant is stored as its signing input only (§6.1), and only when the
    // signer that re-signs a retry is composed; any other pairing fails closed.
    let input = material
        .token
        .rsplit_once('.')
        .map(|(input, _)| input)
        .filter(|input| input.matches('.').count() == 1 && grant::header_key_id(input).is_some());
    let stored = match (signer, input) {
        (Some(_), Some(input)) => wire::with_token(&body, input)?,
        (None, None) => body.clone(),
        _ => return Err(Error::Unavailable.into()),
    };
    // §19.3: every committed fresh attempt, under protocol 2 or 3 and whatever
    // the protocol 3 switch, advances the play generation and revokes older
    // handles (coordinator decision 2026-11-12).
    let play_generation = protocol3::advance(&mut tx, account.id).await?;
    let response = match protocol3 {
        None => body,
        Some(settings) => match v3 {
            None => body,
            Some(_) => {
                let recovery = protocol3::issue(
                    &mut tx,
                    settings.handles,
                    protocol3::Binding {
                        request,
                        account,
                        world: material.world_id,
                        channel: material.channel_id,
                        play_generation,
                    },
                )
                .await?;
                let channels = protocol3::channels(&mut tx, settings, material.world_id).await?;
                wire::success3(
                    &body,
                    request.channel_id.is_none(),
                    &channels,
                    recovery.as_ref(),
                )?
            }
        },
    };
    let asked = std::time::Instant::now();
    sqlx::query("INSERT INTO native_admissions (attempt_ref, ticket_hash, request_digest, account_id, response_body, expires_at_ms, security_generation) VALUES ($1,$2,$3,$4,$5,$6,$7)")
        .bind(request.attempt_ref).bind(request.ticket_hash()).bind(request.digest()).bind(account.id).bind(&stored).bind(material.expires_at_ms)
        .bind(security_generation)
        .execute(&mut *tx).await.map_err(|_| Error::Unavailable)?;
    oteryn_db::burst::INSERT.waited(asked.elapsed());
    let response = final_validity(&mut tx, request, &response, material.expires_at_ms).await?;
    Ok(PreparedAttempt {
        commit: Some(tx),
        response,
    })
}
/// A protocol 3 retry recomputes `channels` and replaces the attempt's handle
/// (§19.2.4, §19.3), committing the replacement; protocol 2 is unchanged.
async fn finish_replay(
    tx: &mut PgConnection,
    v3: Option<&protocol3::Protocol3>,
    request: &AdmissionRequest,
    stored: &[u8],
    response: Vec<u8>,
) -> Result<Vec<u8>, Error> {
    let Some(settings) = v3 else {
        return Ok(response);
    };
    let (world, channel, endpoint) = wire::scope(stored)?;
    let recovery = protocol3::replace(&mut *tx, settings.handles, request.attempt_ref).await?;
    let channels = protocol3::channels(&mut *tx, settings, world).await?;
    if channels.is_empty() {
        return Err(Error::RouteUnavailable);
    }
    super::grant::unshared(tx, world, channel, &endpoint).await?;
    let body = wire::success3(
        &response,
        request.channel_id.is_none(),
        &channels,
        recovery.as_ref(),
    )?;
    Ok(body)
}
pub(super) struct PreparedAttempt {
    pub commit: Option<sqlx::Transaction<'static, sqlx::Postgres>>,
    pub response: PreparedResponse,
}

/// The issuer deadline covers both phases. Once COMMIT is in flight the
/// database may have consumed the ticket even if its acknowledgement is late.
pub(super) async fn finish_attempt<E: From<Error>>(
    deadline: tokio::time::Instant,
    prepare: impl StdFuture<Output = Result<PreparedAttempt, E>>,
) -> Result<Vec<u8>, E> {
    let attempt = tokio::time::timeout_at(deadline, prepare)
        .await
        .map_err(|_| Error::Unavailable)??;
    if let Some(tx) = attempt.commit {
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::Unavailable.into());
        }
        let asked = std::time::Instant::now();
        tokio::time::timeout_at(deadline, tx.commit())
            .await
            .map_err(|_| Error::ReconciliationRequired)?
            .map_err(|_| Error::ReconciliationRequired)?;
        oteryn_db::burst::COMMIT.waited(asked.elapsed());
    }
    attempt.response.finish().map_err(Into::into)
}
/// §19.2.5 candidates of the Character's World, read in the refused transaction
/// after the authority's character checks passed.
async fn refusal_channels(
    tx: &mut PgConnection,
    settings: &protocol3::Protocol3,
    request: &AdmissionRequest,
    account: Uuid,
) -> Result<Vec<wire::Channel>, Error> {
    let world: Option<Uuid> = sqlx::query_scalar(
        "SELECT world_id FROM account_characters WHERE account_id=$1 AND character_id=$2",
    )
    .bind(account)
    .bind(request.character_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| Error::Unavailable)?;
    match world {
        Some(world) => protocol3::channels(tx, settings, world).await,
        None => Ok(Vec::new()),
    }
}
/// Charges every request, a repeated login included. To spare the repeat, the
/// charge would have to wait for a lookup or hold the shared row during one. A
/// later refund could not take back a refusal that the extra charge had caused.
pub(super) async fn budget(pool: &PgPool, limit: u32) -> Result<(), Error> {
    use sha2::Digest;
    let asked = std::time::Instant::now();
    let mut connection = pool.acquire().await.map_err(|_| Error::Unavailable)?;
    let pooled = asked.elapsed();
    let sent = std::time::Instant::now();
    // The row is locked before RETURNING runs, so its clock marks the end of the wait.
    let (count, locked, at): (i64, i64, i64) = sqlx::query_as("INSERT INTO native_admission_budgets (credential_hash, window_start, requests) VALUES ($1, clock_timestamp(), 1) ON CONFLICT (credential_hash) DO UPDATE SET requests = CASE WHEN native_admission_budgets.window_start <= clock_timestamp() - interval '60 seconds' THEN 1 ELSE native_admission_budgets.requests + 1 END, window_start = CASE WHEN native_admission_budgets.window_start <= clock_timestamp() - interval '60 seconds' THEN clock_timestamp() ELSE native_admission_budgets.window_start END RETURNING requests, floor(extract(epoch FROM clock_timestamp() - statement_timestamp()) * 1000000)::bigint, floor(extract(epoch FROM clock_timestamp()) * 1000000)::bigint")
        .bind(&sha2::Sha256::digest(b"native-admission-gateway")[..]).fetch_one(&mut *connection).await.map_err(|_| Error::Unavailable)?;
    let statement = sent.elapsed();
    drop(connection);
    oteryn_db::burst::BUDGET_POOL.waited(pooled);
    oteryn_db::burst::charge(count, at, locked, statement, pooled);
    if count > i64::from(limit) {
        Err(Error::RateLimited)
    } else {
        Ok(())
    }
}
/// The primary key is the only condition, so any request costs one index probe.
pub(super) const LIVE_REPEAT: &str = "SELECT ticket_hash, request_digest, expires_at_ms, floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint FROM native_admissions WHERE attempt_ref = $1";
/// Whether this exact request is a committed admission that can still be
/// replayed. It takes no lock and decides nothing else: the admission
/// transaction repeats these checks under its locks, with all others.
pub(super) async fn is_live_repeat(
    pool: &PgPool,
    request: &AdmissionRequest,
) -> Result<bool, Error> {
    let stored: Option<(Vec<u8>, Vec<u8>, i64, i64)> = sqlx::query_as(LIVE_REPEAT)
        .bind(request.attempt_ref)
        .fetch_optional(pool)
        .await
        .map_err(|_| Error::Unavailable)?;
    Ok(stored.is_some_and(|(ticket, digest, expires, now)| {
        bool::from(ticket.ct_eq(request.ticket_hash()) & digest.ct_eq(request.digest()))
            && wire::replay_validity(expires, now).is_ok()
    }))
}

async fn final_validity(
    db: &mut PgConnection,
    request: &AdmissionRequest,
    response: &[u8],
    expires: i64,
) -> Result<PreparedResponse, Error> {
    let (recovery_expires, device_expires) = if request.protocol == 3 {
        // The freshly minted or replaced handle and its family are already
        // locked. Its device idle lease can end before the handle's expiry.
        sqlx::query_as::<_, (i64, Option<i64>)>(
            "SELECT h.expires_at, LEAST(d.absolute_expires_at, d.idle_expires_at)
             FROM native_recovery_handles h LEFT JOIN device_sessions d ON d.id=h.device_family_id
             WHERE h.attempt_ref=$1 AND h.revoked_at IS NULL ORDER BY h.expires_at DESC LIMIT 1",
        )
        .bind(request.attempt_ref)
        .fetch_optional(&mut *db)
        .await
        .map_err(|_| Error::Unavailable)?
        .map_or((None, None), |(expires, device)| (Some(expires), device))
    } else {
        (None, None)
    };
    let at = now(db).await?;
    let mut prepared = PreparedResponse::new(response, expires, at, recovery_expires)?;
    if device_expires.is_some() {
        prepared.recovery_lease_expires = device_expires;
        prepared.finish()?;
    }
    Ok(prepared)
}
pub(super) struct PreparedResponse {
    response: Vec<u8>,
    expires: i64,
    at: i64,
    recovery_expires: Option<i64>,
    recovery_authority_expires: Option<i64>,
    /// The bound device family's lease; the handle is not advertised past it.
    recovery_lease_expires: Option<i64>,
    measured: std::time::Instant,
}
impl PreparedResponse {
    pub(super) fn new(
        response: &[u8],
        expires: i64,
        at: i64,
        recovery_expires: Option<i64>,
    ) -> Result<Self, Error> {
        let prepared = Self {
            response: response.to_vec(),
            expires,
            at,
            recovery_expires,
            recovery_authority_expires: None,
            recovery_lease_expires: None,
            measured: std::time::Instant::now(),
        };
        prepared.finish()?;
        Ok(prepared)
    }
    pub(super) fn with_recovery_authority(mut self, expires_at: i64) -> Result<Self, Error> {
        self.recovery_authority_expires = Some(expires_at);
        self.finish()?;
        Ok(self)
    }

    pub(super) fn finish(&self) -> Result<Vec<u8>, Error> {
        let elapsed =
            i64::try_from(self.measured.elapsed().as_millis()).map_err(|_| Error::Unavailable)?;
        let now = self.at.saturating_add(elapsed);
        if self
            .recovery_authority_expires
            .is_some_and(|expires| now.div_euclid(1000) >= expires)
        {
            // The recovery caller maps this rejection to HandleRejected.
            return Err(Error::TicketRejected);
        }
        // Recovery needs a live device lease, so advertise the earlier deadline;
        // an ended lease leaves no remaining time and omits the handle.
        let recovery_expires = self.recovery_expires.map(|handle| {
            self.recovery_lease_expires
                .map_or(handle, |lease| handle.min(lease))
        });
        wire::refresh_validity(&self.response, self.expires, now, recovery_expires)
    }
}
