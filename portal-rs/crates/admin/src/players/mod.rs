//! Staff player tools. Identity/security adapters must use authoritative public APIs.
//! Missing adapters refuse rather than reporting a partial logout or MFA reset.
use crate::{
    audit::{self, AuditContext, Entry},
    rbac::{AccountStateReader, Authorizer, CheckContext, Permission},
    staff_quotas,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::future::Future;
use uuid::Uuid;

mod comment;
mod edit;
mod edits;
pub mod http;
mod projection;
mod search;

pub use search::{MatchMode, SearchField, SearchQuery};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("access denied")]
    Denied,
    #[error("conflict with current state")]
    Conflict,
    #[error("too many search results")]
    TooManyResults,
    #[error("request budget exhausted")]
    RateLimited,
    #[error("invalid input")]
    BadInput,
    #[error("not found")]
    NotFound,
    #[error("verification delivery unavailable")]
    VerificationDeliveryUnavailable,
    #[error("dependency unavailable")]
    Unavailable,
    #[error("storage unavailable")]
    Storage(#[from] sqlx::Error),
    #[error("authorization unavailable")]
    Authorization(#[from] crate::rbac::Error),
}
#[derive(Debug, Clone, Default)]
pub struct Flags {
    pub players: bool,
    pub characters: bool,
    /// Qualified availability of the Game revocation export.
    pub game_revocation_export: bool,
    /// Enable staff tools for retained coin purchase holds and debt.
    pub coin_holds: bool,
}
/// No credentials, email, network address, device fingerprint or session token.
#[derive(Debug, Clone)]
pub struct Account {
    pub id: Uuid,
    pub status: String,
    pub locale: String,
    pub email_verified: bool,
}
#[derive(Debug, Clone)]
pub struct Session {
    pub kind: String,
    pub expires_at: String,
}
#[derive(Debug, Clone)]
pub struct Character {
    pub id: Uuid,
    pub name: String,
    pub world: Uuid,
}
/// Implementations must reject unknown/ambiguous state. Search is bounded to 50 rows.
/// All security changes, revocation fences, events and outbox writes must use `connection`.
/// `revoke_all` covers web, OAuth families, device sessions and pending game authorizations.
/// `reset_mfa` clears TOTP/recovery state AND performs the same complete revocation.
/// `verified` checks current, unconsumed support evidence for this exact target; never
/// accept a browser checkbox or free-text reason as proof. It must remain valid until
/// reset commits, and reset must consume it in that same transaction.
pub trait Accounts: Clone + Send + Sync + 'static {
    fn search(
        &self,
        query: SearchQuery<'_>,
    ) -> impl Future<Output = Result<Vec<Account>, Error>> + Send;
    fn account(&self, id: Uuid) -> impl Future<Output = Result<Option<Account>, Error>> + Send;
    fn sessions(&self, id: Uuid) -> impl Future<Output = Result<Vec<Session>, Error>> + Send;
    fn characters(&self, id: Uuid) -> impl Future<Output = Result<Vec<Character>, Error>> + Send;
    fn verified(
        &self,
        connection: &mut PgConnection,
        id: Uuid,
        evidence: Uuid,
    ) -> impl Future<Output = Result<bool, Error>> + Send;
    fn revoke_all(
        &self,
        connection: &mut PgConnection,
        id: Uuid,
    ) -> impl Future<Output = Result<(), Error>> + Send;
    fn reset_mfa(
        &self,
        connection: &mut PgConnection,
        id: Uuid,
        evidence: Uuid,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}
/// Authoritative identity lookup and transactional staff security operations.
#[derive(Debug, Clone)]
pub struct IdentityAccounts {
    pub accounts: oteryn_identity::accounts::Accounts,
    pub projection: Option<oteryn_characters::lcfa::Projection>,
}
impl IdentityAccounts {
    fn safe(account: oteryn_identity::accounts::Account) -> Result<Account, Error> {
        if !matches!(
            account.status.as_str(),
            "pending_verification" | "active" | "suspended" | "closed"
        ) || !matches!(account.locale.as_str(), "pl" | "en")
        {
            return Err(Error::Denied);
        }
        Ok(Account {
            id: account.id,
            status: account.status,
            locale: account.locale,
            email_verified: account.email_verified_at.is_some(),
        })
    }
}
impl Accounts for IdentityAccounts {
    async fn search(&self, query: SearchQuery<'_>) -> Result<Vec<Account>, Error> {
        self.search_target(query).await
    }
    async fn account(&self, id: Uuid) -> Result<Option<Account>, Error> {
        self.accounts
            .find_by_id(id)
            .await?
            .map(Self::safe)
            .transpose()
    }
    async fn sessions(&self, id: Uuid) -> Result<Vec<Session>, Error> {
        Ok(
            oteryn_identity::sessions::staff_sessions(&self.accounts.pool, id)
                .await?
                .into_iter()
                .map(|(kind, expires_at)| Session { kind, expires_at })
                .collect(),
        )
    }
    async fn characters(&self, id: Uuid) -> Result<Vec<Character>, Error> {
        projection::characters(self.projection.as_ref().ok_or(Error::Unavailable)?, id).await
    }
    async fn verified(
        &self,
        connection: &mut PgConnection,
        id: Uuid,
        evidence: Uuid,
    ) -> Result<bool, Error> {
        Ok(oteryn_identity::mfa::staff_reset_verified(connection, id, evidence).await?)
    }
    async fn revoke_all(&self, connection: &mut PgConnection, id: Uuid) -> Result<(), Error> {
        Ok(oteryn_identity::sessions::staff_revoke_all(connection, id).await?)
    }
    async fn reset_mfa(
        &self,
        connection: &mut PgConnection,
        id: Uuid,
        evidence: Uuid,
    ) -> Result<(), Error> {
        if !oteryn_identity::mfa::staff_reset(connection, id, evidence).await? {
            return Err(Error::Denied);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct Players<A, I> {
    pool: PgPool,
    flags: Flags,
    auth: Authorizer<A>,
    accounts: I,
    edits: edits::Settings,
}
impl<A: AccountStateReader, I: Accounts> Players<A, I> {
    pub fn new(pool: PgPool, flags: Flags, staff: A, accounts: I) -> Self {
        Self {
            auth: Authorizer::new(pool.clone(), staff),
            pool,
            flags,
            accounts,
            edits: edits::Settings::default(),
        }
    }
    async fn check(&self, context: CheckContext, permission: Permission) -> Result<(), Error> {
        if !self.flags.players {
            return Err(Error::NotFound);
        }
        // Even a caller outside HTTP may not relax the staff MFA requirement.
        if !context.require_staff_mfa || !context.mfa_verified {
            return Err(Error::Denied);
        }
        self.auth.check(context, Permission::Access).await?;
        self.auth.check(context, permission).await?;
        Ok(())
    }
    async fn check_in(
        &self,
        connection: &mut sqlx::PgConnection,
        context: CheckContext,
        permission: Permission,
    ) -> Result<(), Error> {
        if !self.flags.players {
            return Err(Error::NotFound);
        }
        if !context.require_staff_mfa || !context.mfa_verified {
            return Err(Error::Denied);
        }
        self.auth
            .check_in(connection, context, Permission::Access)
            .await?;
        self.auth.check_in(connection, context, permission).await?;
        Ok(())
    }
    async fn target(&self, id: Uuid) -> Result<Account, Error> {
        valid_id(id)?;
        self.accounts.account(id).await?.ok_or(Error::NotFound)
    }
    async fn record(&self, context: CheckContext, action: &str, target: Uuid) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        append(&mut tx, context, action, target, json!({})).await?;
        tx.commit().await?;
        Ok(())
    }
    async fn admit(
        &self,
        actor: Uuid,
        (route, limit): staff_quotas::RollingQuota,
    ) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        let denied_window =
            oteryn_db::ingest_budget::admit_in(&mut tx, actor.as_bytes(), route, limit).await?;
        if let Some(window_start) = denied_window {
            // Repeated denials with the same oldest live admission share one inventory row.
            sqlx::query(
                "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count,limit_threshold,denied)
                 VALUES($1,sha256(uuid_send($2)),to_timestamp($3),$4::bigint+1,$4,true)
                 ON CONFLICT (limiter_name,key_hash,window_start) DO NOTHING",
            )
            .bind(route)
            .bind(actor)
            .bind(window_start)
            .bind(i64::from(limit))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        if denied_window.is_some() {
            return Err(Error::RateLimited);
        }
        Ok(())
    }
    pub async fn search(
        &self,
        context: CheckContext,
        query: &str,
        field: SearchField,
        mode: MatchMode,
    ) -> Result<Vec<Account>, Error> {
        self.check(context, Permission::ManageSupportTickets)
            .await?;
        let query = SearchQuery::parse(query, field, mode)?;
        if matches!(query, SearchQuery::Character(..)) && !self.flags.characters {
            return Err(Error::NotFound);
        }
        self.admit(context.account, staff_quotas::PLAYER_SEARCH)
            .await?;
        let results = self.accounts.search(query).await?;
        if results.len() > search::LIMIT {
            return Err(Error::TooManyResults);
        }
        // Search terms can be email addresses, so they never enter the audit log.
        self.record(context, "players.search", context.account)
            .await?;
        Ok(results)
    }
    pub async fn account(&self, context: CheckContext, id: Uuid) -> Result<Account, Error> {
        self.check(context, Permission::ManageSupportTickets)
            .await?;
        let account = self.target(id).await?;
        self.record(context, "players.account.view", id).await?;
        Ok(account)
    }
    pub async fn game_revocations(
        &self,
        context: CheckContext,
        id: Uuid,
    ) -> Result<Vec<oteryn_identity::security_revocations::RecentRevocation>, Error> {
        self.check(context, Permission::ManageSupportTickets)
            .await?;
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        let records =
            oteryn_identity::security_revocations::recent_for_account(&mut tx, id).await?;
        tx.commit().await?;
        Ok(records)
    }

    async fn check_kick(&self, context: CheckContext, id: Uuid) -> Result<(), Error> {
        self.check(context, Permission::KickAccountSessions).await?;
        if !self.flags.game_revocation_export {
            return Err(Error::Unavailable);
        }
        if id.get_variant() != uuid::Variant::RFC4122 || id.get_version_num() != 7 {
            return Err(Error::BadInput);
        }
        Ok(())
    }

    async fn can_kick(&self, context: CheckContext, id: Uuid) -> Result<bool, Error> {
        match self.check_kick(context, id).await {
            Ok(()) => Ok(true),
            Err(
                Error::Unavailable
                | Error::BadInput
                | Error::Authorization(crate::rbac::Error::Denied),
            ) => Ok(false),
            Err(error) => Err(error),
        }
    }
    /// The kick view for staff who may only kick: it proves the target exists
    /// and discloses nothing else about the account or its tickets.
    pub async fn kick_view(&self, context: CheckContext, id: Uuid) -> Result<(), Error> {
        self.check_kick(context, id).await?;
        self.target(id).await?;
        self.record(context, "players.kick.view", id).await
    }
    pub async fn sessions(&self, context: CheckContext, id: Uuid) -> Result<Vec<Session>, Error> {
        self.check(context, Permission::ManageSupportTickets)
            .await?;
        self.target(id).await?;
        let sessions = self.accounts.sessions(id).await?;
        if sessions.len() > 100 {
            return Err(Error::Unavailable);
        }
        self.record(context, "players.sessions.view", id).await?;
        Ok(sessions)
    }
    pub async fn characters(
        &self,
        context: CheckContext,
        id: Uuid,
    ) -> Result<Vec<Character>, Error> {
        self.check(context, Permission::ManageSupportTickets)
            .await?;
        if !self.flags.characters {
            return Err(Error::NotFound);
        }
        self.target(id).await?;
        let characters = self.accounts.characters(id).await?;
        if characters.len() > 256 {
            return Err(Error::Unavailable);
        }
        self.record(context, "players.characters.view", id).await?;
        Ok(characters)
    }
    pub async fn notes(&self, context: CheckContext, id: Uuid) -> Result<Vec<String>, Error> {
        self.check(context, Permission::ManageSupportTickets)
            .await?;
        self.target(id).await?;
        let notes = sqlx::query_scalar("SELECT body FROM player_notes WHERE account_id=$1 ORDER BY created_at DESC,id DESC LIMIT 50").bind(id).fetch_all(&self.pool).await?;
        self.record(context, "players.notes.view", id).await?;
        Ok(notes)
    }
    pub async fn note(&self, context: CheckContext, id: Uuid, body: &str) -> Result<(), Error> {
        self.check(context, Permission::ManageSupportTickets)
            .await?;
        self.target(id).await?;
        let body = oteryn_web::normalize_textarea(body);
        valid_text(&body, 4000)?;
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        crate::rbac::authorize_mutation(
            &mut tx,
            &[context.account, id],
            &self.auth,
            context,
            &[Permission::Access, Permission::ManageSupportTickets],
        )
        .await?;
        self.check_in(&mut tx, context, Permission::ManageSupportTickets)
            .await?;
        let note: Uuid = sqlx::query_scalar(
            "INSERT INTO player_notes(account_id,author,body) VALUES($1,$2,$3) RETURNING id",
        )
        .bind(id)
        .bind(context.account)
        .bind(body.trim())
        .fetch_one(&mut *tx)
        .await?;
        append(
            &mut tx,
            context,
            "players.note.added",
            id,
            json!({"note":note}),
        )
        .await?;
        self.check_in(&mut tx, context, Permission::ManageSupportTickets)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn logout_all(
        &self,
        context: CheckContext,
        id: Uuid,
        reason: &str,
    ) -> Result<(), Error> {
        self.check(context, Permission::ManageSupportTickets)
            .await?;
        let reason = oteryn_web::normalize_textarea(reason);
        valid_text(&reason, 500)?;
        self.target(id).await?;
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        crate::rbac::authorize_mutation_with_resources(
            &mut tx,
            &[context.account, id],
            move |connection| Box::pin(async move {
                sqlx::query("SELECT id_hash FROM web_sessions WHERE account_id=$1 ORDER BY id_hash FOR UPDATE")
                    .bind(id).execute(connection).await?;
                Ok(())
            }),
            &self.auth,
            context,
            &[Permission::Access, Permission::ManageSupportTickets],
        )
        .await?;
        self.check_in(&mut tx, context, Permission::ManageSupportTickets)
            .await?;
        append(
            &mut tx,
            context,
            "players.logout_all",
            id,
            json!({"reason":reason.trim()}),
        )
        .await?;
        self.check_in(&mut tx, context, Permission::ManageSupportTickets)
            .await?;
        let expiry = if id == context.account {
            Some(crate::rbac::SessionExpiry::capture(&mut tx, context).await?)
        } else {
            None
        };
        self.accounts.revoke_all(&mut tx, id).await?;
        if let Some(expiry) = expiry {
            expiry.check(&mut tx).await?;
        } else {
            self.check_in(&mut tx, context, Permission::ManageSupportTickets)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
    /// Staff kick. Only the native security generation advances (published with
    /// cause 4 on the security revocation stream; device sessions are revoked by
    /// the existing trigger). No status, sanction or credential changes. The
    /// audit row (actor, target, time, reason) commits in the same transaction.
    pub async fn kick(
        &self,
        context: CheckContext,
        id: Uuid,
        request: Uuid,
        reason: &str,
    ) -> Result<i64, Error> {
        self.check_kick(context, id).await?;
        valid_id(request)?;
        let reason = oteryn_web::normalize_textarea(reason);
        valid_text(&reason, 500)?;
        if request.get_version_num() != 7 || request.get_variant() != uuid::Variant::RFC4122 {
            return Err(Error::BadInput);
        }
        let reason = reason.trim();
        let reason_digest = Sha256::digest(reason.as_bytes());
        self.target(id).await?;
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        crate::rbac::authorize_mutation(
            &mut tx,
            &[context.account, id],
            &self.auth,
            context,
            &[Permission::Access, Permission::KickAccountSessions],
        )
        .await?;
        self.check_in(&mut tx, context, Permission::KickAccountSessions)
            .await?;
        let previous: Option<(Uuid, Uuid, Vec<u8>, i64)> = sqlx::query_as(
            "SELECT actor_id,target_id,reason_digest,generation FROM staff_kick_requests WHERE request_id=$1",
        )
        .bind(request)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((actor, target, digest, generation)) = previous {
            if actor != context.account || target != id || digest.as_slice() != &reason_digest[..] {
                return Err(Error::Conflict);
            }
            tx.commit().await?;
            return Ok(generation);
        }
        // A self-kick intentionally advances the generation in the retained proof.
        let expiry = if id == context.account {
            Some(crate::rbac::SessionExpiry::capture(&mut tx, context).await?)
        } else {
            None
        };
        let generation = oteryn_identity::security_revocations::staff_kick(&mut tx, id)
            .await
            .map_err(|error| match error {
                oteryn_identity::security_revocations::Error::Storage(error) => {
                    Error::Storage(error)
                }
                oteryn_identity::security_revocations::Error::Invalid => Error::BadInput,
                oteryn_identity::security_revocations::Error::Encoding => Error::Unavailable,
            })?
            .ok_or(Error::NotFound)?;
        let recorded = sqlx::query(
            "INSERT INTO staff_kick_requests(request_id,actor_id,target_id,reason_digest,generation)
             VALUES ($1,$2,$3,$4,$5) ON CONFLICT (request_id) DO NOTHING",
        )
        .bind(request)
        .bind(context.account)
        .bind(id)
        .bind(&reason_digest[..])
        .bind(generation)
        .execute(&mut *tx)
        .await?;
        if recorded.rows_affected() != 1 {
            return Err(Error::Conflict);
        }
        append(
            &mut tx,
            context,
            "players.kick",
            id,
            json!({"reason":reason,"native_security_generation":generation}),
        )
        .await?;
        if let Some(expiry) = expiry {
            expiry.check(&mut tx).await?;
        } else {
            self.check_in(&mut tx, context, Permission::KickAccountSessions)
                .await?;
        }
        tx.commit().await?;
        Ok(generation)
    }
    /// The account's coin purchase hold, for staff who may release it.
    pub async fn coin_hold(
        &self,
        context: CheckContext,
        id: Uuid,
    ) -> Result<Option<oteryn_payments::coin_store::PurchaseHold>, Error> {
        self.check(context, Permission::ReleaseCoinPurchaseHold)
            .await?;
        if !self.flags.coin_holds {
            return Err(Error::NotFound);
        }
        self.target(id).await?;
        let mut connection = self.pool.acquire().await?;
        Ok(oteryn_payments::coin_store::purchase_hold(&mut connection, id).await?)
    }
    /// Coins the account still owes on held reversals, for the same staff.
    pub async fn coin_debt(&self, context: CheckContext, id: Uuid) -> Result<i64, Error> {
        self.check(context, Permission::ReleaseCoinPurchaseHold)
            .await?;
        if !self.flags.coin_holds {
            return Err(Error::NotFound);
        }
        self.target(id).await?;
        let mut connection = self.pool.acquire().await?;
        Ok(oteryn_payments::coin_store::outstanding_debt(&mut connection, id).await?)
    }
    /// Staff release of a coin purchase hold. The hold moves to its history
    /// table and the audit row (actor, target, reason, order) commits in the
    /// same transaction. The held reversal stays recorded: nothing is settled
    /// or credited. The immutable hold ID is the operation key: retries return
    /// the receipt, and an unknown/stale ID conflicts without touching another hold.
    pub async fn release_coin_hold(
        &self,
        context: CheckContext,
        id: Uuid,
        hold: Uuid,
        reason: &str,
    ) -> Result<Option<Uuid>, Error> {
        self.check(context, Permission::ReleaseCoinPurchaseHold)
            .await?;
        if !self.flags.coin_holds {
            return Err(Error::NotFound);
        }
        let reason = oteryn_web::normalize_textarea(reason);
        valid_text(&reason, 500)?;
        valid_id(hold)?;
        self.target(id).await?;
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        crate::rbac::authorize_mutation(
            &mut tx,
            &[context.account, id],
            &self.auth,
            context,
            &[Permission::Access, Permission::ReleaseCoinPurchaseHold],
        )
        .await?;
        self.check_in(&mut tx, context, Permission::ReleaseCoinPurchaseHold)
            .await?;
        let receipt: Option<Uuid> = sqlx::query_scalar(
            "SELECT order_id FROM coin_purchase_hold_releases WHERE account_id=$1 AND hold_id=$2",
        )
        .bind(id)
        .bind(hold)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(order) = receipt {
            self.check_in(&mut tx, context, Permission::ReleaseCoinPurchaseHold)
                .await?;
            tx.commit().await?;
            return Ok(Some(order));
        }
        let Some(hold) = oteryn_payments::coin_store::release_purchase_hold_in(
            &mut tx,
            id,
            context.account,
            hold,
            reason.trim(),
        )
        .await?
        else {
            return Err(Error::Conflict);
        };
        append(
            &mut tx,
            context,
            "players.coin_hold.released",
            id,
            json!({"reason":reason.trim(),"order_id":hold.order_id,"hold_reason":hold.reason,"debt_coins":hold.debt_coins}),
        )
        .await?;
        self.check_in(&mut tx, context, Permission::ReleaseCoinPurchaseHold)
            .await?;
        tx.commit().await?;
        Ok(Some(hold.order_id))
    }
    /// Record a staff attestation after support has verified the ticket owner's identity.
    /// The guarded staff workflow invokes this explicit, audited attestation.
    pub async fn attest_reset_evidence(
        &self,
        context: CheckContext,
        ticket: Uuid,
    ) -> Result<Uuid, Error> {
        self.attest_reset_evidence_impl(context, ticket, None).await
    }
    pub async fn attest_reset_evidence_for(
        &self,
        context: CheckContext,
        ticket: Uuid,
        target: Uuid,
    ) -> Result<Uuid, Error> {
        valid_id(target)?;
        self.attest_reset_evidence_impl(context, ticket, Some(target))
            .await
    }
    async fn attest_reset_evidence_impl(
        &self,
        context: CheckContext,
        ticket: Uuid,
        expected: Option<Uuid>,
    ) -> Result<Uuid, Error> {
        self.check(context, Permission::ManageSupportTickets)
            .await?;
        valid_id(ticket)?;
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        let target: Uuid =
            sqlx::query_scalar("SELECT account_id FROM tickets WHERE id=$1 AND category='account'")
                .bind(ticket)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Error::NotFound)?;
        crate::rbac::authorize_mutation_with_resources_domain(
            &mut tx,
            &[context.account, target],
            move |connection| {
                Box::pin(async move {
                    sqlx::query_scalar::<_, Uuid>(
                        "SELECT id FROM tickets WHERE id=$1 AND account_id=$2 AND category='account' FOR UPDATE",
                    )
                    .bind(ticket)
                    .bind(target)
                    .fetch_optional(connection)
                    .await?
                    .ok_or(Error::NotFound)?;
                    Ok::<(), Error>(())
                })
            },
            &self.auth,
            context,
            &[Permission::Access, Permission::ManageSupportTickets],
        )
        .await?;
        self.check_in(&mut tx, context, Permission::ManageSupportTickets)
            .await?;
        if target == context.account || expected.is_some_and(|id| id != target) {
            return Err(Error::Denied);
        }
        let evidence: Uuid = sqlx::query_scalar("INSERT INTO support_mfa_reset_evidence(ticket_id,account_id,verified_by) VALUES($1,$2,$3) RETURNING id").bind(ticket).bind(target).bind(context.account).fetch_one(&mut *tx).await?;
        append(
            &mut tx,
            context,
            "players.mfa_reset.identity_verified",
            target,
            json!({"ticket":ticket,"evidence":evidence}),
        )
        .await?;
        self.check_in(&mut tx, context, Permission::ManageSupportTickets)
            .await?;
        tx.commit().await?;
        Ok(evidence)
    }
    pub async fn request_reset(
        &self,
        context: CheckContext,
        id: Uuid,
        evidence: Uuid,
        reason: &str,
    ) -> Result<Uuid, Error> {
        self.check(context, Permission::ManageSupportTickets)
            .await?;
        valid_id(evidence)?;
        let reason = oteryn_web::normalize_textarea(reason);
        valid_text(&reason, 500)?;
        self.target(id).await?;
        if id == context.account {
            return Err(Error::Denied);
        }
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        crate::rbac::authorize_mutation_with_resources(
            &mut tx,
            &[context.account, id],
            move |connection| {
                Box::pin(async move {
                    sqlx::query("SELECT id FROM support_mfa_reset_evidence WHERE id=$1 FOR UPDATE")
                        .bind(evidence)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            },
            &self.auth,
            context,
            &[Permission::Access, Permission::ManageSupportTickets],
        )
        .await?;
        self.check_in(&mut tx, context, Permission::ManageSupportTickets)
            .await?;
        if !self.accounts.verified(&mut tx, id, evidence).await? {
            return Err(Error::Denied);
        }
        self.check_in(&mut tx, context, Permission::ManageSupportTickets)
            .await?;
        let request: Uuid = sqlx::query_scalar("INSERT INTO player_mfa_reset_requests(account_id,requested_by,evidence,reason) VALUES($1,$2,$3,$4) RETURNING id").bind(id).bind(context.account).bind(evidence).bind(reason.trim()).fetch_one(&mut *tx).await?;
        append(
            &mut tx,
            context,
            "players.mfa_reset.requested",
            id,
            json!({"request":request,"evidence":evidence,"reason":reason.trim()}),
        )
        .await?;
        self.check_in(&mut tx, context, Permission::ManageSupportTickets)
            .await?;
        tx.commit().await?;
        Ok(request)
    }
    pub async fn approve_reset(
        &self,
        context: CheckContext,
        id: Uuid,
        request: Uuid,
    ) -> Result<(), Error> {
        self.check(context, Permission::ManageRoles).await?;
        valid_id(request)?;
        self.target(id).await?;
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        let requester: Uuid = sqlx::query_scalar(
            "SELECT requested_by FROM player_mfa_reset_requests WHERE id=$1 AND account_id=$2",
        )
        .bind(request)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Denied)?;
        crate::rbac::authorize_mutation_with_resources(
            &mut tx,
            &[context.account, id, requester],
            move |connection| Box::pin(async move {
                    sqlx::query("SELECT e.id FROM support_mfa_reset_evidence e JOIN player_mfa_reset_requests r ON r.evidence=e.id WHERE r.id=$1 FOR UPDATE OF e").bind(request).execute(&mut *connection).await?;
                sqlx::query("SELECT id_hash FROM web_sessions WHERE account_id=$1 ORDER BY id_hash FOR UPDATE").bind(id).execute(connection).await?;
                Ok(())
            }),
            &self.auth,
            context,
            &[Permission::Access, Permission::ManageRoles, Permission::ManageSupportTickets],
        )
        .await?;
        let row: Option<(Uuid,Uuid)> = sqlx::query_as("SELECT requested_by,evidence FROM player_mfa_reset_requests WHERE id=$1 AND account_id=$2 AND approved_by IS NULL AND expires_at>clock_timestamp() FOR UPDATE").bind(request).bind(id).fetch_optional(&mut *tx).await?;
        let (requester, evidence) = row.ok_or(Error::Denied)?;
        if context.account == requester || context.account == id {
            return Err(Error::Denied);
        }
        self.check_in(&mut tx, context, Permission::ManageRoles)
            .await?;
        for permission in [Permission::Access, Permission::ManageSupportTickets] {
            self.auth
                .check_subject_in(&mut tx, requester, permission)
                .await?;
        }
        if !self.accounts.verified(&mut tx, id, evidence).await? {
            return Err(Error::Denied);
        }
        self.check_in(&mut tx, context, Permission::ManageRoles)
            .await?;
        // Authorization and evidence checks can wait on other locks. Recheck the
        // live clock while holding the request lock immediately before mutation.
        let unexpired: bool = sqlx::query_scalar(
            "SELECT expires_at>clock_timestamp() FROM player_mfa_reset_requests WHERE id=$1",
        )
        .bind(request)
        .fetch_one(&mut *tx)
        .await?;
        if !unexpired {
            return Err(Error::Denied);
        }
        self.accounts.reset_mfa(&mut tx, id, evidence).await?;
        sqlx::query(
            "UPDATE player_mfa_reset_requests SET approved_by=$2,updated_at=now() WHERE id=$1",
        )
        .bind(request)
        .bind(context.account)
        .execute(&mut *tx)
        .await?;
        append(
            &mut tx,
            context,
            "players.mfa_reset.completed",
            id,
            json!({"request":request,"requested_by":requester}),
        )
        .await?;
        self.check_in(&mut tx, context, Permission::ManageRoles)
            .await?;
        // The reset adapter locked and consumed the authoritative evidence.
        // Consumption does not extend its deadline.
        let unexpired: bool = sqlx::query_scalar(
            "SELECT r.expires_at > clock_timestamp() AND NOT EXISTS (
                SELECT 1 FROM support_mfa_reset_evidence e
                WHERE e.id=r.evidence AND e.expires_at<=clock_timestamp()
             ) FROM player_mfa_reset_requests r WHERE r.id=$1",
        )
        .bind(request)
        .fetch_one(&mut *tx)
        .await?;
        if !unexpired {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(())
    }
}
fn valid_id(id: Uuid) -> Result<(), Error> {
    if id.is_nil() {
        Err(Error::BadInput)
    } else {
        Ok(())
    }
}
fn valid_text(text: &str, max: usize) -> Result<(), Error> {
    if text.trim().is_empty()
        || text.chars().count() > max
        || text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        Err(Error::BadInput)
    } else {
        Ok(())
    }
}
async fn append(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    context: CheckContext,
    action: &str,
    target: Uuid,
    after: serde_json::Value,
) -> Result<(), Error> {
    audit::append(
        tx,
        Entry {
            context: AuditContext {
                actor: Some(context.account),
                request_id: Uuid::now_v7(),
            },
            action,
            target: &target.to_string(),
            before: json!(null),
            after,
        },
    )
    .await?;
    Ok(())
}
#[cfg(test)]
mod tests;
