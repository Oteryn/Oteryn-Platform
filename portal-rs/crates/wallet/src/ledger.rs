use crate::{
    maturity::{self, Spend},
    *,
};
use sqlx::{PgConnection, PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

/// Each API operation commits atomically or rolls back. Adapters are required;
/// there is no permissive production default. Identity adapters run before any
/// wallet row is locked. Multi-account operations prepare the entire identity
/// set in UUID order before acquiring the wallet set in the same order. Callers
/// of transaction-owned APIs must follow that order for any locks they take.
#[derive(Debug, Clone)]
pub struct Ledger<A, B, H> {
    pub(crate) pool: PgPool,
    flags: WalletFlags,
    accounts: A,
    blocks: B,
    audit: H,
    adjustment_kind: AdjustmentKind,
    coin_maturity: bool,
}
#[derive(Debug)]
struct Operation<'a> {
    key: Uuid,
    kind: &'static str,
    account: Uuid,
    counterparty: Option<Uuid>,
    amount: i64,
    reference: Option<Uuid>,
    reason: Option<&'a str>,
}
impl<A: AccountStateReader, B: TransferBlockCheck, H: AuditHook> Ledger<A, B, H> {
    pub fn new(pool: PgPool, flags: WalletFlags, accounts: A, blocks: B, audit: H) -> Self {
        Self {
            pool,
            flags,
            accounts,
            blocks,
            audit,
            adjustment_kind: AdjustmentKind::Operator,
            coin_maturity: coin_maturity_enabled(),
        }
    }
    /// Set the deployment's maturity flag explicitly when configuration is injected.
    pub fn with_coin_maturity(mut self, enabled: bool) -> Self {
        self.coin_maturity = enabled;
        self
    }

