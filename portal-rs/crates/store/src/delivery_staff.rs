//! The staff side of a service refund (service amendment §5): ask Game to give up
//! an undecided unit, or pay a refund that Platform recorded as owed. The caller
//! authorizes and audits both, and rolls its transaction back on any error.
use super::*;
use sqlx::PgConnection;

/// A refused staff step. Nothing changed; the unit stays as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceRefundRefusal {
    /// Not a service, or Game has decided it.
    NotOpen,
    NothingOwed,
    AccountClosed,
    BalanceFull,
    /// The Wallet cannot match the payout to the purchase. Needs a person.
    WalletRefused,
}
/// One paid refund.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceRefundPaid {
    pub owed: i64,
    /// What the Wallet credited, before it settled any coin debt. Coins from a
    /// purchase whose payment was reversed stay out until its recovery is recorded.
    pub credited: i64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceRefundError {
    Refused(ServiceRefundRefusal),
    Store(Error),
}
impl From<ServiceRefundRefusal> for ServiceRefundError {
    fn from(refusal: ServiceRefundRefusal) -> Self {
        Self::Refused(refusal)
    }
}
impl From<Error> for ServiceRefundError {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}
impl From<sqlx::Error> for ServiceRefundError {
    fn from(error: sqlx::Error) -> Self {
        Self::Store(error.into())
    }
}

impl From<oteryn_wallet::Error> for ServiceRefundError {
    fn from(error: oteryn_wallet::Error) -> Self {
        use oteryn_wallet::Error::{Refused, Storage};
        match error {
            Refused(Refusal::AccountDenied) => ServiceRefundRefusal::AccountClosed.into(),
            Refused(Refusal::Overflow) => ServiceRefundRefusal::BalanceFull.into(),
            Refused(_) => ServiceRefundRefusal::WalletRefused.into(),
            Storage(error) => error.into(),
        }
    }
}

impl Delivery {
    /// The coins a refund of this open service would return. A read for the
    /// proposal; the request decides again under its locks.
    pub async fn open_service_price_in(
        &self,
        db: &mut PgConnection,
        entitlement: Uuid,
    ) -> Result<i64, ServiceRefundError> {
        self.check()?;
        let (price, open): (i64, bool) = sqlx::query_as(
            "SELECT s.total_price,u.unit_kind='SERVICE' AND EXISTS (
                 SELECT FROM store_operations o
                 WHERE o.entitlement_id=u.entitlement_id AND o.operation_kind='DELIVER'
                   AND o.state IN ('PENDING','REOPENED'))
             FROM store_fulfilment_units u
             JOIN store_order_lines l USING(line_id) JOIN store_orders s USING(order_id)
             WHERE u.entitlement_id=$1",
        )
        .bind(entitlement)
        .fetch_optional(db)
        .await?
        .ok_or(Error::Invalid)?;
        if open {
            Ok(price)
        } else {
            Err(ServiceRefundRefusal::NotOpen.into())
        }
    }

    /// The coins recorded as owed, while the account can still take them. A read
    /// for the proposal; the payout decides again under its locks.
    pub async fn owed_service_refund_in(
        &self,
        db: &mut PgConnection,
        entitlement: Uuid,
    ) -> Result<i64, ServiceRefundError> {
        self.check()?;
        let (owed, open): (Option<i64>, bool) = sqlx::query_as(
            "SELECT u.refund_owed,EXISTS (
                 SELECT FROM accounts a WHERE a.id=u.account_id AND a.status IN ('active','suspended'))
             FROM store_fulfilment_units u WHERE u.entitlement_id=$1",
        )
        .bind(entitlement)
        .fetch_optional(db)
        .await?
        .ok_or(Error::Invalid)?;
        let owed = owed.ok_or(ServiceRefundRefusal::NothingOwed)?;
        if open {
            Ok(owed)
        } else {
            Err(ServiceRefundRefusal::AccountClosed.into())
        }
    }

    /// Settle one owed refund: the recorded amount, under the operation key of the
    /// refund that the Wallet could not take. The credit and the cleared debt
    /// commit together, so a second payout finds nothing owed.
    pub async fn pay_owed_service_refund_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        entitlement: Uuid,
    ) -> Result<ServiceRefundPaid, ServiceRefundError> {
        self.check()?;
        // The account of a unit never changes, so this read needs no lock.
        let account: Uuid = sqlx::query_scalar(
            "SELECT account_id FROM store_fulfilment_units WHERE entitlement_id=$1",
        )
        .bind(entitlement)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Error::Invalid)?;
        // Account, issuer, unit, Wallet: the lock order of a receipt.
        let open = oteryn_wallet::safe_return_in(tx, account).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(29,1)")
            .execute(&mut **tx)
            .await?;
        let (owed, purchase): (Option<i64>, Uuid) = sqlx::query_as(
            "SELECT u.refund_owed,s.wallet_operation_id FROM store_fulfilment_units u
             JOIN store_order_lines l USING(line_id) JOIN store_orders s USING(order_id)
             WHERE u.entitlement_id=$1 FOR UPDATE OF u",
        )
        .bind(entitlement)
        .fetch_one(&mut **tx)
        .await?;
        let owed = owed.ok_or(ServiceRefundRefusal::NothingOwed)?;
        if !open {
            return Err(ServiceRefundRefusal::AccountClosed.into());
        }
        oteryn_wallet::refund_store_service_in(tx, entitlement, account, purchase, owed).await?;
        let credited = oteryn_wallet::store_service_credited_in(tx, entitlement, account).await?;
        sqlx::query(
            "UPDATE store_fulfilment_units SET refund_owed=NULL,updated_at=clock_timestamp()
             WHERE entitlement_id=$1",
        )
        .bind(entitlement)
        .execute(&mut **tx)
        .await?;
        Ok(ServiceRefundPaid { owed, credited })
    }
}
