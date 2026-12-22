//! Platform account eligibility, the sandbox Wallet and the Premium rewards.
use super::*;
use oteryn_store::premium::{self, AccountState, Accounts};
use oteryn_wallet::{AdjustmentAudit, AuditHook, Ledger, WalletFlags, wire::DatabasePolicy};
use sqlx::{PgConnection, PgPool};
use std::{pin::Pin, sync::Arc};

#[derive(Debug, Clone, Copy)]
pub(super) struct AccountAuthority;

impl Authority for AccountAuthority {
    async fn account(&self, tx: &mut Transaction<'_, Postgres>, account: Uuid) -> Result<()> {
        if oteryn_wallet::value_eligible_in(tx, account).await? {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }

    async fn account_snapshot(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
    ) -> Result<()> {
        if oteryn_wallet::value_eligible_snapshot_in(tx, account).await? {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }

    async fn publish(&self, _: &mut Transaction<'_, Postgres>, _: Uuid) -> Result<()> {
        Err(Error::Unavailable)
    }

    async fn event(&self, _: &mut Transaction<'_, Postgres>, _: &Event) -> Result<()> {
        Err(Error::Unavailable)
    }
}

impl Accounts for AccountAuthority {
    fn state<'a>(
        &'a self,
        account: Uuid,
        connection: &'a mut PgConnection,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<AccountState, premium::Error>> + Send + 'a>>
    {
        Box::pin(async move {
            Ok(
                if oteryn_wallet::value_eligible_in(connection, account).await? {
                    AccountState::Known
                } else {
                    AccountState::Unknown
                },
            )
        })
    }
}

/// Grants Premium days through the ledger that referral Premium uses, so the
/// Game snapshot needs no change.
#[derive(Debug)]
pub(super) struct PremiumRewards(premium::repository::Ledger);

impl PremiumRewards {
    pub(super) fn new(pool: PgPool, enabled: bool) -> Self {
        Self(premium::repository::Ledger::new(
            pool,
            Arc::new(AccountAuthority),
            enabled,
        ))
    }
}

impl Rewards for PremiumRewards {
    fn delivers(&self, kind: RewardKind) -> bool {
        kind.has_delivery()
    }

    async fn enqueue(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        season: Uuid,
        _: Uuid,
        reward: &Reward,
    ) -> Result<Uuid> {
        if !reward.kind.has_delivery() {
            return Err(Error::RewardsUnavailable);
        }
        let (request, _) = self
            .0
            .grant_pass_in(tx, account, season, reward.id)
            .await
            .map_err(|error| match error {
                premium::Error::Disabled => Error::RewardsUnavailable,
                premium::Error::Invalid => Error::Invalid,
                premium::Error::Denied | premium::Error::UnknownAccount => Error::Denied,
                premium::Error::Conflict => Error::Conflict,
                premium::Error::Horizon => Error::PremiumLimit,
                premium::Error::Unavailable | premium::Error::NotActive => Error::Unavailable,
            })?;
        Ok(request)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PurchaseAudit;

impl AuditHook for PurchaseAudit {
    async fn adjustment(&self, db: &mut PgConnection, event: &AdjustmentAudit) -> bool {
        if event.amount >= 0
            || event.actor_id != event.account_id
            || event.reason != format!("store-purchase:{}", event.operation_id)
        {
            return false;
        }
        sqlx::query("INSERT INTO audit_log(actor,action,target,before,after,request_id) VALUES(NULL,'pass.purchase.debited',$1,$2,$3,$4)")
            .bind(event.account_id.to_string())
            .bind(serde_json::json!({"available": event.before.available, "reserved": event.before.reserved}))
            .bind(serde_json::json!({"available": event.after.available, "reserved": event.after.reserved, "coins": event.amount}))
            .bind(event.operation_id)
            .execute(db)
            .await
            .is_ok()
    }
}

pub(super) fn payment(
    pool: PgPool,
    enabled: bool,
) -> Wallet<DatabasePolicy, DatabasePolicy, PurchaseAudit> {
    Wallet::new(Ledger::new(
        pool,
        WalletFlags { enabled },
        DatabasePolicy,
        DatabasePolicy,
        PurchaseAudit,
    ))
}