    fn enabled(&self) -> Result<(), Error> {
        if !self.flags.enabled {
            return Err(Refusal::Disabled.into());
        }
        Ok(())
    }
    async fn active(&self, connection: &mut PgConnection, account: Uuid) -> Result<(), Error> {
        Self::active_state(self.accounts.state(connection, account).await)
    }
    fn active_state(state: AccountState) -> Result<(), Error> {
        match state {
            AccountState::Active => Ok(()),
            AccountState::Inactive => Err(Refusal::AccountDenied.into()),
            AccountState::Unknown => Err(Refusal::AccountDenied.into()),
            AccountState::Unavailable => Err(Refusal::TransferStateUnknown.into()),
        }
    }
    async fn allowed(&self, connection: &mut PgConnection, account: Uuid) -> Result<(), Error> {
        match self.blocks.permission(connection, account).await {
            TransferPermission::Allowed => Ok(()),
            TransferPermission::Blocked => Err(Refusal::TransferBlocked.into()),
            TransferPermission::Unknown => Err(Refusal::TransferStateUnknown.into()),
        }
    }
    /// Compute the entry sum while holding the account row lock.
    pub async fn balance(&self, account: Uuid) -> Result<Balance, Error> {
        self.enabled()?;
        valid_id(account)?;
        let mut tx = self.pool.begin().await?;
        let result = self.balance_in(&mut tx, account).await?;
        tx.commit().await?;
        Ok(result)
    }
    /// Read using the caller's transaction and account lock.
    pub async fn balance_in(
        &self,
        connection: &mut PgConnection,
        account: Uuid,
    ) -> Result<Balance, Error> {
        self.enabled()?;
        valid_id(account)?;
        self.active(connection, account).await?;
        lock(connection, account).await?;
        balance(connection, account).await
    }
    /// Read maturity under the account lock, with the database clock sampled
    /// after any competing wallet writer has finished.
    pub async fn maturity_balance(&self, account: Uuid) -> Result<MaturityBalance, Error> {
        self.enabled()?;
        valid_id(account)?;
        let mut tx = self.pool.begin().await?;
        self.active(&mut tx, account).await?;
        lock(&mut tx, account).await?;
        let as_of = maturity::clock_if(&mut tx, self.coin_maturity).await?;
        let result = maturity::balance_at(&mut tx, account, as_of).await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn transfer(
        &self,
        key: Uuid,
        sender: Uuid,
        recipient: Uuid,
        amount: i64,
    ) -> Result<Receipt, Error> {
        self.transfer_inner(key, sender, recipient, amount, false)
            .await
    }

    /// Browser operation IDs must leave payment intent IDs available for delivery.
    pub async fn browser_transfer(
        &self,
        key: Uuid,
        sender: Uuid,
        recipient: Uuid,
        amount: i64,
    ) -> Result<Receipt, Error> {
        self.transfer_inner(key, sender, recipient, amount, true)
            .await
    }

    async fn transfer_inner(
        &self,
        key: Uuid,
        sender: Uuid,
        recipient: Uuid,
        amount: i64,
        reserve_payment_intents: bool,
    ) -> Result<Receipt, Error> {
        self.enabled()?;
        valid_key(key)?;
        valid_id(sender)?;
        valid_id(recipient)?;
        positive(amount)?;
        if sender == recipient {
            return Err(Refusal::SameAccount.into());
        }
        let mut tx = self.pool.begin().await?;
        let [first, second] = lock_order(sender, recipient);
        let first_state = self.accounts.state(&mut tx, first).await;
        let second_state = self.accounts.state(&mut tx, second).await;
        let (sender_state, recipient_state) = if sender == first {
            (first_state, second_state)
        } else {
            (second_state, first_state)
        };
        // Identity locks are ordered, but sender refusal still precedes recipient.
        Self::active_state(sender_state)?;
        Self::active_state(recipient_state)?;
        for account in lock_order(sender, recipient) {
            lock(&mut tx, account).await?;
        }
        if reserve_payment_intents {
            let reserved: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM payment_intents WHERE id = $1)")
                    .bind(key)
                    .fetch_one(&mut *tx)
                    .await?;
            if reserved {
                return Err(Refusal::InvalidIdentifier.into());
            }
        }
        let operation = Operation {
            key,
            kind: "transfer",
            account: sender,
            counterparty: Some(recipient),
            amount,
            reference: None,
            reason: None,
        };
        let replayed = claim(&mut tx, &operation).await?;
        if !replayed {
            crate::debt::check_payer_in(&mut tx, sender).await?;
        }
        self.allowed(&mut tx, sender).await?;
        self.allowed(&mut tx, recipient).await?;
        if replayed {
            let result = receipt(&mut tx, key, true).await?;
            tx.commit().await?;
            return Ok(result);
        }
        let as_of = maturity::clock_if(&mut tx, self.coin_maturity).await?;
        maturity::allocate(&mut tx, key, sender, amount, Spend::Eligible, as_of).await?;
        entry(&mut tx, key, sender, -amount, 0).await?;
        credit(&mut tx, key, recipient, amount).await?;
        sqlx::query("INSERT INTO wallet_transfers (id, sender_id, recipient_id, amount) VALUES ($1,$2,$3,$4)")
            .bind(key).bind(sender).bind(recipient).bind(amount).execute(&mut *tx).await?;
        maturity::snapshot(&mut tx, key, sender, as_of).await?;
        maturity::snapshot(&mut tx, key, recipient, as_of).await?;
        let result = receipt(&mut tx, key, false).await?;
        tx.commit().await?;
        Ok(result)
    }
    /// Staff callers enforce RBAC; the audit adapter verifies the actor and
    /// persists the before/after event in the same transaction.
    pub async fn adjust(
        &self,
        key: Uuid,
        account: Uuid,
        amount: i64,
        actor: Uuid,
        reason: &str,
    ) -> Result<Receipt, Error> {
        self.enabled()?;
        valid_key(key)?;
        valid_id(account)?;
        valid_id(actor)?;
        if amount == 0 || amount == i64::MIN {
            return Err(Refusal::InvalidAmount.into());
        }
        if reason.trim().is_empty() || reason.chars().count() > 1000 {
            return Err(Refusal::InvalidReason.into());
        }
        let mut tx = self.pool.begin().await?;
        self.active(&mut tx, account).await?;
        lock(&mut tx, account).await?;
        let operation = Operation {
            key,
            kind: "adjustment",
            account,
            counterparty: None,
            amount,
            reference: Some(actor),
            reason: Some(reason),
        };
        if claim(&mut tx, &operation).await? {
            let result = receipt(&mut tx, key, true).await?;
            tx.commit().await?;
            return Ok(result);
        }
        let before = balance(&mut tx, account).await?;
        let as_of = maturity::clock_if(&mut tx, self.coin_maturity).await?;
        if amount < 0 {
            maturity::allocate(&mut tx, key, account, -amount, Spend::OwnUse, as_of).await?;
        }
        credit(&mut tx, key, account, amount).await?;
        let after = balance(&mut tx, account).await?;
        let event = AdjustmentAudit {
            operation_id: key,
            account_id: account,
            actor_id: actor,
            amount,
            reason: reason.to_owned(),
            before,
            after,
        };
        if !self.audit.adjustment(&mut tx, &event).await {
            return Err(Refusal::AuditDenied.into());
        }
        sqlx::query("INSERT INTO wallet_adjustments (id, account_id, actor_id, amount, reason) VALUES ($1,$2,$3,$4,$5)")
            .bind(key).bind(account).bind(actor).bind(amount).bind(reason).execute(&mut *tx).await?;
        maturity::snapshot(&mut tx, key, account, as_of).await?;
        let result = receipt(&mut tx, key, false).await?;
        tx.commit().await?;
        Ok(result)
    }
    /// Uses the caller transaction; the caller must roll back on any error.
    #[allow(clippy::too_many_arguments)]
    pub async fn adjust_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        key: Uuid,
        account: Uuid,
        amount: i64,
        actor: Uuid,
        reason: &str,
    ) -> Result<Receipt, Error> {
        self.enabled()?;
        valid_key(key)?;
        valid_id(account)?;
        valid_id(actor)?;
        if amount == 0 || amount == i64::MIN {
            return Err(Refusal::InvalidAmount.into());
        }
        if reason.trim().is_empty() || reason.chars().count() > 1000 {
            return Err(Refusal::InvalidReason.into());
        }
        if self.adjustment_kind.is_purchase()
            && (amount >= 0 || actor != account || reason != format!("store-purchase:{key}"))
        {
            return Err(Refusal::InvalidReason.into());
        }
        if self.adjustment_kind == AdjustmentKind::TopUp
            && (amount <= 0 || actor != account || reason != format!("wallet-top-up:{key}"))
        {
            return Err(Refusal::InvalidReason.into());
        }
        let operation = Operation {
            key,
            kind: self.adjustment_kind.name(),
            account,
            counterparty: None,
            amount,
            reference: Some(actor),
            reason: Some(reason),
        };
        // A committed paid credit remains a success after an identity restriction.
        // Read existing claims before eligibility, and keep the identity-before-wallet
        // lock order when creating a new claim.
        if self.adjustment_kind == AdjustmentKind::TopUp && replay_claim(tx, &operation).await? {
            return receipt(tx, key, true).await;
        }
        self.active(tx, account).await?;
        lock(tx, account).await?;
        if claim(tx, &operation).await? {
            return receipt(tx, key, true).await;
        }
        if self.adjustment_kind.is_purchase() {
            crate::debt::check_spendable_balance_in(tx, account).await?;
        }
        // The paid-credit caller records its lot and snapshot after this credit.
        let as_of = if self.adjustment_kind == AdjustmentKind::TopUp {
            None
        } else {
            maturity::clock_if(tx, self.coin_maturity).await?
        };
        let reversal = if amount < 0
            && let Some(as_of) = as_of
            && actor == account
            && reason == format!("coin-purchase-reversal:{key}")
        {
            Some(purchase_reversal_target(tx, key, account, as_of).await?)
        } else {
            None
        };
        let before = balance(tx, account).await?;
        if amount < 0 && as_of.is_some() {
            let spend = if self.adjustment_kind == AdjustmentKind::StorePurchase {
                if op_auth::enabled() && reason.starts_with("store-purchase:") {
                    op_auth::consume_store_grant_in(tx, key, account, -amount).await?;
                }
                Spend::Eligible
            } else if let Some(purchase) = reversal {
                Spend::PurchaseReversal(purchase)
            } else {
                Spend::OwnUse
            };
            match maturity::allocate(tx, key, account, -amount, spend, as_of).await {
                // The existing Store adapter speaks only the legacy refusal.
                Err(Error::Refused(Refusal::CoinsPendingMaturity { .. })) => {
                    return Err(Refusal::InsufficientFunds.into());
                }
                result => result?,
            }
        }
        credit(tx, key, account, amount).await?;
        let after = balance(tx, account).await?;
        let event = AdjustmentAudit {
            operation_id: key,
            account_id: account,
            actor_id: actor,
            amount,
            reason: reason.to_owned(),
            before,
            after,
        };
        if !self.audit.adjustment(tx, &event).await {
            return Err(Refusal::AuditDenied.into());
        }
        sqlx::query("INSERT INTO wallet_adjustments (id, account_id, actor_id, amount, reason) VALUES ($1,$2,$3,$4,$5)")
            .bind(key).bind(account).bind(actor).bind(amount).bind(reason).execute(&mut **tx).await?;
        maturity::snapshot(tx, key, account, as_of).await?;
        receipt(tx, key, false).await
    }

    /// Return a previously debited purchase or captured service fee to its
    /// original payer. The caller authorizes the refund and owns the transaction.
    pub async fn refund_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        key: Uuid,
        account: Uuid,
        source: Uuid,
        amount: i64,
    ) -> Result<MaturityBalance, Error> {
        self.enabled()?;
        valid_key(key)?;
        valid_key(source)?;
        valid_id(account)?;
        positive(amount)?;
        Self::active_state(self.accounts.safe_return(tx, account).await)?;
        lock(tx, account).await?;
        let operation = Operation {
            key,
            kind: "adjustment",
            account,
            counterparty: None,
            amount,
            reference: Some(source),
            reason: Some("allocation-refund"),
        };
        if claim(tx, &operation).await? {
            return purchase_maturity_receipt_in(tx, key, account)
                .await?
                .ok_or_else(|| Refusal::TransferStateUnknown.into());
        }
        let refundable: Option<i64> = sqlx::query_scalar(
            "SELECT abs(o.amount) - COALESCE((
                 SELECT sum(r.amount)::bigint FROM wallet_operations r
                 WHERE r.kind='adjustment' AND r.reason='allocation-refund'
                   AND r.reference_id=o.id AND r.id<>$3
             ),0) FROM wallet_operations o
             WHERE o.id=$1 AND o.account_id=$2
               AND o.kind IN ('store_purchase','pass_purchase','card_set_purchase','capture')",
        )
        .bind(source)
        .bind(account)
        .bind(key)
        .fetch_optional(&mut **tx)
        .await?;
        if refundable.is_none_or(|left| left < amount) {
            return Err(Refusal::InsufficientFunds.into());
        }
        let as_of = maturity::clock(tx).await?;
        maturity::restore(tx, account, key, source, amount, 0, as_of).await?;
        maturity::snapshot(tx, key, account, Some(as_of)).await?;
        purchase_maturity_receipt_in(tx, key, account)
            .await?
            .ok_or_else(|| Refusal::TransferStateUnknown.into())
    }

    /// The operation key is also the reservation ID.
    pub async fn reserve(&self, key: Uuid, account: Uuid, amount: i64) -> Result<Receipt, Error> {
        if self.coin_maturity {
            return self.reserve_offer(key, account, amount, None).await;
        }
        self.validate_reservation(key, account, amount)?;
        let mut tx = self.pool.begin().await?;
        let result = self.reserve_in(&mut tx, key, account, amount).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub async fn release(
        &self,
        key: Uuid,
        account: Uuid,
        reservation: Uuid,
    ) -> Result<Receipt, Error> {
        self.finish_reservation(key, account, reservation, false)
            .await
    }
    /// Consume a reservation in full; capture and release are mutually exclusive.
    pub async fn capture(
        &self,
        key: Uuid,
        account: Uuid,
        reservation: Uuid,
    ) -> Result<Receipt, Error> {
        self.finish_reservation(key, account, reservation, true)
            .await
    }
    async fn finish_reservation(
        &self,
        key: Uuid,
        account: Uuid,
        reservation: Uuid,
        capture: bool,
    ) -> Result<Receipt, Error> {
        self.enabled()?;
        valid_key(key)?;
        valid_id(account)?;
        valid_key(reservation)?;
        let mut tx = self.pool.begin().await?;
        let result = self
            .settle_existing_in::<false>(&mut tx, key, account, reservation, capture)
            .await?;
        tx.commit().await?;
        Ok(result)
    }
    /// Viewer authorization is the caller's responsibility.
    pub async fn history(
        &self,
        account: Uuid,
        page: HistoryPage,
    ) -> Result<Vec<HistoryEntry>, Error> {
        self.enabled()?;
        valid_id(account)?;
        if !(1..=100).contains(&page.limit) {
            return Err(Refusal::InvalidPage.into());
        }
        let mut tx = self.pool.begin().await?;
        self.active(&mut tx, account).await?;
        let rows = sqlx::query("SELECT e.id, e.operation_id, o.kind, CASE WHEN e.account_id=o.account_id THEN o.counterparty_id ELSE o.account_id END AS counterparty, e.available_delta, e.reserved_delta, e.created_at FROM wallet_entries e JOIN wallet_operations o ON o.id=e.operation_id WHERE e.account_id=$1 AND ($2::uuid IS NULL OR e.id < $2) ORDER BY e.id DESC LIMIT $3")
            .bind(account).bind(page.before).bind(i64::from(page.limit)).fetch_all(&mut *tx).await?;
        let entries = rows
            .into_iter()
            .map(|row| {
                Ok(HistoryEntry {
                    counterparty_account_id: row.try_get("counterparty")?,
                    id: row.try_get("id")?,
                    operation_id: row.try_get("operation_id")?,
                    kind: row.try_get("kind")?,
                    available_delta: row.try_get("available_delta")?,
                    reserved_delta: row.try_get("reserved_delta")?,
                    created_at: row.try_get("created_at")?,
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()?;
        tx.commit().await?;
        Ok(entries)
    }
}
async fn receipt(
    tx: &mut Transaction<'_, Postgres>,
    key: Uuid,
    replayed: bool,
) -> Result<Receipt, Error> {
    let row = sqlx::query(
        "SELECT o.kind, o.account_id, o.counterparty_id, o.amount, o.created_at,
                MAX((to_jsonb(e)->>'entry_sequence')::bigint) AS sequence,
                to_regclass('wallet_receipt_cutover') IS NOT NULL AS has_cutover_table
         FROM wallet_operations o
         JOIN wallet_entries e ON e.account_id = o.account_id
            AND (e.operation_id = o.id OR e.operation_id IN (
                SELECT d.id FROM wallet_operations d
                WHERE d.kind = 'debt_settlement' AND d.reference_id = o.id
            ))
         WHERE o.id = $1 GROUP BY o.id",
    )
    .bind(key)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Refusal::ReservationMissing)?;
    let account: Uuid = row.try_get("account_id")?;
    let sequence: Option<i64> = row.try_get("sequence")?;
    // Entries of either historical coin_class count toward the one balance.
    let sums = if row.try_get::<bool, _>("has_cutover_table")? {
        // For a proven legacy operation, take a UUID prefix within the original
        // cohort. For later operations, the entire cohort is a sequence prefix.
        "WITH legacy AS (
             SELECT last_legacy_sequence FROM wallet_receipt_cutover
             WHERE $2::bigint BETWEEN 1 AND last_legacy_sequence
         )
         SELECT COALESCE(SUM(available_delta),0)::bigint, COALESCE(SUM(reserved_delta),0)::bigint
         FROM wallet_entries
         WHERE account_id = $1
           AND entry_sequence <= COALESCE((SELECT last_legacy_sequence FROM legacy), $2)
           AND (
               NOT EXISTS (SELECT 1 FROM legacy)
               OR (entry_sequence >= 1 AND id <= (
                   SELECT id FROM wallet_entries WHERE operation_id = $3 AND account_id = $1
                   ORDER BY id DESC LIMIT 1
               ))
           )"
    } else {
        // Upgrade harnesses also exercise the schemas before the cutover table
        // and before entry_sequence existed.
        "SELECT COALESCE(SUM(available_delta),0)::bigint, COALESCE(SUM(reserved_delta),0)::bigint
         FROM wallet_entries WHERE account_id = $1
           AND (($2::bigint IS NOT NULL AND (to_jsonb(wallet_entries)->>'entry_sequence')::bigint <= $2)
             OR ($2::bigint IS NULL AND id <= (
                 SELECT id FROM wallet_entries WHERE operation_id = $3 AND account_id = $1
                 ORDER BY id DESC LIMIT 1
             )))"
    };
    let (available, reserved): (i64, i64) = sqlx::query_as(sums)
        .bind(account)
        .bind(sequence)
        .bind(key)
        .fetch_one(&mut **tx)
        .await?;
    Ok(Receipt {
        operation_id: key,
        replayed,
        kind: row.try_get("kind")?,
        account_id: account,
        counterparty_account_id: row.try_get("counterparty_id")?,
        amount: row.try_get("amount")?,
        available_after: available,
        reserved_after: reserved,
        occurred_at: row.try_get("created_at")?,
    })
}
async fn receipt_with_maturity(
    tx: &mut Transaction<'_, Postgres>,
    key: Uuid,
    account: Uuid,
    replayed: bool,
) -> Result<Receipt, Error> {
    let Some(snapshot) = purchase_maturity_receipt_in(tx, key, account).await? else {
        return receipt(tx, key, replayed).await;
    };
    let row = sqlx::query(
        "SELECT kind,counterparty_id,amount,created_at FROM wallet_operations WHERE id=$1",
    )
    .bind(key)
    .fetch_one(&mut **tx)
    .await?;
    Ok(Receipt {
        operation_id: key,
        replayed,
        kind: row.try_get("kind")?,
        account_id: account,
        counterparty_account_id: row.try_get("counterparty_id")?,
        amount: row.try_get("amount")?,
        available_after: snapshot.available,
        reserved_after: snapshot.reserved,
        occurred_at: row.try_get("created_at")?,
    })
}

async fn same_account_reservation(db: &mut PgConnection, reservation: Uuid) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(reason='same-account-service',false) FROM wallet_operations WHERE id=$1",
    )
    .bind(reservation)
    .fetch_one(db)
    .await?)
}

