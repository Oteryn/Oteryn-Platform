//! Wallet settlement for same-account character service fees.
//!
//! Reserve with `Ledger::reserve_in` in the command issuance transaction.
//! The command authority supplies terminal evidence and authorizes refunds.

use crate::{
    AccountStateReader, AuditHook, Error, Ledger, MaturityBalance, Receipt, Refusal,
    TransferBlockCheck,
};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

const SERVICE_RESERVE: &str = "same-account-service";

impl<A: AccountStateReader, B: TransferBlockCheck, H: AuditHook> Ledger<A, B, H> {
    /// Settle the stored reservation after validating the exact terminal command
    /// receipt. The persisted classification keeps pre-cutover holds on their
    /// legacy path and lets admitted own-use holds drain after the flag is off.
    ///
    /// Roll back the caller's command transaction on error.
    pub async fn reconcile_own_use_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        key: Uuid,
        payer: Uuid,
        reservation: Uuid,
        capture: bool,
    ) -> Result<Receipt, Error>
    where
        Self: Clone,
    {
        // Wallet operations are immutable, so this value remains valid while
        // reconciliation acquires the Wallet account and reservation locks.
        let tracked: bool = sqlx::query_scalar(
            "SELECT reason IS NOT DISTINCT FROM $3 FROM wallet_operations
             WHERE id=$1 AND account_id=$2 AND kind='reserve'",
        )
        .bind(reservation)
        .bind(payer)
        .bind(SERVICE_RESERVE)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Refusal::ReservationMissing)?;
        self.clone()
            .with_coin_maturity(tracked)
            .reconcile_reservation_in(tx, key, payer, reservation, capture)
            .await
    }

    /// Refund an authorized part or all of a captured own-use fee to its
    /// original payer. The caller authorizes the capture and amount and commits
    /// the refund disposition in the same transaction. Roll back on error.
    pub async fn refund_own_use_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        key: Uuid,
        payer: Uuid,
        capture: Uuid,
        coins: i64,
    ) -> Result<MaturityBalance, Error> {
        let captured_service: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM wallet_operations c
                JOIN wallet_operations r ON r.id=c.reference_id AND r.account_id=c.account_id
                JOIN wallet_maturity_receipts m ON m.operation_id=c.id AND m.account_id=c.account_id
                WHERE c.id=$1 AND c.account_id=$2 AND c.kind='capture'
                  AND r.kind='reserve' AND r.reason=$3
             )",
        )
        .bind(capture)
        .bind(payer)
        .bind(SERVICE_RESERVE)
        .fetch_one(&mut **tx)
        .await?;
        if !captured_service {
            return Err(Refusal::ReservationMissing.into());
        }
        self.refund_in(tx, key, payer, capture, coins).await
    }
}
