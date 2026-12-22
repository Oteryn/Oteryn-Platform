//! Staff commerce orchestration. Domain effects and audit commit together.
//!
//! Sources: premium snapshot contract §2.5, Rust plan §5.4, Laravel
//! AdminPremiumTimeController, AdjustWalletBalance and ResolvePaymentReconciliation.
//! Authentication and transactional account authority are trusted adapters. The
//! configured surface uses current staff identity and the owning domain ledgers.
#[doc(hidden)]
pub mod audit_change;
pub mod configured;
mod effects;
mod http;
mod operation_status;
mod payment_reconciliation;
mod qualification;
mod reconcile;
mod topup_recovery;
mod wallet_console;
pub use configured::*;
pub use effects::*;
pub use http::{configured_router, router};
pub use reconcile::*;

use crate::{audit, rbac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::collections::BTreeSet;
use std::future::Future;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Default)]
pub struct Flags {
    pub enabled: bool,
    pub premium: bool,
    pub wallet: bool,
    pub payments: bool,
    pub refunds: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Grant {
        days: u16,
    },
    Revoke,
    Adjust {
        amount: i64,
    },
    FreezeOutgoing {
        reason_code: String,
    },
    // Keep recorded combined actions readable for commerce authorization checks.
    #[serde(alias = "lift_outgoing")]
    UnfreezeOutgoing,
    LiftRecoveryHold,
    ReverseTransfer,
    /// Review is deliberately incapable of changing payment state.
    Reconcile,
    Refund,
    RefundCoins {
        coins: i64,
    },
    /// Ask Game to give up one undecided Store service. Moves no coins.
    RequestServiceRefund,
    /// Pay a refund that Platform recorded as owed for one Store service.
    PayServiceRefund,
}
impl Command {
    pub fn permission(&self) -> rbac::Permission {
        match self {
            Self::Grant { .. } | Self::Revoke => rbac::Permission::ManagePremiumTime,
            Self::Adjust { .. }
            | Self::FreezeOutgoing { .. }
            | Self::UnfreezeOutgoing
            | Self::LiftRecoveryHold
            | Self::ReverseTransfer => rbac::Permission::ManageMarketplace,
            Self::Reconcile
            | Self::Refund
            | Self::RefundCoins { .. }
            | Self::RequestServiceRefund
            | Self::PayServiceRefund => rbac::Permission::ReconcilePayments,
        }
    }
    fn service_refund(&self) -> bool {
        matches!(self, Self::RequestServiceRefund | Self::PayServiceRefund)
    }
    fn approval(&self) -> bool {
        // No approved threshold exists yet: every correction and every staff
        // premium grant needs four eyes. Revocation only removes value.
        matches!(
            self,
            Self::Grant { .. }
                | Self::Adjust { .. }
                | Self::ReverseTransfer
                | Self::Refund
                | Self::RefundCoins { .. }
                | Self::RequestServiceRefund
                | Self::PayServiceRefund
        )
    }
    fn validate(&self, flags: Flags) -> Result<(), Error> {
        let enabled = match self {
            Self::Grant { days } => {
                if !(1..=366).contains(days) {
                    return Err(Error::Invalid);
                }
                flags.premium
            }
            Self::Revoke => flags.premium,
            Self::Adjust { amount } => {
                if *amount == 0 || !(-1_000_000_000..=1_000_000_000).contains(amount) {
                    return Err(Error::Invalid);
                }
                flags.wallet
            }
            Self::FreezeOutgoing { .. }
            | Self::UnfreezeOutgoing
            | Self::LiftRecoveryHold
            | Self::ReverseTransfer => flags.wallet,
            Self::Reconcile => flags.payments,
            Self::RefundCoins { coins } if *coins <= 0 => return Err(Error::Invalid),
            Self::Refund | Self::RefundCoins { .. } => flags.payments && flags.refunds,
            // The refunds flag is about payment providers; these only return coins.
            Self::RequestServiceRefund | Self::PayServiceRefund => flags.payments && flags.wallet,
        };
        if flags.enabled && enabled {
            Ok(())
        } else {
            Err(Error::Disabled)
        }
    }
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub request_id: Uuid,
    /// Immutable account, payment intent, wallet transfer, or Store unit ID.
    pub target: Uuid,
    pub reason: String,
    pub command: Command,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Outcome {
    pub id: Uuid,
    pub pending: bool,
    /// A submission retry found the same request already cancelled.
    pub cancelled: bool,
    pub replayed: bool,
}
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("commerce disabled")]
    Disabled,
    #[error("invalid commerce input")]
    Invalid,
    #[error("commerce access denied")]
    Denied,
    #[error("commerce request conflicts with existing state")]
    Conflict,
    #[error("commerce request was cancelled")]
    Cancelled,
    #[error(transparent)]
    RefundPolicy(#[from] oteryn_payments::refund_policy::Refusal),
    #[error("store service refund refused")]
    ServiceRefund(oteryn_store::delivery::ServiceRefundRefusal),
    #[error("commerce dependency unavailable")]
    Unavailable,
    #[error("commerce storage unavailable")]
    Storage(#[from] sqlx::Error),
}
impl From<oteryn_store::delivery::ServiceRefundError> for Error {
    fn from(error: oteryn_store::delivery::ServiceRefundError) -> Self {
        use oteryn_store::delivery::{
            Error as StoreError, ServiceRefundError, ServiceRefundRefusal,
        };
        match error {
            ServiceRefundError::Refused(refusal) => Self::ServiceRefund(refusal),
            ServiceRefundError::Store(StoreError::Conflict) => {
                Self::ServiceRefund(ServiceRefundRefusal::NotOpen)
            }
            ServiceRefundError::Store(StoreError::Invalid) => Self::Invalid,
            ServiceRefundError::Store(_) => Self::Unavailable,
        }
    }
}
impl From<rbac::Error> for Error {
    fn from(error: rbac::Error) -> Self {
        match error {
            rbac::Error::Storage(e) => Self::Storage(e),
            _ => Self::Denied,
        }
    }
}
/// Implementations validate target authority in this transaction. No external
/// effects may occur here; use the transactional outbox for provider requests.
pub trait Effects: Send + Sync {
    /// Refund routes with a configured provider; staff forms hide the others.
    fn refund_providers(&self) -> RefundProviders {
        RefundProviders::default()
    }

    /// Whether the installed adapter can execute the per-intent review command.
    fn supports_payment_intent_review(&self) -> bool {
        false
    }

    /// Whether the installed adapter can refund a Store service.
    fn supports_service_refunds(&self) -> bool {
        false
    }

    /// Read current target authority before accepting a pending request.
    fn inspect(
        &self,
        connection: &mut sqlx::PgConnection,
        request: &Request,
    ) -> impl Future<Output = Result<Value, Error>> + Send;

    fn apply(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        actor: Uuid,
        request: &Request,
        reason_hash: &str,
    ) -> impl Future<Output = Result<Value, Error>> + Send;
}
#[derive(Debug)]
pub struct Commerce<A, E> {
    pub(crate) pool: PgPool,
    pub(crate) auth: rbac::Authorizer<A>,
    pub(crate) effects: E,
    pub(crate) flags: Flags,
}
impl<A: rbac::AccountStateReader, E: Effects> Commerce<A, E> {
    pub fn new(pool: PgPool, accounts: A, effects: E, flags: Flags) -> Self {
        Self {
            auth: rbac::Authorizer::new(pool.clone(), accounts),
            pool,
            effects,
            flags,
        }
    }
    fn validate_submission(&self, command: &Command) -> Result<(), Error> {
        command.validate(self.flags)?;
        if matches!(command, Command::Reconcile) && !self.effects.supports_payment_intent_review() {
            return Err(Error::Disabled);
        }
        if command.service_refund() && !self.effects.supports_service_refunds() {
            return Err(Error::Disabled);
        }
        Ok(())
    }

    // The GET page checks actor eligibility once, then checks each distinct action grant.
    async fn page_permissions(
        &self,
        context: rbac::CheckContext,
        permissions: BTreeSet<rbac::Permission>,
    ) -> Result<BTreeSet<rbac::Permission>, Error> {
        let mut granted = BTreeSet::new();
        if permissions.is_empty() || !context.mfa_verified || !valid_id(context.account) {
            return Ok(granted);
        }
        let context = rbac::CheckContext {
            require_staff_mfa: true,
            ..context
        };
        let mut connection = self.pool.acquire().await?;
        self.auth
            .check_in(&mut connection, context, rbac::Permission::Access)
            .await?;
        for permission in permissions {
            if self.auth.check_permission_flag(permission).is_err() {
                continue;
            }
            match rbac::Authorizer::<A>::check_permission(
                &mut connection,
                context.account,
                permission,
            )
            .await
            {
                Ok(()) => {
                    granted.insert(permission);
                }
                Err(rbac::Error::Denied) => (),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(granted)
    }

    async fn authorize(&self, context: rbac::CheckContext, command: &Command) -> Result<(), Error> {
        let mut connection = self.pool.acquire().await?;
        self.authorize_in(&mut connection, context, command).await
    }
    async fn authorize_in(
        &self,
        connection: &mut sqlx::PgConnection,
        context: rbac::CheckContext,
        command: &Command,
    ) -> Result<(), Error> {
        // Caller-controlled relaxation of the MFA requirement is never honored.
        if !context.mfa_verified || !valid_id(context.account) {
            return Err(Error::Denied);
        }
        let context = rbac::CheckContext {
            require_staff_mfa: true,
            ..context
        };
        for permission in [rbac::Permission::Access, command.permission()] {
            self.auth.check_in(connection, context, permission).await?;
        }
        Ok(())
    }
    pub async fn submit(
        &self,
        context: rbac::CheckContext,
        mut request: Request,
    ) -> Result<Outcome, Error> {
        self.validate_submission(&request.command)?;
        if !valid_id(request.request_id) || !valid_id(request.target) {
            return Err(Error::Invalid);
        }
        request.reason = request.reason.trim().to_owned();
        if !(10..=500).contains(&request.reason.chars().count()) {
            return Err(Error::Invalid);
        }
        let hash = hex::encode(Sha256::digest(request.reason.as_bytes()));
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        // Serialize with T10/T10b role writers. Check both staff permissions under
        // the lock, including on idempotent replays and approval requests.
        let mut participants = vec![context.account];
        let mut missing_transfer = false;
        if matches!(request.command, Command::ReverseTransfer) {
            match oteryn_wallet::transfer_parties_in(&mut tx, request.target).await {
                Ok((sender, recipient, _)) => participants.extend([sender, recipient]),
                Err(oteryn_wallet::Error::Refused(oteryn_wallet::Refusal::TransferMissing)) => {
                    missing_transfer = true;
                }
                Err(error) => return Err(wallet_action_error(error)),
            }
        } else {
            participants.push(payment_owner(&mut tx, &request.command, request.target).await?);
        }
        let operation_id = request.request_id;
        let authorization = rbac::authorize_mutation_with_resources(
            &mut tx,
            &participants,
            move |connection| {
                Box::pin(async move {
                    sqlx::query("SELECT id FROM commerce_operations WHERE id=$1 FOR UPDATE")
                        .bind(operation_id)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            },
            &self.auth,
            context,
            &[rbac::Permission::Access, request.command.permission()],
        )
        .await
        .map_err(Error::from);
        // Preserve the input refusal boundary; a captured positive MFA flag is
        // insufficient without the helper's durable proof validation above.
        // Staff never act on their own account's premium, balance or payments.
        let authorization = authorization.and_then(|()| {
            if context.mfa_verified
                && valid_id(context.account)
                && (!participants[1..].contains(&context.account)
                    || matches!(request.command, Command::Reconcile))
            {
                Ok(())
            } else {
                Err(Error::Denied)
            }
        });
        // A pending grant must not wait on an account that cannot hold value;
        // the approval applies the same check again under its own locks. A
        // replay of a recorded operation (row locked above) reports its
        // recorded state instead of a fresh refusal.
        let authorization = match authorization {
            Ok(())
                if matches!(request.command, Command::Grant { .. })
                    && !recorded(&mut tx, request.request_id).await?
                    && !oteryn_wallet::value_eligible_in(&mut tx, request.target).await? =>
            {
                Err(Error::Denied)
            }
            other => other,
        };
        if let Err(error) = authorization {
            if matches!(error, Error::Denied) {
                record(
                    &mut tx,
                    context.account,
                    &request,
                    "commerce.denied",
                    json!(null),
                    json!({"allowed":false}),
                )
                .await?;
                tx.commit().await?;
            }
            return Err(error);
        }
        if missing_transfer {
            return Err(Error::Invalid);
        }
        let submission = self
            .submit_locked(&mut tx, context, &request, &hash)
            .await?;
        let (pending, cancelled, replayed) = match submission {
            Submission::Replay { pending, cancelled } => (pending, cancelled, true),
            Submission::Created {
                pending,
                review,
                result,
            } => {
                record(
                    &mut tx,
                    context.account,
                    &request,
                    "commerce.requested",
                    Value::Null,
                    json!({"pending": pending, "review": review, "result": result}),
                )
                .await?;
                (pending, false, false)
            }
        };
        tx.commit().await?;
        Ok(Outcome {
            id: request.request_id,
            pending,
            cancelled,
            replayed,
        })
    }

    async fn submit_locked(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: rbac::CheckContext,
        request: &Request,
        hash: &str,
    ) -> Result<Submission, Error> {
        let command = serde_json::to_value(&request.command).map_err(|_| Error::Invalid)?;
        let inserted = sqlx::query("INSERT INTO commerce_operations(id,actor_id,target_id,command,reason_sha256,requires_approval) VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING")
            .bind(request.request_id).bind(context.account).bind(request.target).bind(&command).bind(hash).bind(request.command.approval()).execute(&mut **tx).await?.rows_affected();
        if inserted == 0 {
            let row = sqlx::query("SELECT actor_id,target_id,command,reason_sha256,result FROM commerce_operations WHERE id=$1 FOR UPDATE")
                .bind(request.request_id).fetch_one(&mut **tx).await?;
            if row.try_get::<Option<Uuid>, _>("actor_id")? != Some(context.account)
                || row.try_get::<Uuid, _>("target_id")? != request.target
                || row.try_get::<Value, _>("command")? != command
                || row.try_get::<String, _>("reason_sha256")? != hash
            {
                return Err(Error::Conflict);
            }
            let result: Option<Value> = row.try_get("result")?;
            return Ok(Submission::Replay {
                pending: result.is_none(),
                cancelled: result.is_some_and(|result| {
                    result.get("status").and_then(Value::as_str) == Some("cancelled")
                }),
            });
        }
        let review = self.effects.inspect(tx, request).await?;
        self.authorize_in(tx, context, &request.command).await?;
        sqlx::query("UPDATE commerce_operations SET review=$2 WHERE id=$1")
            .bind(request.request_id)
            .bind(&review)
            .execute(&mut **tx)
            .await?;
        let pending = request.command.approval();
        let result = if !pending {
            let result = self
                .effects
                .apply(tx, context.account, request, hash)
                .await?;
            complete(tx, request.request_id, None, result.clone()).await?;
            result
        } else {
            json!({"pending":true})
        };
        Ok(Submission::Created {
            pending,
            review,
            result,
        })
    }

    pub async fn approve(&self, context: rbac::CheckContext, id: Uuid) -> Result<Outcome, Error> {
        if !self.flags.enabled {
            return Err(Error::Disabled);
        }
        if !valid_id(id) {
            return Err(Error::Invalid);
        }
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let approval = approval_target(&mut tx, id).await?;
        let mut participants = vec![context.account, approval.original];
        participants.extend_from_slice(&approval.target_accounts);
        rbac::authorize_mutation_with_resources(
            &mut tx,
            &participants,
            move |connection| {
                Box::pin(async move {
                    sqlx::query("SELECT id FROM commerce_operations WHERE id=$1 FOR UPDATE")
                        .bind(id)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            },
            &self.auth,
            context,
            &[rbac::Permission::Access, approval.command.permission()],
        )
        .await?;
        let change = self
            .approve_locked(&mut tx, context, id, &approval.target_accounts)
            .await?;
        let replayed = change.is_none();
        if let Some((actor, request, hash, result)) = change {
            record(
                &mut tx,
                context.account,
                &request,
                "commerce.approved",
                json!({"pending":true}),
                json!({"requested_by":actor,"reason_sha256":hash,"pending":false,"result":result}),
            )
            .await?;
            self.authorize_in(&mut tx, context, &request.command)
                .await?;
        }
        tx.commit().await?;
        Ok(Outcome {
            id,
            pending: false,
            cancelled: false,
            replayed,
        })
    }

    // The caller holds both accounts and the RBAC fence. Re-read the operation
    // under its row lock and preserve the four-eyes checks for both entry points.
    async fn approve_locked(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: rbac::CheckContext,
        id: Uuid,
        target_accounts: &[Uuid],
    ) -> Result<Option<(Uuid, Request, String, Value)>, Error> {
        let row = sqlx::query("SELECT actor_id,target_id,command,reason_sha256,requires_approval,approved_by,result FROM commerce_operations WHERE id=$1 FOR UPDATE")
            .bind(id).fetch_optional(&mut **tx).await?.ok_or(Error::Invalid)?;
        let actor: Uuid = row.try_get("actor_id")?;
        let command: Command =
            serde_json::from_value(row.try_get("command")?).map_err(|_| Error::Unavailable)?;
        command.validate(self.flags)?;
        self.authorize_in(tx, context, &command).await?;
        if actor == context.account
            || target_accounts.contains(&context.account)
            || !row.try_get::<bool, _>("requires_approval")?
        {
            return Err(Error::Denied);
        }
        if let Some(result) = row.try_get::<Option<Value>, _>("result")? {
            if result.get("status").and_then(Value::as_str) == Some("cancelled")
                || row.try_get::<Option<Uuid>, _>("approved_by")? != Some(context.account)
            {
                return Err(Error::Conflict);
            }
            return Ok(None);
        }
        // Approval rechecks the proposer's eligibility and current grants; the
        // approver's live session and MFA were checked above under these locks.
        for permission in [rbac::Permission::Access, command.permission()] {
            self.auth.check_subject_in(tx, actor, permission).await?;
        }
        let request = Request {
            request_id: id,
            target: row.try_get("target_id")?,
            reason: String::new(),
            command,
        };
        let hash: String = row.try_get("reason_sha256")?;
        let result = self.effects.apply(tx, actor, &request, &hash).await?;
        complete(tx, id, Some(context.account), result.clone()).await?;
        Ok(Some((actor, request, hash, result)))
    }
}
fn wallet_action_error(error: oteryn_wallet::Error) -> Error {
    use oteryn_wallet::{Error as WalletError, Refusal};
    match error {
        WalletError::Storage(error) => Error::Storage(error),
        WalletError::Refused(
            Refusal::InvalidIdentifier
            | Refusal::InvalidReason
            | Refusal::TransferMissing
            | Refusal::UnknownAccount,
        ) => Error::Invalid,
        WalletError::Refused(_) => Error::Conflict,
    }
}

async fn complete(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    approver: Option<Uuid>,
    result: Value,
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE commerce_operations SET approved_by=$2,result=$3,updated_at=now() WHERE id=$1",
    )
    .bind(id)
    .bind(approver)
    .bind(result)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
async fn record(
    tx: &mut Transaction<'_, Postgres>,
    actor: Uuid,
    request: &Request,
    action: &str,
    before: Value,
    after: Value,
) -> Result<(), Error> {
    audit::append(
        tx,
        audit::Entry {
            context: audit::AuditContext {
                actor: Some(actor),
                request_id: request.request_id,
            },
            action,
            target: &request.target.to_string(),
            before,
            after: json!({"command":request.command,"details":after}),
        },
    )
    .await?;
    Ok(())
}
async fn recorded(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<bool, Error> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM commerce_operations WHERE id=$1)")
            .bind(id)
            .fetch_one(&mut **tx)
            .await?,
    )
}
fn valid_id(id: Uuid) -> bool {
    id.get_version_num() == 7 && id.get_variant() == uuid::Variant::RFC4122
}
#[cfg(test)]
mod tests;

async fn payment_owner(
    conn: &mut sqlx::PgConnection,
    command: &Command,
    target: Uuid,
) -> Result<Uuid, Error> {
    if matches!(
        command,
        Command::Reconcile | Command::Refund | Command::RefundCoins { .. }
    ) {
        Ok(
            sqlx::query_scalar("SELECT account_id FROM payment_intents WHERE id=$1")
                .bind(target)
                .fetch_optional(conn)
                .await?
                .ok_or(Error::Invalid)?,
        )
    } else if command.service_refund() {
        Ok(sqlx::query_scalar(
            "SELECT account_id FROM store_fulfilment_units WHERE entitlement_id=$1",
        )
        .bind(target)
        .fetch_optional(conn)
        .await?
        .ok_or(Error::Invalid)?)
    } else {
        Ok(target)
    }
}

pub mod panels;

enum Submission {
    Replay {
        pending: bool,
        cancelled: bool,
    },
    Created {
        pending: bool,
        review: Value,
        result: Value,
    },
}

struct ApprovalTarget {
    original: Uuid,
    target_accounts: Vec<Uuid>,
    command: Command,
}

async fn approval_target(conn: &mut sqlx::PgConnection, id: Uuid) -> Result<ApprovalTarget, Error> {
    if !valid_id(id) {
        return Err(Error::Invalid);
    }
    let (original, target, command): (Uuid, Uuid, Value) =
        sqlx::query_as("SELECT actor_id,target_id,command FROM commerce_operations WHERE id=$1 AND actor_id IS NOT NULL")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(Error::Invalid)?;
    let command = serde_json::from_value(command).map_err(|_| Error::Unavailable)?;
    let target_accounts = if matches!(command, Command::ReverseTransfer) {
        let (sender, recipient, _) = oteryn_wallet::transfer_parties_in(conn, target)
            .await
            .map_err(wallet_action_error)?;
        vec![sender, recipient]
    } else {
        vec![payment_owner(conn, &command, target).await?]
    };
    Ok(ApprovalTarget {
        original,
        target_accounts,
        command,
    })
}