fn valid_id(id: Uuid) -> Result<(), Error> {
    if id.is_nil() {
        return Err(Refusal::InvalidIdentifier.into());
    }
    Ok(())
}
fn valid_key(id: Uuid) -> Result<(), Error> {
    valid_id(id)?;
    if id.get_version_num() != 7 || id.get_variant() != uuid::Variant::RFC4122 {
        return Err(Refusal::InvalidIdentifier.into());
    }
    Ok(())
}
fn positive(amount: i64) -> Result<(), Error> {
    if amount <= 0 {
        return Err(Refusal::InvalidAmount.into());
    }
    Ok(())
}
/// Unwind affected Wallet-only service reservations under the payer lock.
/// A character service order already has a published Game command, so its
/// reservation stays in escrow until authoritative receipt reconciliation.
pub async fn unwind_purchase_reservations_in(
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
    purchase: Uuid,
) -> Result<(), Error> {
    let as_of = maturity::clock(tx).await?;
    unwind_service_reservations(tx, account, purchase, as_of).await
}

async fn purchase_reversal_target(
    tx: &mut Transaction<'_, Postgres>,
    key: Uuid,
    account: Uuid,
    as_of: time::OffsetDateTime,
) -> Result<Option<Uuid>, Error> {
    let recorded = sqlx::query_scalar(
        "SELECT order_id FROM coin_purchase_reversals WHERE id=$1 AND payer_account_id=$2",
    )
    .bind(key)
    .bind(account)
    .fetch_optional(&mut **tx)
    .await?;
    if recorded.is_some() {
        return Ok(recorded);
    }
    // The direct Wallet adjustment entry point also supports an intent already
    // marked reversed by its caller. Refuse ambiguous unrecorded reversals.
    let targets: Vec<Uuid> = sqlx::query_scalar(
        "SELECT l.purchase_id FROM wallet_purchase_lots l
         JOIN payment_intents i ON i.id=l.credit_operation_id
         WHERE l.account_id=$1 AND i.state IN ('refunded','chargeback')
           AND NOT EXISTS (SELECT FROM coin_purchase_reversals r WHERE r.order_id=l.purchase_id)
         LIMIT 2",
    )
    .bind(account)
    .fetch_all(&mut **tx)
    .await?;
    match targets.as_slice() {
        [] => Ok(None),
        [purchase] => {
            unwind_service_reservations(tx, account, *purchase, as_of).await?;
            Ok(Some(*purchase))
        }
        _ => Err(Refusal::TransferStateUnknown.into()),
    }
}

