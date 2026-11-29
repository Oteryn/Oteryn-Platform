//! Wallet adapter for the worker's already verified, bound provider events.
use oteryn_wallet as wallet;
use serde_json::json;
use sqlx::{Acquire, PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::coin_store::{CoinError, CoinHost, Debit, HostFuture, Ownership, WalletSnapshot};

#[derive(Debug)]
pub(super) struct Host(pub PgPool);

#[derive(Clone, Copy)]
enum Policy {
    Credit,
    Recovery,
}

impl wallet::AccountStateReader for Policy {
    async fn state(&self, db: &mut PgConnection, account: Uuid) -> wallet::AccountState {
        let active = match self {
            Self::Credit => wallet::value_eligible_in(db, account).await.ok(),
            Self::Recovery => {
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1)")
                    .bind(account)
                    .fetch_one(db)
                    .await
                    .ok()
            }
        };
        if active == Some(true) {
            wallet::AccountState::Active
        } else {
            wallet::AccountState::Unknown
        }
    }
}

impl wallet::TransferBlockCheck for Policy {
    async fn permission(&self, _: &mut PgConnection, _: Uuid) -> wallet::TransferPermission {
        wallet::TransferPermission::Unknown
    }
}

impl wallet::AuditHook for Policy {
    async fn adjustment(&self, db: &mut PgConnection, event: &wallet::AdjustmentAudit) -> bool {
        let (action, target, reason) = match self {
            Self::Credit if event.amount > 0 => (
                "wallet.top_up.credited",
                event.operation_id,
                format!("wallet-top-up:{}", event.operation_id),
            ),
            Self::Recovery if event.amount < 0 => (
                "wallet.coin_purchase_reversal.debited",
                event.account_id,
                format!("coin-purchase-reversal:{}", event.operation_id),
            ),
            _ => return false,
        };
        if event.actor_id != event.account_id || event.reason != reason {
            return false;
        }
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             VALUES(NULL,$1,$2,$3,$4,$5)",
        )
        .bind(action)
        .bind(target.to_string())
        .bind(json!({"available":event.before.available,"reserved":event.before.reserved}))
        .bind(json!({"available":event.after.available,"reserved":event.after.reserved,"coins":event.amount}))
        .bind(event.operation_id)
        .execute(db)
        .await
        .is_ok()
    }
}

impl Host {
    fn ledger(&self, policy: Policy) -> wallet::Ledger<Policy, Policy, Policy> {
        wallet::Ledger::new(
            self.0.clone(),
            wallet::WalletFlags { enabled: true },
            policy,
            policy,
            policy,
        )
    }
}

impl CoinHost for Host {
    // The job cannot establish a browser or Game identity. Only the
    // verified provider-event entry point can use this adapter.
    fn payer<'a>(&'a self, _: &'a str) -> HostFuture<'a, Result<Uuid, CoinError>> {
        Box::pin(async { Err(CoinError::Unauthorized) })
    }

    fn ownership(&self, _: Uuid, _: Uuid) -> HostFuture<'_, Ownership> {
        Box::pin(async { Ownership::Unavailable })
    }

    fn restriction_in<'a>(
        &'a self,
        db: &'a mut PgConnection,
        account: Uuid,
    ) -> HostFuture<'a, Result<Option<String>, CoinError>> {
        Box::pin(async move {
            sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
                .bind(account)
                .execute(&mut *db)
                .await?;
            let reason = sqlx::query_scalar(
                "SELECT account_value_restriction(a.id) FROM accounts a WHERE a.id=$1 FOR SHARE OF a",
            )
            .bind(account)
            .fetch_optional(db)
            .await?;
            Ok(reason.unwrap_or_else(|| Some("account_missing".to_owned())))
        })
    }

    fn credit_in<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        key: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> HostFuture<'a, Result<(), CoinError>> {
        Box::pin(async move {
            let mut attempt = tx.begin().await?;
            let result = self
                .ledger(Policy::Credit)
                .with_adjustment_kind(wallet::AdjustmentKind::TopUp)
                .adjust_in(
                    &mut attempt,
                    key,
                    payer,
                    coins,
                    payer,
                    &format!("wallet-top-up:{key}"),
                )
                .await;
            match result {
                Ok(_) => {
                    attempt.commit().await?;
                    Ok(())
                }
                Err(error) => {
                    attempt.rollback().await?;
                    Err(match error {
                        wallet::Error::Refused(wallet::Refusal::Overflow) => CoinError::Conflict,
                        _ => CoinError::Unavailable,
                    })
                }
            }
        })
    }

    fn reverse_in<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        key: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> HostFuture<'a, Result<Debit, CoinError>> {
        Box::pin(async move {
            if coins <= 0 {
                return Err(CoinError::Invalid);
            }
            let mut attempt = tx.begin().await?;
            let result = self
                .ledger(Policy::Recovery)
                .adjust_in(
                    &mut attempt,
                    key,
                    payer,
                    -coins,
                    payer,
                    &format!("coin-purchase-reversal:{key}"),
                )
                .await;
            match result {
                Ok(_) => {
                    attempt.commit().await?;
                    Ok(Debit::Debited)
                }
                Err(error) => {
                    attempt.rollback().await?;
                    match error {
                        wallet::Error::Refused(wallet::Refusal::InsufficientFunds) => {
                            Ok(Debit::Insufficient)
                        }
                        _ => Err(CoinError::Unavailable),
                    }
                }
            }
        })
    }

    fn wallet(&self, payer: Uuid) -> HostFuture<'_, Result<WalletSnapshot, CoinError>> {
        Box::pin(async move {
            let mut tx = self.0.begin().await?;
            self.wallet_in(&mut tx, payer).await
        })
    }
}
