//! Transactional Wallet projections for the Store.
use crate::{
    AccountStateReader, AuditHook, Error, Ledger, Refusal, TransferBlockCheck, debt, maturity,
    outgoing,
};
use sqlx::PgConnection;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug)]
pub struct StoreBalance {
    pub transferable: i64,
    pub pending: i64,
    pub reserved: i64,
    pub pending_by_maturity: Vec<(OffsetDateTime, i64)>,
}

impl<A: AccountStateReader, B: TransferBlockCheck, H: AuditHook> Ledger<A, B, H> {
    /// The Store calls this when maturity is enabled and after authorizing the viewer.
    pub async fn store_balance(&self, account: Uuid) -> Result<StoreBalance, Error> {
        let mut tx = self.pool.begin().await?;
        let snapshot = self.store_balance_in(&mut tx, account).await?;
        tx.commit().await?;
        Ok(snapshot)
    }

    async fn store_balance_in(
        &self,
        db: &mut PgConnection,
        account: Uuid,
    ) -> Result<StoreBalance, Error> {
        let balance = self.balance_in(db, account).await?;
        let as_of = maturity::clock(db).await?;
        let pending_by_maturity: Vec<(OffsetDateTime, i64)> = sqlx::query_as(
            "SELECT matures_at, sum(remaining)::bigint FROM wallet_purchase_lots
             WHERE account_id=$1 AND matures_at>$2 AND remaining>0
             GROUP BY matures_at ORDER BY matures_at",
        )
        .bind(account)
        .bind(as_of)
        .fetch_all(db)
        .await?;
        let pending = pending_by_maturity
            .iter()
            .try_fold(0_i64, |sum, (_, amount)| {
                sum.checked_add(*amount).ok_or(Refusal::Overflow)
            })?;
        if pending > balance.available {
            return Err(Refusal::TransferStateUnknown.into());
        }
        Ok(StoreBalance {
            transferable: balance.available - pending,
            pending,
            reserved: balance.reserved,
            pending_by_maturity,
        })
    }

    /// Check a value-out Store purchase under the lock retained by the caller's
    /// transaction. The actual debit still uses the eligible-only adjustment.
    pub async fn check_store_purchase_in(
        &self,
        db: &mut PgConnection,
        account: Uuid,
        amount: i64,
    ) -> Result<(), Error> {
        if amount <= 0 {
            return Err(Refusal::InvalidAmount.into());
        }
        let snapshot = self.store_balance_in(db, account).await?;
        debt::check_spendable_balance_in(db, account).await?;
        let hold = match outgoing::check(db, account).await {
            Ok(()) => None,
            Err(Error::Refused(Refusal::SensitiveHold { until })) => Some(until),
            Err(error) => return Err(error),
        };
        if amount > snapshot.transferable + snapshot.pending {
            return Err(Refusal::InsufficientFunds.into());
        }
        let mut shortfall = amount - snapshot.transferable;
        if shortfall > 0 {
            for (date, pending) in snapshot.pending_by_maturity {
                shortfall -= pending;
                if shortfall <= 0 {
                    return Err(Refusal::CoinsPendingMaturity {
                        transferable: snapshot.transferable,
                        eligible_at: hold.map_or(date, |until| date.max(until)),
                    }
                    .into());
                }
            }
            return Err(Refusal::TransferStateUnknown.into());
        }
        if let Some(until) = hold {
            return Err(Refusal::SensitiveHold { until }.into());
        }
        Ok(())
    }
}