async fn unwind_service_reservations(
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
    purchase: Uuid,
    as_of: time::OffsetDateTime,
) -> Result<(), Error> {
    let holds: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT r.id,r.amount FROM wallet_lot_allocations a
         JOIN wallet_reservations r ON r.id=a.operation_id
         JOIN wallet_operations o ON o.id=r.id
         WHERE a.purchase_id=$1 AND r.account_id=$2 AND r.status='active'
           AND o.reason='same-account-service'
           AND NOT EXISTS (SELECT FROM character_service_orders s WHERE s.reservation_id=r.id)
         ORDER BY r.id FOR UPDATE OF r",
    )
    .bind(purchase)
    .bind(account)
    .fetch_all(&mut **tx)
    .await?;
    for (source, coins) in holds {
        let key = Uuid::now_v7();
        claim(
            tx,
            &Operation {
                key,
                kind: "release",
                account,
                counterparty: None,
                amount: coins,
                reference: Some(source),
                reason: None,
            },
        )
        .await?;
        let lots = maturity::disposition(tx, source, key, coins, as_of).await?;
        maturity::return_lots(tx, account, key, coins, -coins, lots, Some(purchase)).await?;
        sqlx::query(
            "UPDATE wallet_reservations SET status='released', updated_at=now() WHERE id=$1",
        )
        .bind(source)
        .execute(&mut **tx)
        .await?;
        maturity::snapshot(tx, key, account, Some(as_of)).await?;
    }
    Ok(())
}

pub(crate) async fn lock(tx: &mut PgConnection, account: Uuid) -> Result<(), Error> {
    // Creation also acquires a lock: callers order inserts as well as SELECTs.
    sqlx::query("INSERT INTO wallet_accounts (account_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(account)
        .fetch_one(&mut *tx)
        .await?;
    Ok(())
}
pub(crate) async fn balance(tx: &mut PgConnection, account: Uuid) -> Result<Balance, Error> {
    // One coin class: entries of either historical coin_class count.
    let (available, reserved): (i64, i64) = sqlx::query_as("SELECT COALESCE(SUM(available_delta),0)::bigint, COALESCE(SUM(reserved_delta),0)::bigint FROM wallet_entries WHERE account_id=$1")
        .bind(account).fetch_one(&mut *tx).await?;
    Balance::existing(available, reserved)
}
/// Every coin credit: the whole credit enters the balance, then pays the
/// account's outstanding coin debt first, in the same transaction under the
/// account lock the caller holds (owner decision 2026-11-14). A negative
/// adjustment is a debit and settles nothing.
pub(crate) async fn credit(
    tx: &mut PgConnection,
    key: Uuid,
    account: Uuid,
    amount: i64,
) -> Result<(), Error> {
    if amount <= 0 {
        return entry(tx, key, account, amount, 0).await;
    }
    credit_deltas(tx, key, account, amount, 0).await?;
    Ok(())
}

pub(crate) async fn credit_deltas(
    tx: &mut PgConnection,
    key: Uuid,
    account: Uuid,
    amount: i64,
    reserved: i64,
) -> Result<i64, Error> {
    let before = balance(tx, account).await?;
    if amount == 0 && reserved == 0 {
        return Ok(0);
    }
    // Gross credit and debt debit commit together. Validate their net effect.
    insert_entry(tx, key, account, amount, reserved).await?;
    let repaid = if amount > 0 {
        crate::debt::settle(tx, key, account, amount).await?
    } else {
        0
    };
    let after = before.apply(amount - repaid, reserved)?;
    let incoming = incoming_capacity_in(tx, account).await?;
    after.apply(incoming, 0)?;
    Ok(repaid)
}
pub(crate) async fn entry(
    tx: &mut PgConnection,
    key: Uuid,
    account: Uuid,
    available: i64,
    reserved: i64,
) -> Result<(), Error> {
    balance(tx, account).await?.apply(available, reserved)?;
    insert_entry(tx, key, account, available, reserved).await
}
pub(crate) async fn insert_entry(
    tx: &mut PgConnection,
    key: Uuid,
    account: Uuid,
    available: i64,
    reserved: i64,
) -> Result<(), Error> {
    sqlx::query("INSERT INTO wallet_entries (id,operation_id,account_id,available_delta,reserved_delta) VALUES ($1,$2,$3,$4,$5)")
        .bind(Uuid::now_v7()).bind(key).bind(account).bind(available).bind(reserved).execute(&mut *tx).await?;
    Ok(())
}

/// Unique INSERT serializes key reuse even across unrelated accounts. Rollback
/// removes a failed claim, so the original request can safely be retried.
async fn claim(tx: &mut Transaction<'_, Postgres>, op: &Operation<'_>) -> Result<bool, Error> {
    let inserted = sqlx::query("INSERT INTO wallet_operations (id, kind, account_id, counterparty_id, amount, reference_id, reason) VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING")
        .bind(op.key).bind(op.kind).bind(op.account).bind(op.counterparty).bind(op.amount).bind(op.reference).bind(op.reason)
        .execute(&mut **tx).await?.rows_affected();
    if inserted == 1 {
        return Ok(false);
    }
    if !replay_claim(tx, op).await? {
        return Err(sqlx::Error::RowNotFound.into());
    }
    Ok(true)
}

async fn replay_claim(
    tx: &mut Transaction<'_, Postgres>,
    op: &Operation<'_>,
) -> Result<bool, Error> {
    let same: Option<bool> = sqlx::query_scalar("SELECT kind=$2 AND account_id=$3 AND counterparty_id IS NOT DISTINCT FROM $4 AND amount=$5 AND reference_id IS NOT DISTINCT FROM $6 AND reason IS NOT DISTINCT FROM $7 FROM wallet_operations WHERE id=$1")
        .bind(op.key).bind(op.kind).bind(op.account).bind(op.counterparty).bind(op.amount).bind(op.reference).bind(op.reason)
        .fetch_optional(&mut **tx).await?;
    match same {
        Some(true) => Ok(true),
        Some(false) => Err(Refusal::IdempotencyConflict.into()),
        None => Ok(false),
    }
}

/// Read balance and its ledger revision together. The caller must authorize
/// the read before using this directly.
pub async fn read_snapshot_in(
    connection: &mut PgConnection,
    account: Uuid,
) -> Result<(Balance, i64), Error> {
    let (available, reserved, entries): (i64, i64, i64) = sqlx::query_as("SELECT COALESCE(SUM(available_delta),0)::bigint, COALESCE(SUM(reserved_delta),0)::bigint, COUNT(*)::bigint FROM wallet_entries WHERE account_id=$1")
        .bind(account).fetch_one(connection).await?;
    let balance = Balance::existing(available, reserved)?;
    Ok((balance, entries.checked_add(1).ok_or(Refusal::Overflow)?))
}

impl<A: AccountStateReader, B: TransferBlockCheck, H: AuditHook> Ledger<A, B, H> {
    /// Opt in only the caller-owned adjustment transaction to a purchase debit.
    /// Existing adjustment, transfer and reservation APIs keep their semantics.
    pub fn with_adjustment_kind(mut self, kind: AdjustmentKind) -> Self {
        self.adjustment_kind = kind;
        self
    }

    /// Read without creating a wallet row. The caller owns authorization and
    /// the transaction; account authority still has to be known.
    pub async fn read_balance_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
    ) -> Result<Balance, Error> {
        self.enabled()?;
        valid_id(account)?;
        self.known(tx, account).await?;
        balance(tx, account).await
    }

    /// Balance and wallet revision read by one statement, without creating a
    /// wallet row. The revision is 1 plus the count of the account's immutable
    /// entries, so it is positive and every committed ledger effect raises it.
    pub async fn snapshot_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
    ) -> Result<(Balance, i64), Error> {
        self.enabled()?;
        valid_id(account)?;
        self.known(tx, account).await?;
        read_snapshot_in(tx, account).await
    }

    /// Numeric wire cursor, independent of the existing UUID history API.
    /// Fetch one extra entry to determine whether an older page exists.
    pub async fn numeric_history_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        page: NumericHistoryPage,
    ) -> Result<Vec<NumericHistoryEntry>, Error> {
        self.enabled()?;
        valid_id(account)?;
        if !(1..=32).contains(&page.limit) {
            return Err(Refusal::InvalidPage.into());
        }
        self.known(tx, account).await?;
        let before = if page.before == 0 {
            None
        } else {
            i64::try_from(page.before).ok()
        };
        let rows = sqlx::query("SELECT e.entry_sequence,e.operation_id,o.kind,e.available_delta,e.reserved_delta,e.created_at FROM wallet_entries e JOIN wallet_operations o ON o.id=e.operation_id WHERE e.account_id=$1 AND ($2::bigint IS NULL OR e.entry_sequence<$2) ORDER BY e.entry_sequence DESC LIMIT $3")
            .bind(account).bind(before).bind(i64::from(page.limit)+1).fetch_all(&mut **tx).await?;
        rows.into_iter()
            .map(|row| {
                Ok(NumericHistoryEntry {
                    sequence: row.try_get("entry_sequence")?,
                    operation_id: row.try_get("operation_id")?,
                    kind: row.try_get("kind")?,
                    available_delta: row.try_get("available_delta")?,
                    reserved_delta: row.try_get("reserved_delta")?,
                    created_at: row.try_get("created_at")?,
                })
            })
            .collect()
    }
}

impl<A: AccountStateReader, B: TransferBlockCheck, H: AuditHook> Ledger<A, B, H> {
    async fn known(&self, connection: &mut PgConnection, account: Uuid) -> Result<(), Error> {
        if !matches!(
            self.accounts.state(connection, account).await,
            AccountState::Active | AccountState::Inactive
        ) {
            return Err(Refusal::AccountDenied.into());
        }
        Ok(())
    }
}

impl<A: AccountStateReader, B: TransferBlockCheck, H: AuditHook> Ledger<A, B, H> {
    fn validate_reservation(&self, key: Uuid, account: Uuid, amount: i64) -> Result<(), Error> {
        self.enabled()?;
        valid_key(key)?;
        valid_id(account)?;
        positive(amount)
    }

    /// Reserve in the caller transaction. Roll back the entire transaction on error.
    /// Reserve a same-account character service fee in the caller transaction.
    pub async fn reserve_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        key: Uuid,
        account: Uuid,
        amount: i64,
    ) -> Result<Receipt, Error> {
        self.validate_reservation(key, account, amount)?;
        self.active(tx, account).await?;
        lock(tx, account).await?;
        // Replays keep their original binding across an issuance flag change.
        let own_use = sqlx::query_scalar(
            "SELECT COALESCE(reason='same-account-service',false) FROM wallet_operations WHERE id=$1",
        )
        .bind(key)
        .fetch_optional(&mut **tx)
        .await?
        .unwrap_or(self.coin_maturity);
        let operation = Operation {
            key,
            kind: "reserve",
            account,
            counterparty: None,
            amount,
            reference: None,
            reason: own_use.then_some("same-account-service"),
        };
        if claim(tx, &operation).await? {
            return receipt(tx, key, true).await;
        }
        let spend = if own_use {
            crate::debt::check_spendable_balance_in(tx, account).await?;
            Spend::OwnUse
        } else {
            crate::debt::check_payer_in(tx, account).await?;
            Spend::Eligible
        };
        let as_of = maturity::clock_if(tx, self.coin_maturity).await?;
        maturity::allocate(tx, key, account, amount, spend, as_of).await?;
        entry(tx, key, account, -amount, amount).await?;
        sqlx::query("INSERT INTO wallet_reservations (id, account_id, amount) VALUES ($1,$2,$3)")
            .bind(key)
            .bind(account)
            .bind(amount)
            .execute(&mut **tx)
            .await?;
        maturity::snapshot(tx, key, account, as_of).await?;
        receipt(tx, key, false).await
    }
    /// Settle once in the caller transaction; capture and release are mutually exclusive.
    /// Roll back the entire transaction on error. The key binds the settlement payload.
    pub async fn settle_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        key: Uuid,
        account: Uuid,
        reservation: Uuid,
        capture: bool,
    ) -> Result<Receipt, Error> {
        self.settle_existing_in::<false>(tx, key, account, reservation, capture)
            .await
    }
    /// Trusted reconciliation of an existing reservation may settle a known inactive
    /// account. Unknown accounts still fail closed; this never authorizes new spending.
    pub async fn reconcile_reservation_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        key: Uuid,
        account: Uuid,
        reservation: Uuid,
        capture: bool,
    ) -> Result<Receipt, Error> {
        self.settle_existing_in::<true>(tx, key, account, reservation, capture)
            .await
    }
    async fn settle_existing_in<const RECONCILE: bool>(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        key: Uuid,
        account: Uuid,
        reservation: Uuid,
        capture: bool,
    ) -> Result<Receipt, Error> {
        self.enabled()?;
        valid_key(key)?;
        valid_id(account)?;
        valid_key(reservation)?;
        if RECONCILE {
            if !matches!(
                self.accounts.state(tx, account).await,
                AccountState::Active | AccountState::Inactive
            ) {
                return Err(Refusal::AccountDenied.into());
            }
        } else if capture {
            self.active(tx, account).await?;
        } else {
            Self::active_state(self.accounts.safe_return(tx, account).await)?;
        }
        lock(tx, account).await?;
        let row = sqlx::query("SELECT amount-COALESCE((to_jsonb(wallet_reservations)->>'consumed')::bigint,0) AS amount, status FROM wallet_reservations WHERE id=$1 AND account_id=$2 FOR UPDATE")
            .bind(reservation).bind(account).fetch_optional(&mut **tx).await?.ok_or(Refusal::ReservationMissing)?;
        let amount: i64 = row.try_get("amount")?;
        let status: String = row.try_get("status")?;
        let kind = if capture { "capture" } else { "release" };
        let operation = Operation {
            key,
            kind,
            account,
            counterparty: None,
            amount,
            reference: Some(reservation),
            reason: None,
        };
        if claim(tx, &operation).await? {
            return receipt(tx, key, true).await;
        }
        if status != "active" {
            return Err(Refusal::ReservationSettled.into());
        }
        let as_of = maturity::clock_if(tx, self.coin_maturity).await?;
        if capture && !RECONCILE && !same_account_reservation(tx, reservation).await? {
            crate::debt::check_reserved_payer_in(tx, account).await?;
        }
        if let Some(as_of) = as_of {
            if capture {
                maturity::disposition(tx, reservation, key, amount, as_of).await?;
                entry(tx, key, account, 0, -amount).await?;
            } else {
                maturity::restore(tx, account, key, reservation, amount, -amount, as_of).await?;
            }
        } else {
            entry(tx, key, account, if capture { 0 } else { amount }, -amount).await?;
        }
        sqlx::query("UPDATE wallet_reservations SET status=$2, updated_at=now() WHERE id=$1")
            .bind(reservation)
            .bind(if capture { "captured" } else { "released" })
            .execute(&mut **tx)
            .await?;
        maturity::snapshot(tx, key, account, as_of).await?;
        receipt(tx, key, false).await
    }
}

impl<A: AccountStateReader, B: TransferBlockCheck, H: AuditHook> Ledger<A, B, H> {
    /// Immutable committed result for reconciliation. None also covers in-flight work.
    pub async fn operation(&self, key: Uuid) -> Result<Option<Receipt>, Error> {
        self.enabled()?;
        valid_key(key)?;
        let mut tx = self.pool.begin().await?;
        let operation: Option<(Uuid, String)> =
            sqlx::query_as("SELECT account_id,kind FROM wallet_operations WHERE id=$1")
                .bind(key)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((account, kind)) = operation else {
            return Ok(None);
        };
        if kind == "release" {
            Self::active_state(self.accounts.safe_return(&mut tx, account).await)?;
        } else {
            self.active(&mut tx, account).await?;
        }
        let result = if self.coin_maturity {
            receipt_with_maturity(&mut tx, key, account, false).await?
        } else {
            receipt(&mut tx, key, false).await?
        };
        tx.commit().await?;
        Ok(Some(result))
    }
    /// Audited reward or staff credit to the one coin balance: spendable,
    /// reservable and transferable like a top-up. The actor, reason and the
    /// transactional audit adapter are required; replay does not repeat it.
    #[allow(clippy::too_many_arguments)]
    pub async fn grant(
        &self,
        key: Uuid,
        account: Uuid,
        amount: i64,
        actor: Uuid,
        reason: &str,
        kind: GrantKind,
    ) -> Result<Receipt, Error> {
        self.enabled()?;
        valid_key(key)?;
        valid_id(account)?;
        valid_id(actor)?;
        positive(amount)?;
        if reason.trim().is_empty() || reason.chars().count() > 1000 {
            return Err(Refusal::InvalidReason.into());
        }
        let mut tx = self.pool.begin().await?;
        self.active(&mut tx, account).await?;
        lock(&mut tx, account).await?;
        let op = Operation {
            key,
            kind: kind.name(),
            account,
            counterparty: None,
            amount,
            reference: Some(actor),
            reason: Some(reason),
        };
        let replayed = claim(&mut tx, &op).await?;
        if !replayed {
            let as_of = maturity::clock_if(&mut tx, self.coin_maturity).await?;
            let before = balance(&mut tx, account).await?;
            credit(&mut tx, key, account, amount).await?;
            let after = balance(&mut tx, account).await?;
            if !self
                .audit
                .adjustment(
                    &mut tx,
                    &AdjustmentAudit {
                        operation_id: key,
                        account_id: account,
                        actor_id: actor,
                        amount,
                        reason: reason.into(),
                        before,
                        after,
                    },
                )
                .await
            {
                return Err(Refusal::AuditDenied.into());
            }
            maturity::snapshot(&mut tx, key, account, as_of).await?;
        }
        let result = receipt(&mut tx, key, replayed).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub(crate) fn market_maturity_enabled(&self) -> bool {
        self.coin_maturity
    }

    /// SELL price is part of the operation binding; gold remains Game-owned.
    /// A reservation without a price uses the same eligible funding order.
    pub async fn reserve_offer(
        &self,
        key: Uuid,
        account: Uuid,
        amount: i64,
        gold_price: impl Into<Option<i64>>,
    ) -> Result<Receipt, Error> {
        self.enabled()?;
        valid_key(key)?;
        valid_id(account)?;
        positive(amount)?;
        let gold_price = gold_price.into();
        if let Some(price) = gold_price {
            positive(price)?;
        }
        let reason = gold_price.map(|price| format!("gold-price:{price}"));
        let mut tx = self.pool.begin().await?;
        self.active(&mut tx, account).await?;
        lock(&mut tx, account).await?;
        let replayed = claim(
            &mut tx,
            &Operation {
                key,
                kind: "reserve",
                account,
                counterparty: None,
                amount,
                reference: None,
                reason: reason.as_deref(),
            },
        )
        .await?;
        if gold_price.is_some() {
            self.allowed(&mut tx, account).await?;
        }
        if !replayed {
            crate::debt::check_payer_in(&mut tx, account).await?;
            let as_of = maturity::clock_if(&mut tx, self.coin_maturity).await?;
            maturity::allocate(&mut tx, key, account, amount, Spend::Eligible, as_of).await?;
            entry(&mut tx, key, account, -amount, amount).await?;
            maturity::snapshot(&mut tx, key, account, as_of).await?;
            sqlx::query("INSERT INTO wallet_reservations (id,account_id,amount) VALUES ($1,$2,$3)")
                .bind(key)
                .bind(account)
                .bind(amount)
                .execute(&mut *tx)
                .await?;
        }
        let result = receipt(&mut tx, key, replayed).await?;
        tx.commit().await?;
        Ok(result)
    }
    /// Atomic partial capture and buyer credit. All wallet rows lock in UUID order.
    pub async fn settle(
        &self,
        trade: Uuid,
        reservation: Uuid,
        buyer: Uuid,
        amount: i64,
    ) -> Result<Receipt, Error> {
        self.enabled()?;
        valid_key(trade)?;
        valid_key(reservation)?;
        valid_id(buyer)?;
        positive(amount)?;
        let mut tx = self.pool.begin().await?;
        // Resolve an existing key before the reservation lookup: changing a
        // used trade to a nonexistent reservation is still a payload conflict.
        let prior = sqlx::query("SELECT account_id,COALESCE(kind='settlement' AND reference_id=$2 AND counterparty_id=$3 AND amount=$4,false) AS same FROM wallet_operations WHERE id=$1")
            .bind(trade).bind(reservation).bind(buyer).bind(amount).fetch_optional(&mut *tx).await?;
        let seller: Uuid = if let Some(prior) = prior {
            if !prior.try_get::<bool, _>("same")? {
                return Err(Refusal::IdempotencyConflict.into());
            }
            prior.try_get("account_id")?
        } else {
            sqlx::query_scalar("SELECT account_id FROM wallet_reservations WHERE id=$1")
                .bind(reservation)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Refusal::ReservationMissing)?
        };
        if seller == buyer {
            return Err(Refusal::SameAccount.into());
        }
        for account in lock_order(seller, buyer) {
            self.active(&mut tx, account).await?;
        }
        for account in lock_order(seller, buyer) {
            lock(&mut tx, account).await?;
        }
        let replayed = claim(
            &mut tx,
            &Operation {
                key: trade,
                kind: "settlement",
                account: seller,
                counterparty: Some(buyer),
                amount,
                reference: Some(reservation),
                reason: None,
            },
        )
        .await?;
        self.allowed(&mut tx, seller).await?;
        self.allowed(&mut tx, buyer).await?;
        if !replayed {
            crate::debt::check_payer_in(&mut tx, seller).await?;
            let row = sqlx::query("SELECT amount-consumed AS remaining,status FROM wallet_reservations WHERE id=$1 FOR UPDATE").bind(reservation).fetch_one(&mut *tx).await?;
            let remaining: i64 = row.try_get("remaining")?;
            let status: String = row.try_get("status")?;
            if status != "active" || amount > remaining {
                return Err(Refusal::InsufficientFunds.into());
            }
            if same_account_reservation(&mut tx, reservation).await? {
                return Err(Refusal::ReservationMissing.into());
            }
            let as_of = maturity::clock_if(&mut tx, self.coin_maturity).await?;
            if let Some(as_of) = as_of {
                maturity::disposition(&mut tx, reservation, trade, amount, as_of).await?;
            }
            entry(&mut tx, trade, seller, 0, -amount).await?;
            credit(&mut tx, trade, buyer, amount).await?;
            sqlx::query("UPDATE wallet_reservations SET consumed=consumed+$2,status=CASE WHEN consumed+$2=amount THEN 'captured' ELSE 'active' END,updated_at=now() WHERE id=$1").bind(reservation).bind(amount).execute(&mut *tx).await?;
            maturity::snapshot(&mut tx, trade, seller, as_of).await?;
            maturity::snapshot(&mut tx, trade, buyer, as_of).await?;
        }
        let result = receipt(&mut tx, trade, replayed).await?;
        tx.commit().await?;
        Ok(result)
    }
}

impl<A: AccountStateReader, B: TransferBlockCheck, H: AuditHook> Ledger<A, B, H> {
    /// Wire preflight distinguishes absent identity from inactive and unavailable
    /// authority. Every mutation repeats authorization in its own transaction.
    pub async fn coin_account(&self, account: Uuid) -> Result<(), Error> {
        self.coin_account_preflight(account, false).await
    }
    /// Existing holds may return to suspended holders; missing identities still
    /// receive the ordinary wire refusal before the transactional ownership check.
    pub async fn coin_return_account(&self, account: Uuid) -> Result<(), Error> {
        self.coin_account_preflight(account, true).await
    }
    async fn coin_account_preflight(&self, account: Uuid, safe_return: bool) -> Result<(), Error> {
        self.enabled()?;
        valid_id(account)?;
        let mut tx = self.pool.begin().await?;
        let result = match self.accounts.state(&mut tx, account).await {
            AccountState::Active => Ok(()),
            AccountState::Inactive if safe_return => {
                Self::active_state(self.accounts.safe_return(&mut tx, account).await)
            }
            AccountState::Inactive => Err(Refusal::AccountDenied.into()),
            AccountState::Unknown => Err(Refusal::UnknownAccount.into()),
            AccountState::Unavailable => Err(Refusal::TransferStateUnknown.into()),
        };
        tx.commit().await?;
        result
    }
}

/// Capacity promised to irreversible incoming payouts. Caller holds the wallet
/// row lock, as do all credits and reservation writers.
pub async fn incoming_capacity_in(db: &mut PgConnection, account: Uuid) -> Result<i64, Error> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(sum(amount),0)::bigint FROM wallet_incoming_capacity WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(db)
    .await?)
}

/// Project incoming capacity under the wallet lock, including a proposed
/// browser checkout. A succeeded checkout promises its package until delivery
/// claims the intent's top_up operation. Refunds before delivery end the promise.
/// All pending packages share the debt that is still available to repay.
pub async fn incoming_capacity_with_topup_in(
    db: &mut PgConnection,
    account: Uuid,
    proposed_coins: i64,
) -> Result<i64, Error> {
    if proposed_coins < 0 {
        return Err(Refusal::InvalidAmount.into());
    }
    let repayable: i64 = crate::debt::repayable_debts(db, account, proposed_coins)
        .await?
        .iter()
        .map(|(_, _, owed)| owed)
        .sum();
    Ok(sqlx::query_scalar(
        "WITH packages AS (
            SELECT COALESCE(sum(t.coins), 0) + $2::bigint AS gross
            FROM store_web_topups t
            JOIN payment_intents i ON i.id=COALESCE(t.payment_intent_id,t.intended_payment_intent_id) AND i.account_id=t.account_id
            WHERE t.account_id=$1 AND i.state='succeeded'
              AND NOT EXISTS (SELECT 1 FROM wallet_operations w
                              WHERE w.id=i.id AND w.account_id=t.account_id AND w.kind='top_up')
        )
        SELECT ((SELECT COALESCE(sum(amount), 0) FROM wallet_incoming_capacity WHERE account_id=$1)
                + CASE WHEN gross > 0 THEN GREATEST(0, gross - $3::bigint) ELSE 0 END)::bigint
        FROM packages",
    )
    .bind(account)
    .bind(proposed_coins)
    .bind(repayable)
    .fetch_one(db)
    .await?)
}

/// Reserve the gross payout conservatively: competing debt repayments cannot
/// increase this obligation's eventual balance effect beyond the promise.
pub async fn reserve_incoming_in(
    db: &mut PgConnection,
    id: Uuid,
    account: Uuid,
    amount: i64,
) -> Result<(), Error> {
    if amount <= 0 {
        return Err(Refusal::InvalidAmount.into());
    }
    let incoming = incoming_capacity_in(db, account).await?;
    balance(db, account)
        .await?
        .apply(incoming, 0)?
        .apply(amount, 0)?;
    sqlx::query("INSERT INTO wallet_incoming_capacity(id,account_id,amount) VALUES($1,$2,$3)")
        .bind(id)
        .bind(account)
        .bind(amount)
        .execute(db)
        .await?;
    Ok(())
}

/// Resolve the immutable parties to a completed transfer for staff authorization.
pub async fn transfer_parties_in(
    db: &mut PgConnection,
    transfer: Uuid,
) -> Result<(Uuid, Uuid, i64), Error> {
    valid_key(transfer)?;
    sqlx::query_as("SELECT sender_id,recipient_id,amount FROM wallet_transfers WHERE id=$1")
        .bind(transfer)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| Refusal::TransferMissing.into())
}

/// Reverse a completed transfer in the caller's staff authorization transaction.
/// The sender receives the full amount. Any shortfall joins the recipient's
/// existing coin debt. As with other staff mutations, roll back on error.
pub async fn reverse_transfer_in(
    tx: &mut Transaction<'_, Postgres>,
    key: Uuid,
    transfer: Uuid,
    actor: Uuid,
    reason: &str,
) -> Result<Receipt, Error> {
    valid_key(key)?;
    valid_id(actor)?;
    let reason = reason.trim();
    if !(1..=1000).contains(&reason.chars().count()) {
        return Err(Refusal::InvalidReason.into());
    }
    let (sender, recipient, amount) = transfer_parties_in(tx, transfer).await?;
    for account in lock_order(sender, recipient) {
        lock(tx, account).await?;
    }
    let existing: Option<(Uuid, Uuid)> =
        sqlx::query_as("SELECT id,actor_id FROM wallet_transfer_reversals WHERE transfer_id=$1")
            .bind(transfer)
            .fetch_optional(&mut **tx)
            .await?;
    if existing.is_some_and(|binding| binding != (key, actor)) {
        return Err(Refusal::IdempotencyConflict.into());
    }
    let replayed = claim(
        tx,
        &Operation {
            key,
            kind: "transfer_reversal",
            account: sender,
            counterparty: Some(recipient),
            amount,
            reference: Some(transfer),
            reason: Some(reason),
        },
    )
    .await?;
    if !replayed {
        let as_of = maturity::clock_if(tx, coin_maturity_enabled()).await?;
        let debited = balance(tx, recipient).await?.available.min(amount);
        if debited > 0 {
            maturity::allocate(tx, key, recipient, debited, Spend::OwnUse, as_of).await?;
            entry(tx, key, recipient, -debited, 0).await?;
        }
        if let Some(as_of) = as_of {
            maturity::restore(tx, sender, key, transfer, amount, 0, as_of).await?;
        } else {
            credit(tx, key, sender, amount).await?;
        }
        maturity::snapshot(tx, key, sender, as_of).await?;
        maturity::snapshot(tx, key, recipient, as_of).await?;
        sqlx::query("INSERT INTO wallet_transfer_reversals(id,transfer_id,actor_id,debited) VALUES ($1,$2,$3,$4)")
            .bind(key).bind(transfer).bind(actor).bind(debited).execute(&mut **tx).await?;
        sqlx::query(
            "INSERT INTO audit_log (actor,action,target,before,after,request_id)
             VALUES ($1,'wallet.transfer_reversed',$2::uuid::text,'null',
                jsonb_build_object('reason',$3::text,'sender',$4::uuid,'recipient',$5::uuid,
                                   'amount',$6::bigint,'debited',$7::bigint,'debt',$6-$7),$8)",
        )
        .bind(actor)
        .bind(transfer)
        .bind(reason)
        .bind(sender)
        .bind(recipient)
        .bind(amount)
        .bind(debited)
        .bind(key)
        .execute(&mut **tx)
        .await?;
    }
    if maturity::clock_if(tx, coin_maturity_enabled())
        .await?
        .is_some()
    {
        receipt_with_maturity(tx, key, sender, replayed).await
    } else {
        receipt(tx, key, replayed).await
    }
}

/// Consume one Bazaar bid hold (reservation ID, buyer) into the internal house
/// sink. The caller owns the auction transaction and locks the trading parties
/// before calling. A house credit has no player account or spending path.
pub async fn forfeit_reservation_to_house_in(
    db: &mut PgConnection,
    op_key: Uuid,
    reservation: (Uuid, Uuid),
    reason: &str,
) -> Result<i64, Error> {
    use sqlx::Acquire;

    let (hold, buyer) = reservation;
    valid_id(op_key)?;
    valid_id(hold)?;
    valid_id(buyer)?;
    if !(1..=1000).contains(&reason.trim().chars().count()) {
        return Err(Refusal::InvalidReason.into());
    }
    let mut tx = db.begin().await?;
    lock(&mut tx, buyer).await?;
    let (held, settlement, completed): (i64, Option<Uuid>, bool) = sqlx::query_as(
        "SELECT amount,settlement_id,completed FROM bazaar_coin_holds
         WHERE id=$1 AND account_id=$2 FOR UPDATE",
    )
    .bind(hold)
    .bind(buyer)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Refusal::ReservationMissing)?;
    let house = Uuid::nil();
    let replay_amount: Option<i64> =
        sqlx::query_scalar("SELECT amount FROM wallet_operations WHERE id=$1")
            .bind(op_key)
            .fetch_optional(&mut *tx)
            .await?;
    let operation = Operation {
        key: op_key,
        kind: "capture",
        account: buyer,
        counterparty: Some(house),
        amount: if completed && held == 0 {
            replay_amount.unwrap_or(0)
        } else {
            held
        },
        reference: Some(hold),
        reason: Some(reason),
    };
    if replay_claim(&mut tx, &operation).await? {
        tx.commit().await?;
        return Ok(operation.amount);
    }
    if completed || settlement.is_some() || held == 0 {
        return Err(Refusal::ReservationSettled.into());
    }
    // No other Wallet operation locks the house. Serialize credits to it
    // after locking the buyer. The house is outside the player balance cap.
    lock(&mut tx, house).await?;
    if !claim(&mut tx, &operation).await? {
        entry(&mut tx, op_key, buyer, 0, -held).await?;
        insert_entry(&mut tx, op_key, house, held, 0).await?;
        sqlx::query(
            "UPDATE bazaar_coin_holds SET amount=0,completed=true WHERE id=$1 AND account_id=$2",
        )
        .bind(hold)
        .bind(buyer)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             VALUES (NULL,'wallet.reservation_forfeited',$1::uuid::text,'null',
                     jsonb_build_object('buyer',$2::uuid,'house',$3::uuid,
                                        'amount',$4::bigint,'reason',$5::text),$6)",
        )
        .bind(hold)
        .bind(buyer)
        .bind(house)
        .bind(held)
        .bind(reason)
        .bind(op_key)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(held)
}

/// Credit the original listing deposit and consume its incoming capacity in
/// the caller's transaction. The debit identifies the seller on both the first
/// request and an exact replay, even after the capacity row is gone.
pub async fn refund_listing_deposit_in(
    db: &mut PgConnection,
    op_key: Uuid,
    capacity_reservation: Uuid,
    amount: i64,
) -> Result<(), Error> {
    use sqlx::Acquire;

    valid_id(op_key)?;
    valid_id(capacity_reservation)?;
    positive(amount)?;
    let mut tx = db.begin().await?;
    let (seller, debit): (Uuid, i64) = sqlx::query_as(
        "SELECT account_id,amount FROM wallet_operations
         WHERE id=$1 AND reference_id=$1 AND kind='adjustment' AND reason='bazaar-listing-deposit'",
    )
    .bind(capacity_reservation)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Refusal::ReservationMissing)?;
    lock(&mut tx, seller).await?;
    let operation = Operation {
        key: op_key,
        kind: "adjustment",
        account: seller,
        counterparty: None,
        amount,
        reference: Some(capacity_reservation),
        reason: Some("bazaar-listing-deposit-refund"),
    };
    if !claim(&mut tx, &operation).await? {
        if debit != -amount {
            return Err(Refusal::InvalidAmount.into());
        }
        let consumed = sqlx::query(
            "DELETE FROM wallet_incoming_capacity WHERE id=$1 AND account_id=$2 AND amount=$3",
        )
        .bind(capacity_reservation)
        .bind(seller)
        .bind(amount)
        .execute(&mut *tx)
        .await?;
        if consumed.rows_affected() != 1 {
            return Err(Refusal::ReservationMissing.into());
        }
        credit(&mut tx, op_key, seller, amount).await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod bazaar_disposition_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};

    async fn database() -> Option<(PgPool, PgPool, String)> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIP PostgreSQL Wallet Bazaar dispositions: PORTAL_TEST_DATABASE_URL unset");
            return None;
        };
        let admin = PgPool::connect(&url).await.unwrap();
        let schema = format!("wallet_bazaar_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .after_connect(move |db, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(db)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        oteryn_db::migrate(&pool).await.unwrap();
        Some((pool, admin, schema))
    }

    async fn cleanup(pool: PgPool, admin: PgPool, schema: String) {
        pool.close().await;
        sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await
            .unwrap();
    }

    async fn seed(db: &mut PgConnection, account: Uuid, amount: i64) {
        lock(db, account).await.unwrap();
        let operation = Uuid::now_v7();
        sqlx::query("INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'adjustment',$2,$3)")
            .bind(operation).bind(account).bind(amount).execute(&mut *db).await.unwrap();
        entry(db, operation, account, amount, 0).await.unwrap();
    }

    #[tokio::test]
    async fn bazaar_house_forfeit_replay_binding_and_conservation() {
        let Some((pool, admin, schema)) = database().await else {
            return;
        };
        let (buyer, hold, key) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let mut tx = pool.begin().await.unwrap();
        seed(&mut tx, buyer, 20).await;
        let reserve = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id)
             VALUES($1,'reserve',$2,13,$3)",
        )
        .bind(reserve)
        .bind(buyer)
        .bind(hold)
        .execute(&mut *tx)
        .await
        .unwrap();
        entry(&mut tx, reserve, buyer, -13, 13).await.unwrap();
        sqlx::query("INSERT INTO bazaar_coin_holds(id,account_id,amount) VALUES($1,$2,13)")
            .bind(hold)
            .bind(buyer)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        for _ in 0..2 {
            let mut tx = pool.begin().await.unwrap();
            assert_eq!(
                forfeit_reservation_to_house_in(&mut tx, key, (hold, buyer), "fixture nonpayment")
                    .await
                    .unwrap(),
                13
            );
            tx.commit().await.unwrap();
        }
        let mut tx = pool.begin().await.unwrap();
        assert!(matches!(
            forfeit_reservation_to_house_in(&mut tx, key, (hold, buyer), "other reason").await,
            Err(Error::Refused(Refusal::IdempotencyConflict))
        ));
        assert!(matches!(
            forfeit_reservation_to_house_in(
                &mut tx,
                Uuid::now_v7(),
                (hold, buyer),
                "fixture nonpayment"
            )
            .await,
            Err(Error::Refused(Refusal::ReservationSettled))
        ));
        tx.rollback().await.unwrap();
        let entries: Vec<(Uuid, i64, i64)> = sqlx::query_as(
            "SELECT account_id,available_delta,reserved_delta FROM wallet_entries
             WHERE operation_id=$1 ORDER BY account_id",
        )
        .bind(key)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(entries, [(Uuid::nil(), 13, 0), (buyer, 0, -13)]);
        let binding: (Uuid, String, i64) = sqlx::query_as(
            "SELECT counterparty_id,reason,amount FROM wallet_operations WHERE id=$1",
        )
        .bind(key)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(binding, (Uuid::nil(), "fixture nonpayment".into(), 13));
        let audit: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='wallet.reservation_forfeited'",
        ).bind(key).fetch_one(&pool).await.unwrap();
        assert_eq!(audit, 1);
        cleanup(pool, admin, schema).await;
    }

    #[tokio::test]
    async fn bazaar_listing_deposit_refund_replay_binding_and_conservation() {
        let Some((pool, admin, schema)) = database().await else {
            return;
        };
        let (seller, capacity, key) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let mut tx = pool.begin().await.unwrap();
        seed(&mut tx, seller, 100).await;
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
             VALUES($1,'adjustment',$2,-50,$1,'bazaar-listing-deposit')",
        )
        .bind(capacity)
        .bind(seller)
        .execute(&mut *tx)
        .await
        .unwrap();
        entry(&mut tx, capacity, seller, -50, 0).await.unwrap();
        reserve_incoming_in(&mut tx, capacity, seller, 50)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        for _ in 0..2 {
            let mut tx = pool.begin().await.unwrap();
            refund_listing_deposit_in(&mut tx, key, capacity, 50)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        let mut tx = pool.begin().await.unwrap();
        assert!(matches!(
            refund_listing_deposit_in(&mut tx, key, capacity, 49).await,
            Err(Error::Refused(Refusal::IdempotencyConflict))
        ));
        assert!(matches!(
            refund_listing_deposit_in(&mut tx, Uuid::now_v7(), capacity, 50).await,
            Err(Error::Refused(Refusal::ReservationMissing))
        ));
        assert_eq!(
            balance(&mut tx, seller).await.unwrap(),
            Balance {
                available: 100,
                reserved: 0
            }
        );
        assert_eq!(incoming_capacity_in(&mut tx, seller).await.unwrap(), 0);
        tx.rollback().await.unwrap();
        let refund_entries: Vec<i64> = sqlx::query_scalar(
            "SELECT available_delta FROM wallet_entries WHERE operation_id=$1 AND account_id=$2",
        )
        .bind(key)
        .bind(seller)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(refund_entries, [50]);
        cleanup(pool, admin, schema).await;
    }
}
