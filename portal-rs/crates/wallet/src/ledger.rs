use crate::{
    maturity::{self, Spend},
    *,
};
use axum::{Router, http::StatusCode, response::Response};
use oteryn_internal_api::{
    canonical::{self, Value},
    coins_v2::{self as v2, Call, Mutation, Route, object, text},
    guard::IdentityMap,
};
use sqlx::{PgConnection, PgPool, Postgres, Row, Transaction};
use std::sync::Arc;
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
    legacy_coin_wire: bool,
    coin_wire_mutation: Option<Arc<CoinWireMutation>>,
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
/// Browser authorization supplied by the caller and checked on the ledger transaction.
pub trait TransferSession: Sync {
    fn live_in<'a>(
        &'a self,
        tx: &'a mut PgConnection,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, sqlx::Error>> + Send + 'a>>;
}

enum TransferChannel<'a> {
    Other,
    Legacy(&'a Call),
    Browser,
    AuthorizedBrowser {
        binding: &'a op_auth::Binding<'a>,
        session: &'a [u8],
    },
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
            legacy_coin_wire: coins_v2_enabled() || coin_maturity_enabled(),
            coin_wire_mutation: None,
        }
    }
    /// Set the deployment's maturity flag explicitly when configuration is injected.
    pub fn with_coin_maturity(mut self, enabled: bool) -> Self {
        self.coin_maturity = enabled;
        self
    }

    /// Set the wire cutover policy explicitly when configuration is injected.
    pub fn with_coin_wire_v2_required(mut self, required: bool) -> Self {
        self.legacy_coin_wire = required;
        self
    }

    pub fn is_enabled(&self) -> bool {
        self.flags.enabled
    }

    fn enabled(&self) -> Result<(), Error> {
        if !self.is_enabled() {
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
        self.transfer_inner(key, sender, recipient, amount, TransferChannel::Other, None)
            .await
    }

    pub(crate) async fn transfer_legacy(
        &self,
        key: Uuid,
        sender: Uuid,
        recipient: Uuid,
        amount: i64,
        call: &Call,
    ) -> Result<Receipt, Error> {
        self.transfer_inner(
            key,
            sender,
            recipient,
            amount,
            TransferChannel::Legacy(call),
            None,
        )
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
        self.transfer_inner(
            key,
            sender,
            recipient,
            amount,
            TransferChannel::Browser,
            None,
        )
        .await
    }

    pub async fn browser_transfer_for_session(
        &self,
        key: Uuid,
        sender: Uuid,
        recipient: Uuid,
        amount: i64,
        session: &dyn TransferSession,
    ) -> Result<Receipt, Error> {
        self.transfer_inner(
            key,
            sender,
            recipient,
            amount,
            TransferChannel::Browser,
            Some(session),
        )
        .await
    }

    pub async fn authorized_browser_transfer(
        &self,
        binding: &op_auth::Binding<'_>,
        session: &[u8],
    ) -> Result<Receipt, Error> {
        self.authorized_browser_transfer_for_session(binding, session, None)
            .await
    }

    pub async fn authorized_browser_transfer_for_session(
        &self,
        binding: &op_auth::Binding<'_>,
        session: &[u8],
        live_session: Option<&dyn TransferSession>,
    ) -> Result<Receipt, Error> {
        if !matches!(binding.effect, op_auth::Effect::BrowserTransfer)
            || !binding.context.is_empty()
            || session.len() != 32
        {
            return Err(Refusal::InvalidIdentifier.into());
        }
        self.transfer_inner(
            binding.operation,
            binding.sender,
            binding.recipient,
            binding.amount,
            TransferChannel::AuthorizedBrowser { binding, session },
            live_session,
        )
        .await
    }

    async fn transfer_inner(
        &self,
        key: Uuid,
        sender: Uuid,
        recipient: Uuid,
        amount: i64,
        channel: TransferChannel<'_>,
        live_session: Option<&dyn TransferSession>,
    ) -> Result<Receipt, Error> {
        self.enabled()?;
        let wire = self.coin_wire_mutation.as_deref();
        valid_key(key)?;
        valid_id(sender)?;
        valid_id(recipient)?;
        positive(amount)?;
        if sender == recipient {
            return Err(Refusal::SameAccount.into());
        }
        let mut tx = self.pool.begin().await?;
        let legacy = match channel {
            TransferChannel::Legacy(call) => Some(call),
            _ => None,
        };
        native_intent::lock_operation_in(&mut tx, key).await?;
        market_inventory::reject_non_settlement_claim(&mut tx, key, false).await?;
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
        let browser = matches!(
            channel,
            TransferChannel::Browser | TransferChannel::AuthorizedBrowser { .. }
        );
        if browser {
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
        self.check_wire_claim(&mut tx, key, replayed, !browser, wire, legacy)
            .await?;
        if !replayed {
            market_inventory::check_account(&mut tx, sender).await?;
            market_inventory::check_account(&mut tx, recipient).await?;
            if browser {
                outgoing::check_browser_transfer(&mut tx, sender, amount, self.coin_maturity)
                    .await?;
                crate::debt::check_spendable_balance_in(&mut tx, sender).await?;
            } else {
                check_wire_recovery(&mut tx, key, sender, Some(amount), wire).await?;
                crate::debt::check_payer_in(&mut tx, sender).await?;
            }
        }
        self.allowed(&mut tx, sender).await?;
        self.allowed(&mut tx, recipient).await?;
        if replayed {
            if let TransferChannel::AuthorizedBrowser { session, .. } = channel {
                op_auth::require_browser_session(&mut tx, sender, session).await?;
            }
            let result = receipt(&mut tx, key, true).await?;
            if let Some(session) = live_session
                && !session.live_in(&mut tx).await?
            {
                tx.rollback().await?;
                return Err(Refusal::AccountDenied.into());
            }
            tx.commit().await?;
            return Ok(result);
        }
        match channel {
            TransferChannel::AuthorizedBrowser { binding, session } => {
                op_auth::approved_browser_on(&mut tx, binding, session).await?;
            }
            TransferChannel::Browser => {
                op_auth::require_no_browser_proof(&mut tx, key).await?;
            }
            TransferChannel::Other if wire.is_some() => {
                op_auth::require_no_browser_proof(&mut tx, key).await?;
            }
            TransferChannel::Other | TransferChannel::Legacy(_) => {}
        }
        let as_of = maturity::clock_if(&mut tx, self.coin_maturity).await?;
        // The insert consumes the locked proof and checks its live session and
        // generation. A later debit refusal rolls that consumption back.
        let inserted = sqlx::query("INSERT INTO wallet_transfers (id, sender_id, recipient_id, amount) VALUES ($1,$2,$3,$4)")
            .bind(key).bind(sender).bind(recipient).bind(amount).execute(&mut *tx).await;
        match inserted {
            Err(error)
                if browser
                    && error.as_database_error().and_then(|e| e.code()).as_deref()
                        == Some("PWA01") =>
            {
                return Err(Refusal::TransferStateUnknown.into());
            }
            result => {
                result?;
            }
        }
        let allocation =
            maturity::allocate(&mut tx, key, sender, amount, Spend::Eligible, as_of).await;
        check_wire_maturity_refusal(&mut tx, key, sender, wire, &allocation).await?;
        allocation?;
        consume_coin_proof(&mut tx, wire, key, sender).await?;
        entry(&mut tx, key, sender, -amount, 0).await?;
        credit(&mut tx, key, recipient, amount).await?;
        maturity::snapshot(&mut tx, key, sender, as_of).await?;
        maturity::snapshot(&mut tx, key, recipient, as_of).await?;
        self.commit_wire_receipt(&mut tx, key, sender, wire, legacy)
            .await?;
        if wire.is_some() {
            notice_outgoing(&mut tx, key).await?;
        }
        let result = receipt(&mut tx, key, false).await?;
        if let Some(session) = live_session
            && !session.live_in(&mut tx).await?
        {
            tx.rollback().await?;
            return Err(Refusal::AccountDenied.into());
        }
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
        native_intent::lock_operation_in(&mut tx, key).await?;
        market_inventory::reject_non_settlement_claim(&mut tx, key, false).await?;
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
        if self.adjustment_kind.is_top_up()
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
        if self.adjustment_kind.is_top_up() && replay_claim(tx, &operation).await? {
            return receipt(tx, key, true).await;
        }
        self.active(tx, account).await?;
        lock(tx, account).await?;
        if claim(tx, &operation).await? {
            return receipt(tx, key, true).await;
        }
        if self.adjustment_kind.is_purchase() {
            crate::debt::check_spendable_balance_in(tx, account).await?;
            outgoing::check_provider_loss(tx, account).await?;
        }
        // The paid-credit caller records its lot and snapshot after this credit.
        let as_of = if self.adjustment_kind.is_top_up() {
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
                    let native_store: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT FROM wallet_coin_wire_intents WHERE operation_id=$1
                           AND account_id=$2 AND route='store/purchases' AND consumed_at IS NOT NULL)",
                    )
                    .bind(key)
                    .bind(account)
                    .fetch_one(&mut **tx)
                    .await?;
                    if !native_store {
                        op_auth::consume_store_grant_in(tx, key, account, -amount).await?;
                    }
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
        if self.adjustment_kind == AdjustmentKind::BrowserTopUp
            || (self.adjustment_kind == AdjustmentKind::TopUp
                && is_paid_browser_topup(tx, key, account, amount).await?)
        {
            // Older captures may together exceed the ceiling. Deliver a paid
            // checkout only if it fits after the reserved payouts. The caller
            // can refund any checkout that cannot be delivered.
            apply_credit(tx, key, account, amount, 0, true, true).await?;
        } else {
            credit(tx, key, account, amount).await?;
        }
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
        refund_debit(
            tx,
            &Operation {
                key,
                kind: "adjustment",
                account,
                counterparty: None,
                amount,
                reference: Some(source),
                reason: Some("allocation-refund"),
            },
            source,
            &[
                "store_purchase",
                "pass_purchase",
                "card_set_purchase",
                "capture",
            ],
        )
        .await
    }

    /// The operation key is also the reservation ID.
    pub async fn reserve(&self, key: Uuid, account: Uuid, amount: i64) -> Result<Receipt, Error> {
        self.reserve_offer(key, account, amount, None).await
    }
    pub async fn release(
        &self,
        key: Uuid,
        account: Uuid,
        reservation: Uuid,
    ) -> Result<Receipt, Error> {
        self.release_wire(key, account, reservation, None).await
    }

    pub(crate) async fn release_wire(
        &self,
        key: Uuid,
        account: Uuid,
        reservation: Uuid,
        legacy: Option<&Call>,
    ) -> Result<Receipt, Error> {
        self.finish_reservation(key, account, reservation, false, legacy)
            .await
    }

    /// Consume a reservation in full; capture and release are mutually exclusive.
    pub async fn capture(
        &self,
        key: Uuid,
        account: Uuid,
        reservation: Uuid,
    ) -> Result<Receipt, Error> {
        self.finish_reservation(key, account, reservation, true, None)
            .await
    }

    async fn finish_reservation(
        &self,
        key: Uuid,
        account: Uuid,
        reservation: Uuid,
        capture: bool,
        legacy: Option<&Call>,
    ) -> Result<Receipt, Error> {
        self.enabled()?;
        let wire = self.coin_wire_mutation.as_deref();
        valid_key(key)?;
        valid_id(account)?;
        valid_key(reservation)?;
        let mut tx = self.pool.begin().await?;
        native_intent::lock_operation_in(&mut tx, key).await?;
        market_inventory::reject_non_settlement_claim(&mut tx, key, false).await?;
        if !capture {
            check_wire_reservation(&mut tx, reservation, wire).await?;
        }
        let result = self
            .settle_existing_in::<false>(&mut tx, key, account, reservation, capture)
            .await?;
        self.check_wire_claim(&mut tx, key, result.replayed, false, wire, legacy)
            .await?;
        if !result.replayed {
            self.commit_wire_receipt(&mut tx, key, account, wire, legacy)
                .await?;
        }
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
           AND NOT EXISTS (SELECT FROM browser_topup_reversals r WHERE r.intent_id=i.id)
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
           AND NOT EXISTS (SELECT FROM character_placement_orders p WHERE p.reservation_id=r.id)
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
    apply_credit(tx, key, account, amount, reserved, false, false).await
}

pub(crate) async fn credit_paid_restoration(
    tx: &mut PgConnection,
    key: Uuid,
    account: Uuid,
    amount: i64,
) -> Result<i64, Error> {
    apply_credit(tx, key, account, amount, 0, true, false).await
}

async fn apply_credit(
    tx: &mut PgConnection,
    key: Uuid,
    account: Uuid,
    amount: i64,
    reserved: i64,
    paid_topup: bool,
    existing_promise: bool,
) -> Result<i64, Error> {
    let before = balance(tx, account).await?;
    if amount == 0 && reserved == 0 {
        return Ok(0);
    }
    // Gross credit and debt debit commit together. Validate their net effect.
    insert_entry(tx, key, account, amount, reserved).await?;
    let repaid = if paid_topup {
        crate::debt::settle_paid_topup(tx, key, account, amount).await?
    } else if amount > 0 {
        crate::debt::settle(tx, key, account, amount).await?
    } else {
        0
    };
    let after = before.apply(amount - repaid, reserved)?;
    // A return from reserved to available cannot consume headroom, even when
    // some of the return pays down debt and increases a checkout's net promise.
    if i128::from(amount) + i128::from(reserved) > 0 {
        let incoming = if existing_promise {
            reserved_incoming_capacity_in(tx, account).await?
        } else {
            incoming_capacity_in(tx, account).await?
        };
        after.apply(incoming, 0)?;
    }
    Ok(repaid)
}
pub(crate) async fn entry(
    tx: &mut PgConnection,
    key: Uuid,
    account: Uuid,
    available: i64,
    reserved: i64,
) -> Result<(), Error> {
    if available < 0 || (available == 0 && reserved < 0) {
        market_inventory::check_account(tx, account).await?;
    }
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
        .execute(&mut **tx).await
        .map_err(|error| match error.as_database_error() {
            Some(db) if db.is_unique_violation()
                && db.constraint() == Some("wallet_market_wallet_claim") =>
            {
                Error::Refused(Refusal::IdempotencyConflict)
            }
            _ => error.into(),
        })?.rows_affected();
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
        let prior_own_use: Option<bool> = sqlx::query_scalar(
            "SELECT COALESCE(reason='same-account-service',false) FROM wallet_operations WHERE id=$1",
        )
        .bind(key)
        .fetch_optional(&mut **tx)
        .await?;
        let as_of = if prior_own_use.is_none() {
            maturity::clock_if(tx, self.coin_maturity).await?
        } else {
            None
        };
        let own_use = match (prior_own_use, self.coin_maturity, as_of) {
            (Some(retained), _, _) => retained,
            (None, true, _) => true,
            // Rollback keeps pending lots usable for the account that owns them.
            (None, false, Some(as_of)) => {
                sqlx::query_scalar(
                    "SELECT EXISTS(SELECT FROM wallet_purchase_lots
                     WHERE account_id=$1 AND remaining>0 AND matures_at>$2)",
                )
                .bind(account)
                .bind(as_of)
                .fetch_one(&mut **tx)
                .await?
            }
            (None, false, None) => false,
        };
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
            market_inventory::check_account(tx, account).await?;
            crate::debt::check_spendable_balance_in(tx, account).await?;
            if self.coin_maturity {
                outgoing::check_provider_loss(tx, account).await?;
            } else {
                outgoing::check_rollback_own_use(tx, account).await?;
            }
            Spend::OwnUse
        } else {
            crate::debt::check_payer_in(tx, account).await?;
            Spend::Eligible
        };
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
        if !RECONCILE || capture {
            market_inventory::check_account(tx, account).await?;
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
        self.read_operation(key, false).await
    }

    /// Called only after authenticated v1 wire lookup verifies SELL provenance.
    pub(crate) async fn legacy_settlement_operation(
        &self,
        key: Uuid,
    ) -> Result<Option<Receipt>, Error> {
        self.read_operation(key, true).await
    }

    async fn read_operation(
        &self,
        key: Uuid,
        retained_settlement: bool,
    ) -> Result<Option<Receipt>, Error> {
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
        } else if retained_settlement && kind == "settlement" {
            self.legacy_settlement_suspended_seller(&mut tx, account)
                .await?;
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

    /// An authenticated Game caller can reconcile its already committed
    /// settlement after a seller suspension. Other identity refusals remain.
    async fn legacy_settlement_suspended_seller(
        &self,
        db: &mut PgConnection,
        seller: Uuid,
    ) -> Result<bool, Error> {
        match self.active(db, seller).await {
            Ok(()) => Ok(false),
            Err(Error::Refused(Refusal::AccountDenied)) => {
                let suspended: bool = sqlx::query_scalar(
                    "SELECT status='suspended' FROM accounts WHERE id=$1 FOR SHARE",
                )
                .bind(seller)
                .fetch_optional(db)
                .await?
                .unwrap_or(false);
                if suspended {
                    Ok(true)
                } else {
                    Err(Refusal::AccountDenied.into())
                }
            }
            Err(error) => Err(error),
        }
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
        native_intent::lock_operation_in(&mut tx, key).await?;
        market_inventory::reject_non_settlement_claim(&mut tx, key, false).await?;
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
        self.reserve_offer_wire(key, account, amount, gold_price, None)
            .await
    }

    pub(crate) async fn reserve_offer_wire(
        &self,
        key: Uuid,
        account: Uuid,
        amount: i64,
        gold_price: impl Into<Option<i64>>,
        legacy: Option<&Call>,
    ) -> Result<Receipt, Error> {
        self.enabled()?;
        let wire = self.coin_wire_mutation.as_deref();
        valid_key(key)?;
        valid_id(account)?;
        positive(amount)?;
        let gold_price = gold_price.into();
        if let Some(price) = gold_price {
            positive(price)?;
        }
        let reason = gold_price.map(|price| format!("gold-price:{price}"));
        let mut tx = self.pool.begin().await?;
        native_intent::lock_operation_in(&mut tx, key).await?;
        market_inventory::reject_non_settlement_claim(&mut tx, key, wire.is_some()).await?;
        let publisher_locked = if let Some(wire) = wire {
            market_inventory::lock_publisher(&mut tx, wire.call.publisher.as_bytes()).await?
        } else {
            false
        };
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
        self.check_wire_claim(&mut tx, key, replayed, gold_price.is_some(), wire, legacy)
            .await?;
        if gold_price.is_some() {
            self.allowed(&mut tx, account).await?;
        }
        if !replayed {
            if let Some(wire) = wire {
                if !publisher_locked {
                    return Err(Refusal::Disabled.into());
                }
                market_inventory::check_offer_generation(
                    &mut tx,
                    wire.call.publisher.as_bytes(),
                    key,
                )
                .await?;
            }
            market_inventory::check_account(&mut tx, account).await?;
            check_wire_recovery(&mut tx, key, account, Some(amount), wire).await?;
            crate::debt::check_payer_in(&mut tx, account).await?;
            let as_of = maturity::clock_if(&mut tx, self.coin_maturity).await?;
            let allocation =
                maturity::allocate(&mut tx, key, account, amount, Spend::Eligible, as_of).await;
            if let (
                Err(Error::Refused(Refusal::CoinsPendingMaturity {
                    transferable,
                    eligible_at,
                })),
                Some(price),
                None,
            ) = (&allocation, gold_price, wire)
            {
                tx.rollback().await?;
                let mut db = self.pool.acquire().await?;
                retain_direct_offer_refusal(
                    &mut db,
                    key,
                    account,
                    amount,
                    price,
                    (*transferable, *eligible_at),
                )
                .await?;
                return Err(Refusal::CoinsPendingMaturity {
                    transferable: *transferable,
                    eligible_at: *eligible_at,
                }
                .into());
            }
            check_wire_maturity_refusal(&mut tx, key, account, wire, &allocation).await?;
            allocation?;
            consume_coin_proof(&mut tx, wire, key, account).await?;
            entry(&mut tx, key, account, -amount, amount).await?;
            maturity::snapshot(&mut tx, key, account, as_of).await?;
            sqlx::query("INSERT INTO wallet_reservations (id,account_id,amount) VALUES ($1,$2,$3)")
                .bind(key)
                .bind(account)
                .bind(amount)
                .execute(&mut *tx)
                .await?;
        }
        if !replayed {
            self.commit_wire_receipt(&mut tx, key, account, wire, legacy)
                .await?;
            if let Some(wire) = wire {
                market_inventory::record_take_reserve(
                    &mut tx,
                    wire.call.publisher.as_bytes(),
                    key,
                    account,
                    amount,
                    gold_price,
                )
                .await?;
            }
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
        self.settle_wire(trade, reservation, buyer, amount, None)
            .await
    }

    pub(crate) async fn settle_wire(
        &self,
        trade: Uuid,
        reservation: Uuid,
        buyer: Uuid,
        amount: i64,
        legacy: Option<&Call>,
    ) -> Result<Receipt, Error> {
        self.enabled()?;
        let wire = self.coin_wire_mutation.as_deref();
        valid_key(trade)?;
        valid_key(reservation)?;
        valid_id(buyer)?;
        positive(amount)?;
        let mut tx = self.pool.begin().await?;
        // Lock the operation key, then the publisher, then accounts in lock_order.
        let market_key = market_inventory::lock_key(&mut tx, trade, wire.is_some()).await?;
        if market_key {
            market_inventory::reject_tombstone(&mut tx, trade).await?;
        }
        let publisher = wire
            .map(|wire| &wire.call.publisher)
            .or_else(|| legacy.map(|call| &call.publisher));
        let publisher_locked = match publisher {
            Some(publisher) if market_key => {
                market_inventory::lock_publisher(&mut tx, publisher.as_bytes()).await?
            }
            _ => false,
        };
        // Resolve an existing key before the reservation lookup: changing a
        // used trade to a nonexistent reservation is still a payload conflict.
        let prior = sqlx::query("SELECT account_id,COALESCE(kind='settlement' AND reference_id=$2 AND counterparty_id=$3 AND amount=$4,false) AS same FROM wallet_operations WHERE id=$1")
            .bind(trade).bind(reservation).bind(buyer).bind(amount).fetch_optional(&mut *tx).await?;
        let fresh = prior.is_none();
        let seller: Uuid = if let Some(prior) = prior {
            if !prior.try_get::<bool, _>("same")? {
                return Err(Refusal::IdempotencyConflict.into());
            }
            prior.try_get("account_id")?
        } else {
            if market_key && wire.is_none() {
                market_inventory::reject_non_settlement_claim(&mut tx, trade, false).await?;
            }
            sqlx::query_scalar("SELECT account_id FROM wallet_reservations WHERE id=$1")
                .bind(reservation)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Refusal::ReservationMissing)?
        };
        if seller == buyer {
            return Err(Refusal::SameAccount.into());
        }
        let retained_legacy_settlement = !fresh && wire.is_none() && legacy.is_some();
        let suspended_seller = if retained_legacy_settlement {
            self.legacy_settlement_suspended_seller(&mut tx, seller)
                .await?
        } else {
            for account in lock_order(seller, buyer) {
                if legacy.is_some() && account == buyer {
                    Self::coin_account_state(self.accounts.state(&mut tx, account).await)?;
                } else {
                    self.active(&mut tx, account).await?;
                }
            }
            false
        };
        for account in lock_order(seller, buyer) {
            lock(&mut tx, account).await?;
        }
        check_wire_reservation(&mut tx, reservation, wire).await?;
        if fresh && let Some(wire) = wire {
            if !publisher_locked {
                return Err(Refusal::Disabled.into());
            }
            market_inventory::require_intent(
                &mut tx,
                wire.call.publisher.as_bytes(),
                trade,
                reservation,
                seller,
                buyer,
                amount,
            )
            .await?;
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
        self.check_wire_claim(&mut tx, trade, replayed, false, wire, legacy)
            .await?;
        if !suspended_seller {
            self.allowed(&mut tx, seller).await?;
        }
        if !retained_legacy_settlement {
            self.allowed(&mut tx, buyer).await?;
        }
        if !replayed {
            market_inventory::check_account(&mut tx, seller).await?;
            market_inventory::check_account(&mut tx, buyer).await?;
            if let Some(wire) = wire {
                check_settlement_scope(&mut tx, reservation, seller, buyer, wire).await?;
            } else {
                if publisher_locked && let Some(publisher) = publisher {
                    market_inventory::check_world(&mut tx, publisher.as_bytes()).await?;
                }
                if self.legacy_coin_wire {
                    match outgoing::check(&mut tx, seller).await {
                        Err(Error::Refused(
                            Refusal::SensitiveHold { .. } | Refusal::OutgoingFrozen,
                        )) => return Err(Refusal::Disabled.into()),
                        result => result?,
                    }
                }
            }
            check_wire_recovery(&mut tx, trade, seller, None, wire).await?;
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
            if wire.is_some() || legacy.is_some() {
                notice_outgoing(&mut tx, trade).await?;
            }
        }
        if !replayed {
            self.commit_wire_receipt(&mut tx, trade, seller, wire, legacy)
                .await?;
            if wire.is_some() {
                market_inventory::record_commit(&mut tx, trade).await?;
            }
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
        let state = self.accounts.state(&mut tx, account).await;
        let result = if safe_return && state == AccountState::Inactive {
            Self::active_state(self.accounts.safe_return(&mut tx, account).await)
        } else {
            Self::coin_account_state(state)
        };
        tx.commit().await?;
        result
    }

    fn coin_account_state(state: AccountState) -> Result<(), Error> {
        match state {
            AccountState::Active => Ok(()),
            AccountState::Inactive => Err(Refusal::AccountDenied.into()),
            AccountState::Unknown => Err(Refusal::UnknownAccount.into()),
            AccountState::Unavailable => Err(Refusal::TransferStateUnknown.into()),
        }
    }
}

async fn is_paid_browser_topup(
    db: &mut PgConnection,
    key: Uuid,
    account: Uuid,
    amount: i64,
) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM store_web_topups t JOIN payment_intents i
         ON i.id=COALESCE(t.payment_intent_id,t.intended_payment_intent_id) AND i.account_id=t.account_id
         WHERE i.id=$1 AND i.state='succeeded' AND t.account_id=$2 AND t.coins=$3)",
    )
    .bind(key)
    .bind(account)
    .bind(amount)
    .fetch_one(db)
    .await?)
}

/// Capacity promised to incoming payouts and succeeded browser top-ups. Caller
/// holds the wallet row lock, as do credit and reservation writers.
pub async fn incoming_capacity_in(db: &mut PgConnection, account: Uuid) -> Result<i64, Error> {
    incoming_capacity_with_topup_in(db, account, 0).await
}

/// Capacity already reserved by the domain that will fulfill the obligation.
/// The caller holds the wallet lock.
pub async fn reserved_incoming_capacity_in(
    db: &mut PgConnection,
    account: Uuid,
) -> Result<i64, Error> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(sum(amount),0)::bigint FROM wallet_incoming_capacity WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(db)
    .await?)
}

/// Consume a reserved payout after its handoff has been verified. Other
/// reservations retain priority over refundable browser checkout promises.
/// The caller holds the wallet lock and owns replay and rollback.
pub async fn credit_reserved_payout_in(
    db: &mut PgConnection,
    operation: Uuid,
    reservation: Uuid,
    account: Uuid,
    amount: i64,
) -> Result<(), Error> {
    let as_of = maturity::clock_if(db, crate::coin_maturity_enabled()).await?;
    credit_reserved_payout(db, operation, reservation, account, amount).await?;
    maturity::snapshot(db, operation, account, as_of).await
}

pub(crate) async fn credit_reserved_payout(
    db: &mut PgConnection,
    operation: Uuid,
    reservation: Uuid,
    account: Uuid,
    amount: i64,
) -> Result<i64, Error> {
    positive(amount)?;
    let consumed = sqlx::query(
        "DELETE FROM wallet_incoming_capacity WHERE id=$1 AND account_id=$2 AND amount=$3",
    )
    .bind(reservation)
    .bind(account)
    .bind(amount)
    .execute(&mut *db)
    .await?;
    if consumed.rows_affected() != 1 {
        return Err(Refusal::ReservationMissing.into());
    }
    apply_credit(db, operation, account, amount, 0, false, true).await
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
    // Commerce refund state is relevant only to an undelivered, paid browser
    // checkout. New succeeded checkouts acquire the same wallet lock.
    let (reserved, pending_browser_credit): (i64, bool) = sqlx::query_as(
        "SELECT (SELECT COALESCE(sum(amount), 0)::bigint
                 FROM wallet_incoming_capacity WHERE account_id=$1),
                EXISTS (
                    SELECT 1 FROM store_web_topups t
                    JOIN payment_intents i ON i.id=COALESCE(t.payment_intent_id,t.intended_payment_intent_id)
                        AND i.account_id=t.account_id
                    WHERE t.account_id=$1 AND i.state='succeeded'
                      AND NOT EXISTS (SELECT 1 FROM wallet_operations w
                                      WHERE w.id=i.id AND w.account_id=t.account_id AND w.kind='top_up')
                )",
    )
    .bind(account)
    .fetch_one(&mut *db)
    .await?;
    if !pending_browser_credit {
        return reserved
            .checked_add((proposed_coins - repayable).max(0))
            .ok_or(Refusal::Overflow.into());
    }
    Ok(sqlx::query_scalar(
        "WITH packages AS (
            SELECT COALESCE(sum(t.coins), 0) + $2::bigint AS gross
            FROM store_web_topups t
            JOIN payment_intents i ON i.id=COALESCE(t.payment_intent_id,t.intended_payment_intent_id) AND i.account_id=t.account_id
            WHERE t.account_id=$1 AND i.state='succeeded'
              AND NOT EXISTS (SELECT 1 FROM wallet_operations w
                              WHERE w.id=i.id AND w.account_id=t.account_id AND w.kind='top_up')
              AND NOT EXISTS (
                  SELECT 1 FROM commerce_refunds r JOIN commerce_operations o ON o.id=r.operation_id
                  WHERE r.intent_id=i.id AND o.actor_id IS NULL
                    AND (r.provider_reference IS NOT NULL
                       OR o.result->>'refund_outcome' IS DISTINCT FROM 'refused')
              )
        )
        SELECT ($4::bigint + GREATEST(0, gross - $3::bigint))::bigint
        FROM packages",
    )
    .bind(account)
    .bind(proposed_coins)
    .bind(repayable)
    .bind(reserved)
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

/// Return the full price of one refused Store service to the purchase debit it
/// came from, using the capacity its purchase reserved. A closed account and a
/// balance without room are refusals; the receipt owner records what is owed.
pub async fn refund_store_service_in(
    tx: &mut Transaction<'_, Postgres>,
    entitlement: Uuid,
    account: Uuid,
    purchase: Uuid,
    amount: i64,
) -> Result<MaturityBalance, Error> {
    valid_key(entitlement)?;
    valid_key(purchase)?;
    positive(amount)?;
    if !crate::safe_return_in(tx, account).await? {
        return Err(Refusal::AccountDenied.into());
    }
    release_store_service_in(tx, entitlement, account).await?;
    refund_debit(
        tx,
        &Operation {
            key: entitlement,
            kind: "store_reversal",
            account,
            counterparty: None,
            amount,
            reference: Some(purchase),
            reason: Some(&format!("store-service-refund:{entitlement}")),
        },
        purchase,
        &["store_purchase"],
    )
    .await
}

/// The coins that a Store service refund credited. The operation records the full
/// price; coins from a reversed purchase without a recorded recovery have no
/// entry. Debt that the credit settled has its own operation.
pub async fn store_service_credited_in(
    db: &mut PgConnection,
    entitlement: Uuid,
    account: Uuid,
) -> Result<i64, Error> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(sum(e.available_delta),0)::bigint
         FROM wallet_operations o JOIN wallet_entries e ON e.operation_id=o.id
         WHERE o.id=$1 AND o.kind='store_reversal' AND e.account_id=$2",
    )
    .bind(entitlement)
    .bind(account)
    .fetch_one(db)
    .await?)
}

/// Hold room for the full refund of an undecided Store service. The reservation
/// also keeps the account from closing. `false` means the balance has no room.
pub async fn reserve_store_service_in(
    db: &mut PgConnection,
    entitlement: Uuid,
    account: Uuid,
    amount: i64,
) -> Result<bool, Error> {
    lock(db, account).await?;
    match reserve_incoming_in(db, entitlement, account, amount).await {
        Ok(()) => Ok(true),
        Err(Error::Refused(Refusal::Overflow)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Drop the room held for a Store service that is decided. A service that a
/// restore reopened without room has none.
pub async fn release_store_service_in(
    db: &mut PgConnection,
    entitlement: Uuid,
    account: Uuid,
) -> Result<(), Error> {
    lock(db, account).await?;
    sqlx::query("DELETE FROM wallet_incoming_capacity WHERE id=$1 AND account_id=$2")
        .bind(entitlement)
        .bind(account)
        .execute(db)
        .await?;
    Ok(())
}

/// Return part or all of a debit to the lots it used. Every refund of the same
/// debit counts against it, whichever operation kind recorded it.
async fn refund_debit(
    tx: &mut Transaction<'_, Postgres>,
    operation: &Operation<'_>,
    source: Uuid,
    sources: &[&str],
) -> Result<MaturityBalance, Error> {
    let (key, account, amount) = (operation.key, operation.account, operation.amount);
    lock(tx, account).await?;
    if claim(tx, operation).await? {
        return purchase_maturity_receipt_in(tx, key, account)
            .await?
            .ok_or_else(|| Refusal::TransferStateUnknown.into());
    }
    let refundable: Option<i64> = sqlx::query_scalar(
        "SELECT abs(o.amount) - COALESCE((
             SELECT sum(r.amount)::bigint FROM wallet_operations r
             WHERE ((r.kind='adjustment' AND r.reason='allocation-refund')
                    OR r.kind='store_reversal')
               AND r.reference_id=o.id AND r.id<>$3
         ),0) FROM wallet_operations o
         WHERE o.id=$1 AND o.account_id=$2 AND o.kind=ANY($4)",
    )
    .bind(source)
    .bind(account)
    .bind(key)
    .bind(sources)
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
        oteryn_db::test_support::drop_fixture_schema(&admin, &schema)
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
    async fn paid_browser_topup_reserves_capacity_against_other_credits() {
        let Some((pool, admin, schema)) = database().await else {
            return;
        };
        let account = Uuid::now_v7();
        let intent = Uuid::now_v7();
        let mut tx = pool.begin().await.unwrap();
        seed(&mut tx, account, MAX_BALANCE - 10).await;
        sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES($1,$2,'test',$1::uuid::text,149,'EUR','succeeded')")
            .bind(intent).bind(account).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,intended_payment_intent_id) VALUES($1,$2,'test-package',9,149,'EUR',$3)")
            .bind(Uuid::now_v7()).bind(account).bind(intent).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();

        let mut tx = pool.begin().await.unwrap();
        lock(&mut tx, account).await.unwrap();
        assert!(matches!(
            reserve_incoming_in(&mut tx, Uuid::now_v7(), account, 0).await,
            Err(Error::Refused(Refusal::InvalidAmount))
        ));
        assert!(matches!(
            reserve_incoming_in(&mut tx, Uuid::now_v7(), account, 2).await,
            Err(Error::Refused(Refusal::Overflow))
        ));
        let credit_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'adjustment',$2,2)",
        )
        .bind(credit_id)
        .bind(account)
        .execute(&mut *tx)
        .await
        .unwrap();
        assert!(matches!(
            credit(&mut tx, credit_id, account, 2).await,
            Err(Error::Refused(Refusal::Overflow))
        ));
        tx.rollback().await.unwrap();

        let mut tx = pool.begin().await.unwrap();
        lock(&mut tx, account).await.unwrap();
        let credit_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'adjustment',$2,1)",
        )
        .bind(credit_id)
        .bind(account)
        .execute(&mut *tx)
        .await
        .unwrap();
        credit(&mut tx, credit_id, account, 1).await.unwrap();
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'top_up',$2,9)",
        )
        .bind(intent)
        .bind(account)
        .execute(&mut *tx)
        .await
        .unwrap();
        credit(&mut tx, intent, account, 9).await.unwrap();
        assert_eq!(
            balance(&mut tx, account).await.unwrap().available,
            MAX_BALANCE
        );
        assert_eq!(incoming_capacity_in(&mut tx, account).await.unwrap(), 0);
        tx.commit().await.unwrap();
        cleanup(pool, admin, schema).await;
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

#[cfg(test)]
mod coin_wire_tests {
    use super::*;
    mod market_tests {
        include!("market_inventory/tests.rs");
    }
    use crate::wire::{self, DatabasePolicy};
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use oteryn_internal_api::guard::{Identity, VerifiedClient};
    use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
    use tower::ServiceExt;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    const PEER: &str = "coins.test.invalid";
    const UNAVAILABLE: &[u8] =
        include_bytes!("../../../../docs/contracts/fixtures/coin-wire-v1/unavailable.json");

    struct Fixture {
        admin: PgPool,
        pool: PgPool,
        schema: String,
        sender: Uuid,
        buyer: Uuid,
    }

    impl Fixture {
        async fn open() -> TestResult<Self> {
            Self::open_at(None).await
        }

        async fn open_at(migration: Option<i64>) -> TestResult<Self> {
            let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
            let admin = PgPool::connect(&url).await?;
            let version: String = sqlx::query_scalar("SHOW server_version_num")
                .fetch_one(&admin)
                .await?;
            assert_eq!(version, "180006");
            let schema = format!("coin_wire_{}", Uuid::now_v7().simple());
            sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
                .execute(&admin)
                .await?;
            let search_path = format!("{schema}, pg_catalog");
            let pool = PgPoolOptions::new()
                .after_connect(move |db, _| {
                    let search_path = search_path.clone();
                    Box::pin(async move {
                        sqlx::query("SELECT set_config('search_path',$1,false)")
                            .bind(search_path)
                            .execute(db)
                            .await?;
                        Ok(())
                    })
                })
                .connect(&url)
                .await?;
            if let Some(version) = migration {
                oteryn_db::MIGRATOR.run_to(version, &pool).await?;
            } else {
                oteryn_db::migrate(&pool).await?;
            }
            let sender = Uuid::now_v7();
            let buyer = Uuid::now_v7();
            for account in [sender, buyer] {
                sqlx::query(
                    "INSERT INTO accounts(id,email,email_verified_at,status,password_hash,locale)
                     VALUES($1,$2,now(),'active','test','en')",
                )
                .bind(account)
                .bind(format!("coin-{account}@example.invalid"))
                .execute(&pool)
                .await?;
            }
            let mut tx = pool.begin().await?;
            lock(&mut tx, sender).await?;
            let key = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO wallet_operations(id,kind,account_id,amount)
                 VALUES($1,'adjustment',$2,100)",
            )
            .bind(key)
            .bind(sender)
            .execute(&mut *tx)
            .await?;
            entry(&mut tx, key, sender, 100, 0).await?;
            tx.commit().await?;
            Ok(Self {
                admin,
                pool,
                schema,
                sender,
                buyer,
            })
        }

        async fn pending(&self) -> TestResult {
            sqlx::query(
                "INSERT INTO wallet_purchase_lots(
                    purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,
                    sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining
                 )
                 SELECT uuidv7(),account_id,id,'test','wire-capture','test',true,
                        clock.at,clock.at+interval '720 hours',30,'fixture',80,80
                 FROM wallet_operations
                 CROSS JOIN (SELECT clock_timestamp() AS at) clock
                 WHERE account_id=$1 AND kind='adjustment'",
            )
            .bind(self.sender)
            .execute(&self.pool)
            .await?;
            Ok(())
        }

        async fn close(self) -> TestResult {
            self.pool.close().await;
            oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
            self.admin.close().await;
            Ok(())
        }

        fn router(&self, maturity: bool, v2: bool) -> TestResult<Router> {
            let identities = wire::identities(vec![(
                "PORTAL_GAME_COINS_IDENTITIES".into(),
                format!(r#"{{"{PEER}":[]}}"#),
            )])?;
            let ledger = Ledger::new(
                self.pool.clone(),
                WalletFlags { enabled: true },
                DatabasePolicy,
                DatabasePolicy,
                DatabasePolicy,
            )
            .with_coin_maturity(maturity)
            .with_coin_wire_v2_required(v2);
            Ok(wire::router(
                ledger.clone(),
                wire::Flags {
                    transfers: true,
                    market: true,
                },
                identities.clone(),
            )
            .merge(ledger.coin_v2_router(v2, identities)))
        }

        fn transfer(&self, operation: Uuid, amount: i64) -> String {
            format!(
                r#"{{"operation_id":"{operation}","sender_account_id":"{}","recipient_account_id":"{}","amount":"{amount}"}}"#,
                self.sender, self.buyer
            )
        }
    }

    async fn call(
        router: &Router,
        path: &str,
        body: Option<&str>,
        authenticated: bool,
    ) -> TestResult<(StatusCode, Vec<u8>)> {
        let mut request = if let Some(body) = body {
            Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))?
        } else {
            Request::get(path).body(Body::empty())?
        };
        if authenticated {
            request
                .extensions_mut()
                .insert(VerifiedClient::from_verified_tls13_http11(Identity::san(
                    PEER,
                )?));
        }
        let response = router.clone().oneshot(request).await?;
        Ok((
            response.status(),
            to_bytes(response.into_body(), 65536).await?.to_vec(),
        ))
    }

    #[tokio::test]
    async fn legacy_market_settlement_retains_receipt_after_seller_suspension() -> TestResult {
        let db = Fixture::open().await?;
        let router = db.router(false, false)?;
        let offer = Uuid::now_v7();
        let reserve = format!(
            r#"{{"operation_id":"{offer}","seller_account_id":"{}","amount":"10","gold_price":"15"}}"#,
            db.sender
        );
        assert_eq!(
            call(
                &router,
                "/internal/v1/coins/market/offers",
                Some(&reserve),
                true
            )
            .await?
            .0,
            StatusCode::OK
        );
        let trade = Uuid::now_v7();
        let settlement = |key, amount| {
            format!(
                r#"{{"operation_id":"{key}","reservation_id":"{offer}","buyer_account_id":"{}","amount":"{amount}"}}"#,
                db.buyer
            )
        };
        let body = settlement(trade, 5);
        let path = "/internal/v1/coins/market/settlements";
        let committed = call(&router, path, Some(&body), true).await?;
        assert_eq!(committed.0, StatusCode::OK);

        let lookup = format!("/internal/v1/coins/operations/{trade}");
        assert_eq!(call(&router, &lookup, None, true).await?, committed);
        assert_eq!(
            call(&router, &lookup, None, false).await?.0,
            StatusCode::UNAUTHORIZED
        );
        let replay = call(&router, path, Some(&body), true).await?;
        assert_eq!(replay.0, StatusCode::OK);
        let replay = canonical::decode(&replay.1, 2048, 4)?;
        let receipt = canonical::decode(&committed.1, 2048, 4)?;
        assert_eq!(replay.get("receipt"), receipt.get("receipt"));
        assert_eq!(replay.get("result"), Some(&text("replay")));

        sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
            .bind(db.sender)
            .execute(&db.pool)
            .await?;
        assert_eq!(call(&router, &lookup, None, true).await?, committed);
        let replay = call(&router, path, Some(&body), true).await?;
        assert_eq!(replay.0, StatusCode::OK);
        let replay = canonical::decode(&replay.1, 2048, 4)?;
        assert_eq!(replay.get("receipt"), receipt.get("receipt"));
        assert_eq!(replay.get("result"), Some(&text("replay")));
        for (target, payload) in [(&*lookup, None), (path, Some(body.as_str()))] {
            assert_eq!(
                call(&router, target, payload, false).await?.0,
                StatusCode::UNAUTHORIZED
            );
        }
        let changed = call(&router, path, Some(&settlement(trade, 6)), true).await?;
        assert_eq!(changed.0, StatusCode::CONFLICT);
        assert_eq!(
            canonical::decode(&changed.1, 2048, 4)?.get("result"),
            Some(&text("idempotency_conflict"))
        );
        let fresh = call(&router, path, Some(&settlement(Uuid::now_v7(), 1)), true).await?;
        assert_eq!(fresh.0, StatusCode::CONFLICT);
        assert_eq!(
            canonical::decode(&fresh.1, 2048, 4)?.get("result"),
            Some(&text("account_inactive"))
        );
        assert_eq!(
            call(&router, path, Some(&settlement(Uuid::now_v7(), 0)), true)
                .await?
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        db.close().await
    }

    #[tokio::test]
    async fn committed_v1_settlement_receipt_survives_seller_suspension() -> TestResult {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = Fixture::open().await?;
        let router = db.router(false, false)?;
        let offer = Uuid::now_v7();
        let reserve = format!(
            r#"{{"operation_id":"{offer}","seller_account_id":"{}","amount":"10","gold_price":"15"}}"#,
            db.sender
        );
        assert_eq!(
            call(
                &router,
                "/internal/v1/coins/market/offers",
                Some(&reserve),
                true
            )
            .await?
            .0,
            StatusCode::OK
        );
        let trade = Uuid::now_v7();
        let settlement = |key, amount| {
            format!(
                r#"{{"operation_id":"{key}","reservation_id":"{offer}","buyer_account_id":"{}","amount":"{amount}"}}"#,
                db.buyer
            )
        };
        let body = settlement(trade, 5);
        let path = "/internal/v1/coins/market/settlements";
        let committed = call(&router, path, Some(&body), true).await?;
        assert_eq!(committed.0, StatusCode::OK);

        let lookup = format!("/internal/v1/coins/operations/{trade}");
        assert_eq!(call(&router, &lookup, None, true).await?, committed);
        assert_eq!(
            call(&router, &lookup, None, false).await?.0,
            StatusCode::UNAUTHORIZED
        );
        let replay = call(&router, path, Some(&body), true).await?;
        assert_eq!(replay.0, StatusCode::OK);
        let replay = canonical::decode(&replay.1, 2048, 4)?;
        let receipt = canonical::decode(&committed.1, 2048, 4)?;
        assert_eq!(replay.get("receipt"), receipt.get("receipt"));
        assert_eq!(replay.get("result"), Some(&text("replay")));

        sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
            .bind(db.sender)
            .execute(&db.pool)
            .await?;
        assert_eq!(call(&router, &lookup, None, true).await?, committed);
        let replay = call(&router, path, Some(&body), true).await?;
        assert_eq!(replay.0, StatusCode::OK);
        let replay = canonical::decode(&replay.1, 2048, 4)?;
        assert_eq!(replay.get("receipt"), receipt.get("receipt"));
        assert_eq!(replay.get("result"), Some(&text("replay")));
        for (target, payload) in [(&*lookup, None), (path, Some(body.as_str()))] {
            assert_eq!(
                call(&router, target, payload, false).await?.0,
                StatusCode::UNAUTHORIZED
            );
        }
        let changed = call(&router, path, Some(&settlement(trade, 6)), true).await?;
        assert_eq!(changed.0, StatusCode::CONFLICT);
        assert_eq!(
            canonical::decode(&changed.1, 2048, 4)?.get("result"),
            Some(&text("idempotency_conflict"))
        );
        let fresh = call(&router, path, Some(&settlement(Uuid::now_v7(), 1)), true).await?;
        assert_eq!(fresh.0, StatusCode::CONFLICT);
        assert_eq!(
            canonical::decode(&fresh.1, 2048, 4)?.get("result"),
            Some(&text("account_inactive"))
        );
        assert_eq!(
            call(&router, path, Some(&settlement(Uuid::now_v7(), 0)), true)
                .await?
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        db.close().await
    }

    async fn install_test_clock(db: &Fixture) -> TestResult<time::OffsetDateTime> {
        sqlx::raw_sql(
            "CREATE TABLE fixture_clock AS SELECT pg_catalog.clock_timestamp() AS instant;
             CREATE FUNCTION clock_timestamp() RETURNS timestamptz LANGUAGE SQL VOLATILE
                 AS 'SELECT instant FROM fixture_clock';",
        )
        .execute(&db.pool)
        .await?;
        Ok(sqlx::query_scalar("SELECT instant FROM fixture_clock")
            .fetch_one(&db.pool)
            .await?)
    }

    async fn wait_for_blocked_session(pool: &PgPool, blocker: i32) -> TestResult<i32> {
        Ok(
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let waiter: Option<i32> = sqlx::query_scalar(
                        "SELECT pid FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid))",
                    )
                    .bind(blocker)
                    .fetch_optional(pool)
                    .await?;
                    if let Some(pid) = waiter {
                        return Ok::<_, sqlx::Error>(pid);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await??,
        )
    }

    struct FixtureTransferSession {
        account: Uuid,
        hash: [u8; 32],
    }

    impl TransferSession for FixtureTransferSession {
        fn live_in<'a>(
            &'a self,
            tx: &'a mut PgConnection,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<bool, sqlx::Error>> + Send + 'a>,
        > {
            Box::pin(oteryn_db::live_browser_session(
                tx,
                self.account,
                &self.hash,
            ))
        }
    }

    #[tokio::test]
    async fn browser_transfer_revoked_during_recipient_lock_rolls_back() -> TestResult {
        let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = Fixture::open().await?;
        let ledger = Ledger::new(
            db.pool.clone(),
            WalletFlags { enabled: true },
            DatabasePolicy,
            DatabasePolicy,
            DatabasePolicy,
        );
        let key = Uuid::now_v7();
        for revoke in [true, false] {
            let mut hash = [0; 32];
            hash[0] = u8::from(revoke);
            let session = FixtureTransferSession {
                account: db.sender,
                hash,
            };
            sqlx::query("INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,repeat('a',64),id,'fixture',now()+interval '1 hour',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$2")
                .bind(&hash[..]).bind(db.sender).execute(&db.pool).await?;
            let mut blocker = db.pool.begin().await?;
            lock(&mut blocker, db.buyer).await?;
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *blocker)
                .await?;
            let (sender, buyer) = (db.sender, db.buyer);
            let wallet = ledger.clone();
            let task = tokio::spawn(async move {
                wallet
                    .browser_transfer_for_session(key, sender, buyer, 25, &session)
                    .await
            });
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))")
                        .bind(pid).fetch_one(&db.pool).await?;
                    if waiting {
                        break Ok::<_, sqlx::Error>(());
                    }
                    tokio::task::yield_now().await;
                }
            }).await??;
            if revoke {
                sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
                    .bind(&hash[..])
                    .execute(&db.pool)
                    .await?;
            }
            blocker.rollback().await?;
            let result = task.await?;
            if revoke {
                assert!(matches!(
                    result,
                    Err(Error::Refused(Refusal::AccountDenied))
                ));
            } else {
                assert_eq!(result?.operation_id, key);
            }
            for statement in [
                "SELECT count(*) FROM wallet_operations WHERE id=$1",
                "SELECT count(*) FROM wallet_transfers WHERE id=$1",
            ] {
                assert_eq!(
                    sqlx::query_scalar::<_, i64>(statement)
                        .bind(key)
                        .fetch_one(&db.pool)
                        .await?,
                    i64::from(!revoke)
                );
            }
            assert_eq!(
                ledger.balance(sender).await?.available,
                if revoke { 100 } else { 75 }
            );
            assert_eq!(
                ledger.balance(buyer).await?.available,
                if revoke { 0 } else { 25 }
            );
        }
        db.close().await
    }

    #[tokio::test]
    async fn round3_v1_settlement_replay_resolves_before_buyer_eligibility() -> TestResult {
        let db = Fixture::open().await?;
        let router = db.router(false, false)?;
        let offer = Uuid::now_v7();
        let reserve = format!(
            r#"{{"operation_id":"{offer}","seller_account_id":"{}","amount":"10","gold_price":"15"}}"#,
            db.sender,
        );
        assert_eq!(
            call(
                &router,
                "/internal/v1/coins/market/offers",
                Some(&reserve),
                true
            )
            .await?
            .0,
            StatusCode::OK
        );
        sqlx::raw_sql(
            "CREATE FUNCTION settle_then_suspend_buyer() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 UPDATE accounts SET status='suspended'
                 WHERE id=(SELECT counterparty_id FROM wallet_operations WHERE id=NEW.operation_id);
                 PERFORM pg_advisory_xact_lock(hashtextextended(NEW.operation_id::text,7321));
                 RETURN NEW;
             END
             $$;
             CREATE TRIGGER suspend_buyer_before_settlement_commit
             AFTER INSERT ON wallet_coin_wire_v1_operations FOR EACH ROW
             WHEN (NEW.route='market/settlements') EXECUTE FUNCTION settle_then_suspend_buyer();",
        )
        .execute(&db.pool)
        .await?;
        let trade = Uuid::now_v7();
        let settlement = format!(
            r#"{{"operation_id":"{trade}","reservation_id":"{offer}","buyer_account_id":"{}","amount":"5"}}"#,
            db.buyer,
        );
        let path = "/internal/v1/coins/market/settlements";
        let mut barrier = db.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text,7321))")
            .bind(trade)
            .execute(&mut *barrier)
            .await?;
        let barrier_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *barrier)
            .await?;
        let (first, retry) = tokio::join!(call(&router, path, Some(&settlement), true), async {
            let first_pid = wait_for_blocked_session(&db.pool, barrier_pid).await?;
            let (retry, released) =
                tokio::join!(call(&router, path, Some(&settlement), true), async {
                    let waiting = wait_for_blocked_session(&db.pool, first_pid).await;
                    barrier.commit().await?;
                    waiting
                });
            released?;
            retry
        });
        let first = first?;
        let retry = retry?;
        assert_eq!(first.0, StatusCode::OK);
        assert_eq!(retry.0, StatusCode::OK);
        assert_eq!(
            retry.1,
            String::from_utf8(first.1)?
                .replacen(r#""ok""#, r#""replay""#, 1)
                .into_bytes()
        );
        let fresh = settlement.replace(&trade.to_string(), &Uuid::now_v7().to_string());
        assert_eq!(
            call(&router, path, Some(&fresh), true).await?,
            (
                StatusCode::CONFLICT,
                br#"{"result":"account_inactive"}"#.to_vec(),
            )
        );
        let changed = settlement.replace(r#""amount":"5""#, r#""amount":"4""#);
        assert_eq!(
            call(&router, path, Some(&changed), true).await?,
            (
                StatusCode::CONFLICT,
                br#"{"result":"idempotency_conflict"}"#.to_vec(),
            )
        );
        db.close().await
    }

    async fn stage_provider_loss(db: &Fixture) -> TestResult {
        let order: Uuid = sqlx::query_scalar(
            "WITH intent AS (
                INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
                VALUES(uuidv7(),$1,'stripe','fixture',499,'PLN','succeeded') RETURNING id
             ), invoice AS (
                INSERT INTO invoices(id,intent_id,account_id,amount,currency)
                SELECT uuidv7(),id,$1,499,'PLN' FROM intent RETURNING id,intent_id
             ), quote AS (
                INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
                VALUES(uuidv7(),$1,uuidv7(),100,499,'PLN',2,'testing',now()) RETURNING id,package_id
             )
             INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,
                 minor_units,currency,exponent,environment,payment_intent_id,state,code,receipt_id)
             SELECT uuidv7(),$1,uuidv7(),quote.id,package_id,100,499,'PLN',2,'testing',intent_id,'paid','fixture',invoice.id
             FROM quote CROSS JOIN invoice RETURNING id",
        ).bind(db.sender).fetch_one(&db.pool).await?;
        sqlx::query("INSERT INTO stripe_checkouts(order_id) VALUES($1)")
            .bind(order)
            .execute(&db.pool)
            .await?;
        sqlx::query(
            "INSERT INTO stripe_checkout_requests(order_id,environment,merchant,request_key,minor_units,currency,request_body)
             VALUES($1,'testing','fixture',uuidv7(),499,'PLN','fixture')",
        ).bind(order).execute(&db.pool).await?;
        sqlx::query(
            "INSERT INTO stripe_capture_evidence(order_id,environment,merchant,capture_id,payment_intent,captured_at,method,market,authentication,minor_units,currency)
             VALUES($1,'testing','fixture','ch_fixture','pi_fixture',now(),'card','PL','fixture',499,'PLN')",
        ).bind(order).execute(&db.pool).await?;
        sqlx::query(
            r#"INSERT INTO stripe_verified_events(environment,merchant,event_id,kind,body_sha256,effect)
             VALUES('testing','fixture','evt_fixture','charge.dispute.updated',sha256('fixture'::bytea),
                    '{"payment_intent":"pi_fixture","amount":{"currency":"PLN","minor_units":499},
                      "action":{"Dispute":{"capture":"ch_fixture","status":"lost"}}}')"#,
        ).execute(&db.pool).await?;
        Ok(())
    }

    #[tokio::test]
    async fn round3_wire_treats_unresolved_provider_loss_as_unavailable() -> TestResult {
        let db = Fixture::open().await?;
        stage_provider_loss(&db).await?;
        let legacy = db.router(false, false)?;
        let native = db.router(true, true)?;
        let old_key = Uuid::now_v7();
        let key = Uuid::now_v7();
        let intent = Uuid::now_v7();
        let session = wire_session(&db).await?;
        let old_body = db.transfer(old_key, 5);
        let body = v2_transfer(&db, key, 5, intent, session);
        approve(&db, key, "transfers", intent, Some(session), &body).await?;
        let requests = [
            (&legacy, "/internal/v1/coins/transfers", &old_body),
            (&native, "/internal/v2/coins/transfers", &body),
        ];
        for (router, path, request) in requests {
            assert_eq!(
                call(router, path, Some(request), true).await?,
                (StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.to_vec())
            );
            assert_eq!(
                call(
                    router,
                    path,
                    Some(&request.replace(r#""amount":"5""#, r#""amount":"0""#)),
                    true
                )
                .await?
                .0,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_transfers")
                .fetch_one(&db.pool)
                .await?,
            0
        );
        sqlx::query("UPDATE stripe_verified_events SET outcome='applied'")
            .execute(&db.pool)
            .await?;
        for (router, path, request) in requests {
            assert_eq!(
                call(router, path, Some(request), true).await?.0,
                StatusCode::OK
            );
        }
        db.close().await
    }

    async fn recovery_hold(db: &Fixture) -> TestResult {
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             VALUES($1,'identity.password_reset_completed','password-reset','null','null',uuidv7())",
        )
        .bind(db.sender).execute(&db.pool).await?;
        Ok(())
    }

    #[tokio::test]
    async fn round3_legacy_mutations_refuse_unrepresentable_receipts_atomically() -> TestResult {
        let db = Fixture::open().await?;
        let now = install_test_clock(&db).await?;
        db.pending().await?;
        let router = db.router(false, false)?;
        let gift = Uuid::now_v7();
        let offer = Uuid::now_v7();
        let transfer = db.transfer(gift, 5);
        let reserve = format!(
            r#"{{"operation_id":"{offer}","seller_account_id":"{}","amount":"5","gold_price":"15"}}"#,
            db.sender
        );
        for (route, key, body) in [
            ("transfers", gift, &transfer),
            ("market/offers", offer, &reserve),
        ] {
            let path = format!("/internal/v1/coins/{route}");
            for _ in 0..2 {
                assert_eq!(
                    call(&router, &path, Some(body), true).await?,
                    (StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.to_vec()),
                );
            }
            let lookup = format!("/internal/v1/coins/operations/{key}");
            assert_eq!(
                call(&router, &lookup, None, true).await?.1,
                br#"{"result":"unknown_account"}"#
            );
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_operations")
                .fetch_one(&db.pool)
                .await?,
            1,
        );
        // Same funded requests can commit when their v1 snapshots become representable.
        sqlx::query("UPDATE fixture_clock SET instant=$1")
            .bind(now + time::Duration::days(31))
            .execute(&db.pool)
            .await?;
        assert_eq!(
            call(
                &router,
                "/internal/v1/coins/transfers",
                Some(&transfer),
                true
            )
            .await?
            .0,
            StatusCode::OK
        );
        assert_eq!(
            call(
                &router,
                "/internal/v1/coins/market/offers",
                Some(&reserve),
                true
            )
            .await?
            .0,
            StatusCode::OK
        );
        db.close().await
    }

    #[tokio::test]
    async fn round3_rename_reservation_uses_retained_pending_coins_during_rollback() -> TestResult {
        let db = Fixture::open().await?;
        db.pending().await?;
        recovery_hold(&db).await?;
        let ledger = Ledger::new(
            db.pool.clone(),
            WalletFlags { enabled: true },
            DatabasePolicy,
            DatabasePolicy,
            DatabasePolicy,
        )
        .with_coin_maturity(false);
        let operation = Uuid::now_v7();
        let mut tx = db.pool.begin().await?;
        let reserved = ledger.reserve_in(&mut tx, operation, db.sender, 70).await?;
        assert_eq!(reserved.reserved_after, 70);
        let allocation: (i64, bool) = sqlx::query_as(
            "SELECT coins,was_pending FROM wallet_lot_allocations WHERE operation_id=$1",
        )
        .bind(operation)
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(allocation, (70, true));
        tx.commit().await?;
        let mut tx = db.pool.begin().await?;
        assert!(
            ledger
                .reserve_in(&mut tx, operation, db.sender, 70)
                .await?
                .replayed
        );
        assert!(matches!(
            ledger.reserve_in(&mut tx, operation, db.sender, 71).await,
            Err(Error::Refused(Refusal::IdempotencyConflict))
        ));
        tx.rollback().await?;
        assert!(matches!(
            ledger.reserve(Uuid::now_v7(), db.sender, 1).await,
            Err(Error::Refused(Refusal::SensitiveHold { .. }))
        ));
        db.close().await
    }

    #[tokio::test]
    async fn round3_v2_recovery_only_gives_deadlines_for_funded_amounts() -> TestResult {
        let db = Fixture::open().await?;
        db.pending().await?;
        recovery_hold(&db).await?;
        let router = db.router(true, true)?;
        market_tests::provision_scope(&db).await?;
        let session = wire_session(&db).await?;
        for route in ["transfers", "market/offers"] {
            for (amount, expected) in [
                (101, "insufficient_transferable"),
                (25, "outgoing_recovery_hold"),
            ] {
                let key = Uuid::now_v7();
                let intent = Uuid::now_v7();
                let body = if route == "transfers" {
                    v2_transfer(&db, key, amount, intent, session)
                } else {
                    format!(
                        r#"{{"operation_id":"{key}","seller_account_id":"{}","amount":"{amount}","gold_price":"15","intent_id":"{intent}","session_id":"{session}"}}"#,
                        db.sender,
                    )
                };
                approve(&db, key, route, intent, Some(session), &body).await?;
                let (status, bytes) = call(
                    &router,
                    &format!("/internal/v2/coins/{route}"),
                    Some(&body),
                    true,
                )
                .await?;
                assert_eq!(status, StatusCode::CONFLICT);
                let result = canonical::decode(&bytes, 2048, 4)?;
                assert_eq!(result.get("result"), Some(&text(expected)));
                assert_eq!(result.get("eligible_at").is_some(), amount <= 100);
                assert_eq!(result.get("transferable").is_some(), amount <= 100);
            }
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_operations")
                .fetch_one(&db.pool)
                .await?,
            1
        );
        db.close().await
    }

    #[tokio::test]
    async fn legacy_balance_with_pending_is_unavailable() -> TestResult {
        let db = Fixture::open().await?;
        db.pending().await?;
        let router = db.router(true, false)?;
        let balance = call(
            &router,
            &format!("/internal/v1/coins/accounts/{}/balance", db.sender),
            None,
            true,
        )
        .await?;
        let key = Uuid::now_v7();
        let body = db.transfer(key, 10);
        let transfer = call(&router, "/internal/v1/coins/transfers", Some(&body), true).await?;
        assert_eq!(
            transfer,
            (StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.to_vec())
        );
        let mut tx = db.pool.begin().await?;
        lock(&mut tx, db.buyer).await?;
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,counterparty_id,amount)
                     VALUES($1,'transfer',$2,$3,10)",
        )
        .bind(key)
        .bind(db.sender)
        .bind(db.buyer)
        .execute(&mut *tx)
        .await?;
        insert_entry(&mut tx, key, db.sender, -10, 0).await?;
        insert_entry(&mut tx, key, db.buyer, 10, 0).await?;
        sqlx::query(
            "INSERT INTO wallet_coin_wire_v1_operations(operation_id,version,route,publisher,request_digest,receipt)
             VALUES($1,1,'transfers',$2,sha256($3),$4)",
        )
        .bind(key)
        .bind([vec![1, PEER.len().try_into()?], PEER.as_bytes().to_vec()].concat())
        .bind(body.as_bytes())
        .bind(UNAVAILABLE)
        .execute(&mut *tx).await?;
        tx.commit().await?;
        let lookup = call(
            &db.router(false, false)?,
            &format!("/internal/v1/coins/operations/{key}"),
            None,
            true,
        )
        .await?;
        let replay = call(&router, "/internal/v1/coins/transfers", Some(&body), true).await?;
        db.close().await?;
        for reply in [balance, transfer, lookup, replay] {
            assert_eq!(
                reply,
                (StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.to_vec())
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn legacy_receipt_replays_exact_bytes_after_pending_credit() -> TestResult {
        let db = Fixture::open().await?;
        let key = Uuid::now_v7();
        let body = db.transfer(key, 10);
        let legacy = db.router(false, false)?;
        let (_, original) =
            call(&legacy, "/internal/v1/coins/transfers", Some(&body), true).await?;
        db.pending().await?;
        let legacy = db.router(true, false)?;
        let replay = call(&legacy, "/internal/v1/coins/transfers", Some(&body), true).await?;
        let lookup = call(
            &legacy,
            &format!("/internal/v1/coins/operations/{key}"),
            None,
            true,
        )
        .await?;
        db.close().await?;
        assert_eq!(lookup, (StatusCode::OK, original.clone()));
        assert_eq!(
            replay,
            (
                StatusCode::OK,
                String::from_utf8(original)?
                    .replacen("\"ok\"", "\"replay\"", 1)
                    .into_bytes()
            )
        );
        Ok(())
    }

    #[tokio::test]
    async fn coins_v2_guard_orders_flag_before_peer_and_body() -> TestResult {
        let db = Fixture::open().await?;
        let path = "/internal/v2/coins/transfers";
        let disabled = call(&db.router(true, false)?, path, Some("{"), false).await?;
        let router = db.router(true, true)?;
        let missing_peer = call(&router, path, Some("{"), false).await?;
        let legacy_key = Uuid::now_v7();
        let legacy = call(
            &router,
            "/internal/v1/coins/transfers",
            Some(&db.transfer(legacy_key, 10)),
            true,
        )
        .await?;
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM wallet_operations WHERE id=$1)")
                .bind(legacy_key)
                .fetch_one(&db.pool)
                .await?;
        db.close().await?;
        assert_eq!(
            legacy,
            (StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.to_vec())
        );
        assert!(!exists);
        assert_eq!(
            disabled,
            (StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.to_vec())
        );
        assert_eq!(missing_peer, (StatusCode::UNAUTHORIZED, vec![]));
        Ok(())
    }

    async fn approve(
        db: &Fixture,
        key: Uuid,
        route: &str,
        intent: Uuid,
        session: Option<Uuid>,
        raw: &str,
    ) -> TestResult {
        approve_buyer(db, key, route, intent, session, raw, None).await
    }

    async fn approve_buyer(
        db: &Fixture,
        key: Uuid,
        route: &str,
        intent: Uuid,
        session: Option<Uuid>,
        raw: &str,
        buyer: Option<Uuid>,
    ) -> TestResult {
        let has_wire_schema: bool =
            sqlx::query_scalar("SELECT to_regclass('wallet_coin_wire_intents') IS NOT NULL")
                .fetch_one(&db.pool)
                .await?;
        if !has_wire_schema {
            return Ok(());
        }
        let peer = [vec![1, PEER.len().try_into()?], PEER.as_bytes().to_vec()].concat();
        sqlx::query(
            "INSERT INTO wallet_coin_wire_intents(operation_id,intent_id,route,publisher,
                 account_id,security_generation,session_id,request_digest,expires_at,settlement_buyer_id)
             SELECT $1,$2,$3,$4,id,native_security_generation,$5,sha256($6),
                    clock_timestamp()+interval '10 minutes',$8
             FROM accounts WHERE id=$7",
        )
        .bind(key)
        .bind(intent)
        .bind(route)
        .bind(peer)
        .bind(session)
        .bind(raw.as_bytes())
        .bind(db.sender)
        .bind(buyer)
        .execute(&db.pool)
        .await?;
        Ok(())
    }

    fn v2_transfer(db: &Fixture, key: Uuid, amount: i64, intent: Uuid, session: Uuid) -> String {
        let prefix = db.transfer(key, amount);
        format!(
            r#"{},"intent_id":"{intent}","session_id":"{session}"}}"#,
            prefix.trim_end_matches('}')
        )
    }

    const FIXTURES: &str = "../../../docs/contracts/fixtures/coins-v2";

    fn v2_fixture(file: &str) -> TestResult<String> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(FIXTURES)
            .join(file);
        Ok(std::fs::read_to_string(path)?)
    }

    #[tokio::test]
    async fn coins_v2_disabled_returns_unavailable() -> TestResult {
        let db = Fixture::open().await?;
        let expected = (
            StatusCode::SERVICE_UNAVAILABLE,
            v2_fixture("unavailable.json")?.into_bytes(),
        );
        for (flag, identity_map) in [
            (None, format!(r#"{{"{PEER}":[]}}"#)),
            (Some("false"), format!(r#"{{"{PEER}":[]}}"#)),
            (Some("true"), "{".to_owned()),
        ] {
            let mut vars = vec![("PORTAL_GAME_COINS_IDENTITIES".into(), identity_map)];
            if let Some(flag) = flag {
                vars.push(("OTERYN_COINS_V2_WIRE".into(), flag.into()));
            }
            let router = Ledger::coin_v2_router_from_config(db.pool.clone(), vars);
            for mutation in [
                Mutation::Transfer,
                Mutation::Offer,
                Mutation::Settlement,
                Mutation::Cancel,
            ] {
                let path = format!("/internal/v2/coins/{}", mutation.suffix());
                assert_eq!(
                    call(&router, &path, Some("{"), false).await?,
                    expected,
                    "{path}"
                );
            }
            for suffix in [
                format!("operations/{}", Uuid::now_v7()),
                format!("accounts/{}/balance", db.sender),
                format!("accounts/{}/history", db.sender),
            ] {
                let path = format!("/internal/v2/coins/{suffix}");
                assert_eq!(call(&router, &path, None, false).await?, expected, "{path}");
            }
        }
        db.close().await
    }

    async fn wire_session(db: &Fixture) -> TestResult<Uuid> {
        let session = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO oauth_token_families(id,account_id,client_id,credential_hash,
                native_generation,game_generation,scope)
             SELECT $1,id,'game','fixture',native_security_generation,game_auth_generation,'game:account-services'
             FROM accounts WHERE id=$2",
        )
        .bind(session)
        .bind(db.sender)
        .execute(&db.pool)
        .await?;
        Ok(session)
    }

    #[derive(Clone)]
    struct IssuerAuth(native_intent::Session);

    impl native_intent::Authenticator for IssuerAuth {
        async fn session(&self, bearer: &str) -> Option<native_intent::Session> {
            (bearer == "fixture").then_some(self.0)
        }

        async fn verify_totp(
            &self,
            _: &mut PgConnection,
            _: Uuid,
            _: &str,
        ) -> Result<bool, sqlx::Error> {
            Ok(false)
        }
    }

    async fn issue_gift(
        router: &Router,
        gift: &str,
        confirmation: Option<&str>,
    ) -> TestResult<(StatusCode, Value)> {
        let body = match confirmation {
            Some(code) => format!(r#"{{"request":{gift},"confirmation":"{code}"}}"#),
            None => format!(r#"{{"request":{gift}}}"#),
        };
        let mut request = Request::post(native_intent::COIN_PATH)
            .header("content-type", "application/json")
            .header("authorization", "Bearer fixture")
            .body(Body::from(body))?;
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(Identity::san(
                PEER,
            )?));
        let response = router.clone().oneshot(request).await?;
        let status = response.status();
        let body = to_bytes(response.into_body(), 4096).await?;
        Ok((status, canonical::decode(&body, 4096, 5)?))
    }

    fn proof_bytes(value: &Value) -> TestResult<String> {
        Ok(String::from_utf8(canonical::encode(
            value.get("request").ok_or("missing issued request")?,
        )?)?)
    }

    async fn confirmation_message(db: &Fixture) -> TestResult<String> {
        Ok(sqlx::query_scalar(
            "SELECT text_body FROM email_outbox WHERE account_id=$1 ORDER BY id DESC LIMIT 1",
        )
        .bind(db.sender)
        .fetch_one(&db.pool)
        .await?)
    }

    #[tokio::test]
    async fn round3_native_maturity_retry_reconfirms_and_rotates_expired_proof() -> TestResult {
        let db = Fixture::open_at(Some(20261204105000)).await?;
        let now = install_test_clock(&db).await?;
        db.pending().await?;
        let session = wire_session(&db).await?;
        sqlx::query("UPDATE oauth_token_families SET expires_at=$1 WHERE id=$2")
            .bind(now + time::Duration::days(45))
            .bind(session)
            .execute(&db.pool)
            .await?;
        let identities = wire::identities(vec![(
            "PORTAL_GAME_COINS_IDENTITIES".into(),
            format!(r#"{{"{PEER}":[]}}"#),
        )])?;
        let router = db.router(true, true)?.merge(native_intent::coin_issuer(
            db.pool.clone(),
            true,
            identities,
            IssuerAuth(native_intent::Session {
                account: db.sender,
                family: session,
            }),
        ));
        let key = Uuid::now_v7();
        let gift = db.transfer(key, 25);
        let path = "/internal/v2/coins/transfers";
        assert_eq!(
            issue_gift(&router, &gift, None).await?.1.get("factor"),
            Some(&text("email"))
        );
        let initial = confirmation_message(&db).await?;
        let (_, old_code) = initial.rsplit_once("Code: ").ok_or("missing email code")?;
        let issued = issue_gift(&router, &gift, Some(old_code)).await?;
        assert_eq!(issued.0, StatusCode::OK);
        let expired_proof = proof_bytes(&issued.1)?;
        let lookup = format!("/internal/v2/coins/operations/{key}");
        let blocked = call(&router, path, Some(&expired_proof), true).await?;
        assert_eq!(blocked.0, StatusCode::CONFLICT);
        assert_eq!(
            canonical::decode(&blocked.1, 2048, 4)?.get("result"),
            Some(&text("coins_pending_maturity"))
        );
        assert_eq!(
            call(&router, &lookup, None, true).await?,
            (StatusCode::OK, blocked.1.clone())
        );

        oteryn_db::migrate(&db.pool).await?;
        sqlx::query("UPDATE fixture_clock SET instant=$1")
            .bind(now + time::Duration::days(31))
            .execute(&db.pool)
            .await?;
        sqlx::query("UPDATE accounts SET mail_locale='pl' WHERE id=$1")
            .bind(db.sender)
            .execute(&db.pool)
            .await?;
        let changed = db.transfer(key, 26);
        assert_eq!(
            issue_gift(&router, &changed, None).await?.1.get("result"),
            Some(&text("idempotency_conflict"))
        );
        let reconfirm = issue_gift(&router, &gift, None).await?;
        assert_eq!(reconfirm.0, StatusCode::CONFLICT);
        assert_eq!(reconfirm.1.get("factor"), Some(&text("email")));
        assert_eq!(
            call(&router, &lookup, None, true).await?,
            (StatusCode::OK, blocked.1.clone())
        );
        let renewed = confirmation_message(&db).await?;
        for label in ["Operacja", "Odbiorca", "Monety", "Kod"] {
            assert!(renewed.contains(&format!("\n{label}: ")));
        }
        let (_, code) = renewed
            .rsplit_once("Kod: ")
            .ok_or("missing renewed email code")?;
        assert_ne!(code, old_code);
        assert_eq!(
            issue_gift(&router, &gift, Some(old_code)).await?.0,
            StatusCode::CONFLICT
        );
        assert_eq!(confirmation_message(&db).await?, renewed);

        let ready = issue_gift(&router, &gift, Some(code)).await?;
        assert_eq!(ready.0, StatusCode::OK);
        let new_proof = proof_bytes(&ready.1)?;
        assert_ne!(new_proof, expired_proof);
        let stale = call(&router, path, Some(&expired_proof), true).await?;
        assert_eq!(
            canonical::decode(&stale.1, 2048, 4)?.get("result"),
            Some(&text("outgoing_confirmation_required"))
        );
        assert_eq!(
            call(&router, path, Some(&new_proof), true).await?.0,
            StatusCode::OK
        );
        assert_eq!(
            call(&router, path, Some(&new_proof), true).await?.0,
            StatusCode::OK
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_transfers WHERE id=$1")
                .bind(key)
                .fetch_one(&db.pool)
                .await?,
            1
        );
        db.close().await
    }

    fn native_retry_router(db: &Fixture, family: Uuid, enabled: bool) -> TestResult<Router> {
        let identities = wire::identities(vec![(
            "PORTAL_GAME_COINS_IDENTITIES".into(),
            format!(r#"{{"{PEER}":[]}}"#),
        )])?;
        Ok(db
            .router(enabled, enabled)?
            .merge(native_intent::coin_issuer(
                db.pool.clone(),
                enabled,
                identities,
                IssuerAuth(native_intent::Session {
                    account: db.sender,
                    family,
                }),
            )))
    }

    async fn expire_proof(db: &Fixture, key: Uuid) -> TestResult {
        // Move only the fixture's proof clock, independently of its OAuth family.
        let mut tx = db.pool.begin().await?;
        sqlx::raw_sql(
            "ALTER TABLE wallet_coin_wire_intents DISABLE TRIGGER wallet_coin_wire_intent_renewal",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE wallet_coin_wire_intents SET expires_at=clock_timestamp()-interval '1 second'
             WHERE operation_id=$1",
        )
        .bind(key)
        .execute(&mut *tx)
        .await?;
        sqlx::raw_sql(
            "ALTER TABLE wallet_coin_wire_intents ENABLE TRIGGER wallet_coin_wire_intent_renewal",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    #[tokio::test]
    async fn native_sell_renewal_applies_current_step_up_threshold() -> TestResult {
        let db = Fixture::open_at(Some(20261205053000)).await?;
        let now = install_test_clock(&db).await?;
        db.pending().await?;
        market_tests::provision_scope(&db).await?;
        let mut tx = db.pool.begin().await?;
        lock(&mut tx, db.sender).await?;
        let adjustment: Uuid = sqlx::query_scalar(
            "INSERT INTO wallet_operations(id,kind,account_id,amount)
             VALUES(uuidv7(),'adjustment',$1,10) RETURNING id",
        )
        .bind(db.sender)
        .fetch_one(&mut *tx)
        .await?;
        entry(&mut tx, adjustment, db.sender, 10, 0).await?;
        tx.commit().await?;
        let family = wire_session(&db).await?;
        // This case isolates policy changes within one live family. The
        // binary's OAuth regression tests renewal using the production TTL.
        sqlx::query("UPDATE oauth_token_families SET expires_at=$1 WHERE id=$2")
            .bind(now + time::Duration::days(31) + time::Duration::hours(1))
            .bind(family)
            .execute(&db.pool)
            .await?;

        let router = native_retry_router(&db, family, true)?;
        let key = Uuid::now_v7();
        let intent = Uuid::now_v7();
        let offer = format!(
            r#"{{"operation_id":"{key}","seller_account_id":"{}","amount":"101","gold_price":"15"}}"#,
            db.sender
        );
        let original = format!(
            r#"{},"intent_id":"{intent}","session_id":"{family}"}}"#,
            offer.trim_end_matches('}')
        );
        // A proof issued when the threshold allowed 101 coins, stored in the
        // base schema with its original exact terms.
        let publisher = [vec![1, PEER.len().try_into()?], PEER.as_bytes().to_vec()].concat();
        sqlx::query(
            "INSERT INTO wallet_coin_wire_intents
                 (operation_id,intent_id,route,publisher,account_id,security_generation,
                  session_id,request_digest,expires_at,native_factor,confirmed_at)
             SELECT $1,$2,'market/offers',$3,id,native_security_generation,$4,sha256($5),
                    clock_timestamp()+interval '10 minutes','none',clock_timestamp()
             FROM accounts WHERE id=$6",
        )
        .bind(key)
        .bind(intent)
        .bind(publisher)
        .bind(family)
        .bind(original.as_bytes())
        .bind(db.sender)
        .execute(&db.pool)
        .await?;
        let path = "/internal/v2/coins/market/offers";
        let blocked = call(&router, path, Some(&original), true).await?;
        assert_eq!(
            canonical::decode(&blocked.1, 2048, 4)?.get("result"),
            Some(&text("coins_pending_maturity"))
        );
        expire_proof(&db, key).await?;
        oteryn_db::migrate(&db.pool).await?;
        sqlx::query("UPDATE fixture_clock SET instant=$1")
            .bind(now + time::Duration::days(31))
            .execute(&db.pool)
            .await?;

        let router = native_retry_router(&db, family, true)?;
        let response = issue_gift(&router, &offer, Some("invalid")).await?;
        assert_eq!(response.0, StatusCode::CONFLICT);
        assert_eq!(response.1.get("factor"), Some(&text("email")));
        let stale = call(&router, path, Some(&original), true).await?;
        assert_eq!(
            canonical::decode(&stale.1, 2048, 4)?.get("result"),
            Some(&text("outgoing_confirmation_required"))
        );
        let mail = confirmation_message(&db).await?;
        let (_, code) = mail.rsplit_once("Code: ").ok_or("missing email code")?;
        let renewed = proof_bytes(&issue_gift(&router, &offer, Some(code)).await?.1)?;
        for _ in 0..2 {
            assert_eq!(
                call(&router, path, Some(&renewed), true).await?.0,
                StatusCode::OK
            );
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wallet_reservations WHERE id=$1")
                .bind(key)
                .fetch_one(&db.pool)
                .await?,
            1
        );
        db.close().await
    }

    #[tokio::test]
    async fn native_timed_refusal_requires_live_proof_and_retains_recovery_retry() -> TestResult {
        let db = Fixture::open().await?;
        db.pending().await?;
        recovery_hold(&db).await?;
        let family = wire_session(&db).await?;
        let router = native_retry_router(&db, family, true)?;
        let path = "/internal/v2/coins/transfers";
        let key = Uuid::now_v7();
        let request = db.transfer(key, 25);
        assert_eq!(
            issue_gift(&router, &request, None).await?.0,
            StatusCode::CONFLICT
        );
        let mail = confirmation_message(&db).await?;
        let (_, code) = mail.rsplit_once("Code: ").ok_or("missing email code")?;
        let original = proof_bytes(&issue_gift(&router, &request, Some(code)).await?.1)?;
        let wrong_proof = original.replace(r#""amount":"25""#, r#""amount":"26""#);
        let bad = call(&router, path, Some(&wrong_proof), true).await?;
        assert_eq!(
            canonical::decode(&bad.1, 2048, 4)?.get("result"),
            Some(&text("outgoing_confirmation_required"))
        );
        let blocked = call(&router, path, Some(&original), true).await?;
        let refusal = canonical::decode(&blocked.1, 2048, 4)?;
        assert_eq!(refusal.get("result"), Some(&text("outgoing_recovery_hold")));
        let maturity: time::OffsetDateTime =
            sqlx::query_scalar("SELECT matures_at FROM wallet_purchase_lots")
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(
            refusal.get("eligible_at"),
            Some(&text(wire_timestamp(maturity)))
        );
        expire_proof(&db, key).await?;
        let stale = call(&router, path, Some(&original), true).await?;
        assert_eq!(
            canonical::decode(&stale.1, 2048, 4)?.get("result"),
            Some(&text("outgoing_confirmation_required"))
        );

        let renewed = issue_gift(&router, &request, None).await?;
        assert_eq!(renewed.0, StatusCode::CONFLICT);
        assert_eq!(renewed.1.get("factor"), Some(&text("email")));
        let retained: bool = sqlx::query_scalar(
            "SELECT recovery_retry_at=$2 AND consumed_at IS NULL
                    AND NOT EXISTS (SELECT FROM wallet_operations WHERE id=$1)
             FROM wallet_coin_wire_intents WHERE operation_id=$1",
        )
        .bind(key)
        .bind(maturity)
        .fetch_one(&db.pool)
        .await?;
        assert!(retained);
        db.close().await
    }

    #[tokio::test]
    async fn native_maturity_refusal_survives_proof_expiry_during_rollback() -> TestResult {
        let db = Fixture::open().await?;
        install_test_clock(&db).await?;
        db.pending().await?;
        let family = wire_session(&db).await?;
        let router = native_retry_router(&db, family, true)?;
        let key = Uuid::now_v7();
        let gift = db.transfer(key, 25);
        assert_eq!(
            issue_gift(&router, &gift, None).await?.0,
            StatusCode::CONFLICT
        );
        let mail = confirmation_message(&db).await?;
        let (_, code) = mail.rsplit_once("Code: ").ok_or("missing email code")?;
        let proof = proof_bytes(&issue_gift(&router, &gift, Some(code)).await?.1)?;

        // The sequence survives rollback. Keep the proof live in the debit
        // transaction, then advance time when its transfer row disappears.
        sqlx::raw_sql(
            "CREATE SEQUENCE fixture_transfer_entered;
             CREATE FUNCTION mark_fixture_transfer() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN PERFORM nextval('fixture_transfer_entered'); RETURN NEW; END
             $$;
             CREATE TRIGGER mark_fixture_transfer AFTER INSERT ON wallet_transfers
                FOR EACH ROW EXECUTE FUNCTION mark_fixture_transfer();
             CREATE OR REPLACE FUNCTION clock_timestamp() RETURNS timestamptz LANGUAGE SQL VOLATILE AS $$
                SELECT instant + CASE WHEN is_called AND NOT EXISTS(SELECT FROM wallet_transfers)
                                     THEN interval '11 minutes' ELSE interval '0' END
                FROM fixture_clock CROSS JOIN fixture_transfer_entered
             $$;",
        )
        .execute(&db.pool)
        .await?;
        let blocked = call(&router, "/internal/v2/coins/transfers", Some(&proof), true).await?;
        assert_eq!(blocked.0, StatusCode::CONFLICT);
        assert_eq!(
            canonical::decode(&blocked.1, 2048, 4)?.get("result"),
            Some(&text("coins_pending_maturity"))
        );
        assert_eq!(
            call(
                &router,
                &format!("/internal/v2/coins/operations/{key}"),
                None,
                true
            )
            .await?,
            (StatusCode::OK, blocked.1)
        );
        let renewed = issue_gift(&router, &gift, None).await?;
        assert_eq!(renewed.1.get("factor"), Some(&text("email")));
        db.close().await
    }

    #[tokio::test]
    async fn round3_browser_step_up_uses_completed_native_recipient_history() -> TestResult {
        let db = Fixture::open().await?;
        let session = [12_u8; 32];
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token)
             VALUES($1,$2,now()+interval '1 hour',now()+interval '2 hours','fixture',repeat('a',64))",
        ).bind(session.as_slice()).bind(db.sender).execute(&db.pool).await?;
        let native_key = Uuid::now_v7();
        let native_session = wire_session(&db).await?;
        let intent = Uuid::now_v7();
        let body = v2_transfer(&db, native_key, 5, intent, native_session);
        approve(
            &db,
            native_key,
            "transfers",
            intent,
            Some(native_session),
            &body,
        )
        .await?;
        let binding = |recipient, amount| op_auth::Binding {
            operation: Uuid::now_v7(),
            effect: op_auth::Effect::BrowserTransfer,
            sender: db.sender,
            recipient,
            amount,
            context: "",
        };
        let mut tx = db.pool.begin().await?;
        assert_eq!(
            op_auth::prepare_in(&mut tx, &binding(db.buyer, 1), &session).await?,
            op_auth::Challenge::Email
        );
        tx.rollback().await?;

        let router = db.router(true, true)?;
        assert_eq!(
            call(&router, "/internal/v2/coins/transfers", Some(&body), true)
                .await?
                .0,
            StatusCode::OK
        );
        let ledger = Ledger::new(
            db.pool.clone(),
            WalletFlags { enabled: true },
            DatabasePolicy,
            DatabasePolicy,
            DatabasePolicy,
        )
        .with_coin_maturity(true);
        let mut tx = db.pool.begin().await?;
        let transfer = binding(db.buyer, 1);
        assert_eq!(
            op_auth::prepare_in(&mut tx, &transfer, &session).await?,
            op_auth::Challenge::Ready
        );
        assert_eq!(
            op_auth::prepare_in(&mut tx, &binding(Uuid::now_v7(), 1), &session).await?,
            op_auth::Challenge::Email
        );
        tx.commit().await?;
        assert!(matches!(
            ledger
                .authorized_browser_transfer(&transfer, &[0; 32])
                .await,
            Err(Error::Refused(Refusal::TransferStateUnknown))
        ));
        assert!(
            !ledger
                .authorized_browser_transfer(&transfer, &session)
                .await?
                .replayed
        );
        db.close().await
    }

    fn indeterminate_fixture(key: Uuid) -> TestResult<(StatusCode, Vec<u8>)> {
        let body = v2_fixture("indeterminate.json")?
            .replace("019a65f0-0000-7000-8000-000000000003", &key.to_string());
        Ok((StatusCode::SERVICE_UNAVAILABLE, body.into_bytes()))
    }

    #[tokio::test]
    async fn coins_v2_uncertain_transfer_returns_indeterminate() -> TestResult {
        let db = Fixture::open().await?;
        let router = db.router(true, true)?;
        let key = Uuid::now_v7();
        let intent = Uuid::now_v7();
        let session = wire_session(&db).await?;
        let body = v2_transfer(&db, key, 3, intent, session);
        approve(&db, key, "transfers", intent, Some(session), &body).await?;
        sqlx::raw_sql(
            "CREATE FUNCTION fail_transfer_commit() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 RAISE EXCEPTION 'fixture serialization failure' USING ERRCODE = '40001';
             END
             $$;
             CREATE CONSTRAINT TRIGGER fail_transfer_commit
             AFTER INSERT ON wallet_coin_wire_operations DEFERRABLE INITIALLY DEFERRED
             FOR EACH ROW EXECUTE FUNCTION fail_transfer_commit()",
        )
        .execute(&db.pool)
        .await?;

        let response = call(&router, "/internal/v2/coins/transfers", Some(&body), true).await?;
        let missing = call(
            &router,
            &format!("/internal/v2/coins/operations/{}", Uuid::now_v7()),
            None,
            true,
        )
        .await?;
        let recorded: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM wallet_coin_wire_intents WHERE operation_id=$1 AND consumed_at IS NULL)
                 AND NOT EXISTS(SELECT FROM wallet_operations WHERE id=$1)",
        )
        .bind(key)
        .fetch_one(&db.pool)
        .await?;
        db.close().await?;
        assert_eq!(response, indeterminate_fixture(key)?);
        assert!(recorded);
        assert_eq!(
            missing,
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                br#"{"result":"unknown_account"}"#.to_vec()
            )
        );
        Ok(())
    }

    #[tokio::test]
    async fn coins_v2_indeterminate_then_lookup_returns_committed_receipt() -> TestResult {
        let db = Fixture::open().await?;
        let router = db.router(true, true)?;
        let key = Uuid::now_v7();
        let intent = Uuid::now_v7();
        let session = wire_session(&db).await?;
        let body = v2_transfer(&db, key, 3, intent, session);
        approve(&db, key, "transfers", intent, Some(session), &body).await?;
        // Fail the response's receipt read after the effect and receipt commit together.
        sqlx::raw_sql(
            "CREATE FUNCTION interrupt_receipt_read() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 ALTER TABLE wallet_coin_wire_operations RENAME COLUMN receipt TO hidden_receipt;
                 RETURN NULL;
             END
             $$;
             CREATE CONSTRAINT TRIGGER interrupt_receipt_read
             AFTER INSERT ON wallet_transfers DEFERRABLE INITIALLY DEFERRED
             FOR EACH ROW EXECUTE FUNCTION interrupt_receipt_read()",
        )
        .execute(&db.pool)
        .await?;

        let response = call(&router, "/internal/v2/coins/transfers", Some(&body), true).await?;
        let stored: Vec<u8> = sqlx::query_scalar(
            "SELECT hidden_receipt FROM wallet_coin_wire_operations WHERE operation_id=$1",
        )
        .bind(key)
        .fetch_one(&db.pool)
        .await?;
        sqlx::query(
            "ALTER TABLE wallet_coin_wire_operations RENAME COLUMN hidden_receipt TO receipt",
        )
        .execute(&db.pool)
        .await?;
        let lookup = call(
            &router,
            &format!("/internal/v2/coins/operations/{key}"),
            None,
            true,
        )
        .await?;
        let replay = call(&router, "/internal/v2/coins/transfers", Some(&body), true).await?;
        let stored = String::from_utf8(stored)?;
        db.close().await?;
        assert_eq!(response, indeterminate_fixture(key)?);
        assert_eq!(
            lookup,
            (
                StatusCode::OK,
                format!(r#"{{"result":"ok","receipt":{stored}}}"#).into_bytes()
            )
        );
        assert_eq!(
            replay,
            (
                StatusCode::OK,
                format!(r#"{{"result":"replay","receipt":{stored}}}"#).into_bytes()
            )
        );
        Ok(())
    }

    #[tokio::test]
    async fn coins_v2_balance_history_and_maturity_refusal() -> TestResult {
        let db = Fixture::open().await?;
        db.pending().await?;
        let date: time::OffsetDateTime =
            sqlx::query_scalar("SELECT matures_at FROM wallet_purchase_lots")
                .fetch_one(&db.pool)
                .await?;
        let earned_operation: Uuid =
            sqlx::query_scalar("SELECT id FROM wallet_operations WHERE kind='adjustment'")
                .fetch_one(&db.pool)
                .await?;
        let router = db.router(true, true)?;
        let balance = call(
            &router,
            &format!("/internal/v2/coins/accounts/{}/balance", db.sender),
            None,
            true,
        )
        .await?;
        let history = call(
            &router,
            &format!("/internal/v2/coins/accounts/{}/history?limit=1", db.sender),
            None,
            true,
        )
        .await?;
        let session = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO oauth_token_families(id,account_id,client_id,credential_hash,
                native_generation,game_generation)
             SELECT $1,id,'game','fixture',native_security_generation,game_auth_generation
             FROM accounts WHERE id=$2",
        )
        .bind(session)
        .bind(db.sender)
        .execute(&db.pool)
        .await?;
        let key = Uuid::now_v7();
        let intent = Uuid::now_v7();
        let request = v2_transfer(&db, key, 21, intent, session);
        approve(&db, key, "transfers", intent, Some(session), &request).await?;
        let refusal = call(
            &router,
            "/internal/v2/coins/transfers",
            Some(&request),
            true,
        )
        .await?;
        assert!(!sqlx::query_scalar::<_, bool>(
            "SELECT consumed_at IS NOT NULL FROM wallet_coin_wire_intents WHERE operation_id=$1",
        )
        .bind(key)
        .fetch_one(&db.pool).await?);
        let expected_balance = v2_fixture("balance.json")?
            .replace(
                "019a65f0-0000-7000-8000-000000000001",
                &db.sender.to_string(),
            )
            .replace("2026-11-29T12:00:00.000000000Z", &fixture_timestamp(date));
        let expected_refusal = v2_fixture("pending.json")?
            .replace("2026-11-29T12:00:00.000000000Z", &fixture_timestamp(date));
        db.close().await?;
        assert_eq!(balance, (StatusCode::OK, expected_balance.into_bytes()));
        assert_eq!(history.0, StatusCode::OK);
        let history = String::from_utf8(history.1)?;
        assert!(history.contains(&format!(
            r#""operation_id":"{earned_operation}","kind":"adjustment","coin_class":"transferable""#
        )));
        assert_eq!(
            refusal,
            (StatusCode::CONFLICT, expected_refusal.into_bytes())
        );
        Ok(())
    }

    fn fixture_timestamp(date: time::OffsetDateTime) -> String {
        format!(
            "{}T{:02}:{:02}:{:02}.{:09}Z",
            date.date(),
            date.hour(),
            date.minute(),
            date.second(),
            date.nanosecond()
        )
    }

    #[tokio::test]
    async fn coins_v2_transfer_offer_settlement_cancel_lookup_and_replay() -> TestResult {
        let db = Fixture::open().await?;
        db.pending().await?;
        let session = wire_session(&db).await?;

        let router = db.router(true, true)?;
        let transfer = Uuid::now_v7();
        let intent = Uuid::now_v7();
        let gift = v2_transfer(&db, transfer, 3, intent, session);
        let unconfirmed = call(&router, "/internal/v2/coins/transfers", Some(&gift), true).await?;
        approve(&db, transfer, "transfers", intent, Some(session), &gift).await?;
        let offer = Uuid::now_v7();
        let intent = Uuid::now_v7();
        let reserve = format!(
            r#"{{"operation_id":"{offer}","seller_account_id":"{}","amount":"10","gold_price":"15","intent_id":"{intent}","session_id":"{session}"}}"#,
            db.sender
        );
        market_tests::provision_scope(&db).await?;
        approve(&db, offer, "market/offers", intent, Some(session), &reserve).await?;
        let fill = Uuid::now_v7();
        let gold_intent =
            market_tests::json(&market_tests::market_intent(&db, fill, offer, offer, 5))?;
        assert_eq!(
            call(
                &router,
                "/internal/v2/coins/market/inventory/gold-intent",
                Some(&gold_intent),
                true
            )
            .await?
            .0,
            StatusCode::OK,
        );
        let settlement = format!(
            r#"{{"operation_id":"{fill}","reservation_id":"{offer}","buyer_account_id":"{}","amount":"5"}}"#,
            db.buyer
        );
        let release = Uuid::now_v7();
        let cancel = format!(
            r#"{{"operation_id":"{release}","seller_account_id":"{}","reservation_id":"{offer}"}}"#,
            db.sender
        );

        let mut actual = Vec::new();
        let mut expected = Vec::new();
        for (path, body, key, kind, counterparty, amount, transferable, reserved) in [
            (
                "transfers",
                &gift,
                transfer,
                "transfer",
                Some(db.buyer),
                3,
                17,
                0,
            ),
            ("market/offers", &reserve, offer, "reserve", None, 10, 7, 10),
            (
                "market/settlements",
                &settlement,
                fill,
                "settlement",
                Some(db.buyer),
                5,
                7,
                5,
            ),
            (
                "market/cancellations",
                &cancel,
                release,
                "release",
                None,
                5,
                12,
                0,
            ),
        ] {
            let result = call(
                &router,
                &format!("/internal/v2/coins/{path}"),
                Some(body),
                true,
            )
            .await?;
            let date: Option<time::OffsetDateTime> =
                sqlx::query_scalar("SELECT created_at FROM wallet_operations WHERE id=$1")
                    .bind(key)
                    .fetch_optional(&db.pool)
                    .await?;
            let date =
                date.map_or_else(|| "operation did not commit".to_owned(), fixture_timestamp);
            let fixture = v2_fixture("receipt.json")?
                .replace("019a65f0-0000-7000-8000-000000000003", &key.to_string())
                .replace(r#""kind":"transfer""#, &format!(r#""kind":"{kind}""#))
                .replace(
                    "019a65f0-0000-7000-8000-000000000001",
                    &db.sender.to_string(),
                )
                .replace(
                    "\"019a65f0-0000-7000-8000-000000000002\"",
                    &counterparty.map_or_else(|| "null".into(), |id| format!(r#""{id}""#)),
                )
                .replace(r#""amount":"3""#, &format!(r#""amount":"{amount}""#))
                .replace(
                    r#""transferable_after":"17""#,
                    &format!(r#""transferable_after":"{transferable}""#),
                )
                .replace(
                    r#""reserved_after":"0""#,
                    &format!(r#""reserved_after":"{reserved}""#),
                )
                .replace("2026-11-29T12:00:00.000000000Z", &date);
            expected.push((StatusCode::OK, fixture.into_bytes()));
            actual.push(result);
        }
        let lookup = call(
            &router,
            &format!("/internal/v2/coins/operations/{transfer}"),
            None,
            true,
        )
        .await?;
        let replay = call(&router, "/internal/v2/coins/transfers", Some(&gift), true).await?;
        let mismatch = call(
            &router,
            "/internal/v2/coins/transfers",
            Some(&gift.replace(r#""amount":"3""#, r#""amount":"4""#)),
            true,
        )
        .await?;
        let legacy_lookup = call(
            &router,
            &format!("/internal/v1/coins/operations/{transfer}"),
            None,
            true,
        )
        .await?;
        let old_body = db.transfer(transfer, 3);
        let wrong_shape = call(
            &router,
            "/internal/v2/coins/transfers",
            Some(&old_body),
            true,
        )
        .await?;
        let old_replay = call(
            &router,
            "/internal/v1/coins/transfers",
            Some(&old_body),
            true,
        )
        .await?;
        assert_eq!(
            call(
                &router,
                "/internal/v2/coins/market/settlements",
                Some(&settlement),
                true
            )
            .await?
            .0,
            StatusCode::OK
        );
        for (key, coins) in [(transfer, 3), (fill, 5)] {
            let messages: Vec<String> = sqlx::query_scalar(
                "SELECT e.text_body FROM outbox o JOIN email_outbox e ON o.payload=to_jsonb(e.id)
                 WHERE o.kind='notify.email' AND o.idempotency_key=$1 AND e.account_id=$2",
            )
            .bind(format!("wallet-transfer:{key}"))
            .bind(db.sender)
            .fetch_all(&db.pool)
            .await?;
            assert_eq!(messages.len(), 1);
            assert!(messages[0].contains(&format!(
                "Sent {coins} coins to {}. Operation {key}",
                db.buyer
            )));
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM outbox WHERE kind='notify.email'")
                .fetch_one(&db.pool)
                .await?,
            2
        );
        db.close().await?;
        assert_eq!(actual, expected);
        assert_eq!(
            unconfirmed,
            (
                StatusCode::CONFLICT,
                br#"{"result":"outgoing_confirmation_required"}"#.to_vec()
            )
        );
        assert_eq!(lookup, expected[0]);
        let replay_bytes = String::from_utf8(lookup.1)?.replacen(r#""ok""#, r#""replay""#, 1);
        assert_eq!(replay, (StatusCode::OK, replay_bytes.into_bytes()));
        assert_eq!(
            mismatch,
            (
                StatusCode::CONFLICT,
                br#"{"result":"idempotency_conflict"}"#.to_vec()
            )
        );
        assert_eq!(old_replay, mismatch);
        assert_eq!(
            legacy_lookup,
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                br#"{"result":"unknown_account"}"#.to_vec()
            )
        );
        assert_eq!(
            wrong_shape,
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                br#"{"result":"invalid"}"#.to_vec()
            )
        );
        Ok(())
    }
}

struct CoinWireMutation {
    route: Mutation,
    call: Arc<Call>,
    authorization: Option<(Uuid, Uuid)>,
    recovery: std::sync::OnceLock<(i64, time::OffsetDateTime)>,
}

impl CoinWireMutation {
    fn proof(&self, operation: Uuid, account: Uuid) -> Option<native_intent::Proof<'_>> {
        let (intent, session) = self.authorization?;
        Some(native_intent::Proof {
            operation,
            account,
            route: self.route.suffix(),
            publisher: self.call.publisher.as_bytes(),
            bytes: &self.call.bytes,
            intent,
            session,
        })
    }
}

async fn notice_outgoing(tx: &mut PgConnection, key: Uuid) -> Result<(), Error> {
    sqlx::query(
        "SELECT wallet_notice_browser_transfer(id,account_id,counterparty_id,amount,created_at)
         FROM wallet_operations WHERE id=$1",
    )
    .bind(key)
    .execute(tx)
    .await?;
    Ok(())
}

async fn consume_coin_proof(
    tx: &mut Transaction<'_, Postgres>,
    wire: Option<&CoinWireMutation>,
    key: Uuid,
    account: Uuid,
) -> Result<(), Error> {
    if let Some(proof) = wire.and_then(|wire| wire.proof(key, account))
        && !proof.consume(tx).await?
    {
        return Err(Refusal::AuditDenied.into());
    }
    Ok(())
}

impl std::fmt::Debug for CoinWireMutation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CoinWireMutation")
            .field("route", &self.route)
            .finish_non_exhaustive()
    }
}

impl<A: AccountStateReader, B: TransferBlockCheck, H: AuditHook> Ledger<A, B, H> {
    async fn check_wire_claim(
        &self,
        db: &mut PgConnection,
        key: Uuid,
        replayed: bool,
        outbound: bool,
        wire: Option<&CoinWireMutation>,
        legacy: Option<&Call>,
    ) -> Result<(), Error> {
        if replayed {
            if let Some(wire) = wire {
                check_wire_binding(db, key, wire).await?;
            } else if versioned_wire_operation(db, key).await? {
                return Err(Refusal::IdempotencyConflict.into());
            }
        } else {
            if wire.is_none() && outbound && self.legacy_coin_wire {
                return Err(Refusal::Disabled.into());
            }
            // Settlement verifies any retained settlement admission with the
            // exact inventory and request binding before reaching this claim.
            if (legacy.is_some() || wire.is_some_and(|wire| wire.route == Mutation::Cancel))
                && coin_wire_schema_exists(db).await?
                && sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT FROM wallet_coin_wire_intents WHERE operation_id=$1)",
                )
                .bind(key)
                .fetch_one(db)
                .await?
            {
                return Err(Refusal::IdempotencyConflict.into());
            }
        }
        Ok(())
    }

    async fn commit_wire_receipt(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        key: Uuid,
        account: Uuid,
        wire: Option<&CoinWireMutation>,
        legacy: Option<&Call>,
    ) -> Result<(), Error> {
        let Some(wire) = wire else {
            if let Some(call) = legacy {
                let r = receipt(tx, key, false).await?;
                let (status, value) = crate::wire::legacy_receipt_value(tx, r).await?;
                if status != StatusCode::OK {
                    return Err(Refusal::Disabled.into());
                }
                if legacy_wire_record_schema_exists(tx).await? {
                    record_wire_operation(tx, key, 1, call, value).await?;
                }
            }
            return Ok(());
        };
        let r = receipt(tx, key, false).await?;
        let snapshot = purchase_maturity_receipt_in(tx, key, account)
            .await?
            .ok_or(Refusal::TransferStateUnknown)?;
        let fields = object([
            ("operation_id", text(r.operation_id)),
            ("kind", text(r.kind)),
            ("account_id", text(r.account_id)),
            (
                "counterparty_account_id",
                r.counterparty_account_id.map_or(Value::Null, text),
            ),
            ("amount", text(r.amount)),
            ("transferable_after", text(snapshot.transferable)),
            ("pending_after", text(snapshot.pending)),
            ("reserved_after", text(snapshot.reserved)),
            ("occurred_at", text(wire_timestamp(r.occurred_at))),
        ]);
        record_wire_operation(tx, key, 2, &wire.call, fields).await
    }

    async fn coin_wire_balance(
        &self,
        account: Uuid,
    ) -> Result<(MaturityBalance, Option<time::OffsetDateTime>), Error> {
        let mut tx = self.pool.begin().await?;
        self.active(&mut tx, account).await?;
        lock(&mut tx, account).await?;
        let as_of = maturity::clock(&mut tx).await?;
        let balance = maturity::balance_at(&mut tx, account, Some(as_of)).await?;
        let next = sqlx::query_scalar(
            "SELECT min(matures_at) FROM wallet_purchase_lots
             WHERE account_id=$1 AND matures_at>$2 AND remaining>0",
        )
        .bind(account)
        .bind(as_of)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((balance, next))
    }

    pub(crate) async fn legacy_wire_receipt_visible(&self, key: Uuid) -> Result<bool, Error> {
        let mut connection = self.pool.acquire().await?;
        Ok(!versioned_wire_operation(&mut connection, key).await?)
    }
}

impl<A: AccountStateReader + Clone, B: TransferBlockCheck + Clone, H: AuditHook + Clone>
    Ledger<A, B, H>
{
    pub fn coin_v2_router(self, enabled: bool, identities: IdentityMap) -> Router
    where
        A: 'static,
        B: 'static,
        H: 'static,
    {
        let ledger = Arc::new(self.with_coin_maturity(true));
        let inventory = market_inventory::router(ledger.pool.clone(), enabled, identities.clone());
        v2::router(enabled, identities, move |call| {
            let ledger = Arc::clone(&ledger);
            async move {
                match ledger.execute_coin_v2(call).await {
                    Ok(response) => response,
                    Err(error) => wire_error(error),
                }
            }
        })
        .merge(inventory)
    }

    async fn execute_coin_v2(&self, call: Call) -> Result<Response, Error> {
        let reply = match call.route {
            Route::Mutation(kind) => {
                let key = wire_id(wire_member(&call.value, "operation_id")?, true)?;
                return match self.mutate_coin_v2(kind, key, call).await {
                    // Storage failure can hide a commit for this key, including
                    // during replay or when reading the receipt after commit.
                    Err(Error::Storage(_)) => Ok(v2::indeterminate(key)),
                    result => result,
                };
            }
            Route::Operation => {
                let key = wire_id(call.suffix.trim_start_matches("operations/"), true)?;
                let row = sqlx::query(
                    "SELECT wire.receipt, intent.account_id, intent.maturity_transferable,
                            intent.maturity_eligible_at
                     FROM (SELECT $1::uuid AS id) AS requested
                     LEFT JOIN wallet_coin_wire_operations wire
                       ON wire.operation_id=requested.id AND wire.version=2 AND wire.publisher=$2
                     LEFT JOIN wallet_coin_wire_intents intent
                       ON intent.operation_id=requested.id AND intent.publisher=$2
                       AND intent.maturity_eligible_at IS NOT NULL AND intent.consumed_at IS NULL
                       AND NOT EXISTS (SELECT FROM wallet_operations WHERE id=requested.id)
                     WHERE wire.receipt IS NOT NULL OR intent.operation_id IS NOT NULL",
                )
                .bind(key)
                .bind(call.publisher.as_bytes())
                .fetch_optional(&self.pool)
                .await?
                .ok_or(Refusal::UnknownAccount)?;
                if let Some(bytes) = row.try_get::<Option<Vec<u8>>, _>("receipt")? {
                    self.operation(key).await?.ok_or(Refusal::UnknownAccount)?;
                    return Ok(v2::receipt(bytes, false));
                }
                let account = row.try_get("account_id")?;
                let transferable = row.try_get("maturity_transferable")?;
                let eligible_at = row.try_get("maturity_eligible_at")?;
                self.coin_account(account).await?;
                return Ok(wire_timed_refusal(
                    StatusCode::OK,
                    "coins_pending_maturity",
                    transferable,
                    eligible_at,
                ));
            }
            Route::Balance | Route::History => {
                let account = call
                    .suffix
                    .split('/')
                    .nth(1)
                    .ok_or(Refusal::InvalidIdentifier)?;
                let account = wire_id(account, false)?;
                self.coin_account(account).await?;
                if matches!(call.route, Route::History) {
                    let entries = self
                        .history(account, wire_history_page(call.query.as_deref())?)
                        .await?;
                    let cursor = entries.last().map_or(Value::Null, |e| text(e.id));
                    let entries = entries
                        .into_iter()
                        .map(|entry| {
                            object([
                                ("entry_id", text(entry.id)),
                                ("operation_id", text(entry.operation_id)),
                                ("kind", text(entry.kind)),
                                ("coin_class", text("transferable")),
                                (
                                    "counterparty_account_id",
                                    entry.counterparty_account_id.map_or(Value::Null, text),
                                ),
                                ("available_delta", text(entry.available_delta)),
                                ("reserved_delta", text(entry.reserved_delta)),
                                ("occurred_at", text(wire_timestamp(entry.created_at))),
                            ])
                        })
                        .collect();
                    return Ok(v2::response(
                        StatusCode::OK,
                        &object([
                            ("result", text("ok")),
                            ("entries", Value::Array(entries)),
                            ("next_cursor", cursor),
                        ]),
                        true,
                    ));
                }
                let (balance, next) = self.coin_wire_balance(account).await?;
                object([
                    ("result", text("ok")),
                    ("account_id", text(account)),
                    ("transferable", text(balance.transferable)),
                    ("pending", text(balance.pending)),
                    ("reserved", text(balance.reserved)),
                    (
                        "next_matures_at",
                        next.map_or(Value::Null, |date| text(wire_timestamp(date))),
                    ),
                ])
            }
        };
        Ok(v2::response(StatusCode::OK, &reply, false))
    }

    async fn mutate_coin_v2(
        &self,
        route: Mutation,
        key: Uuid,
        call: Call,
    ) -> Result<Response, Error> {
        let call = Arc::new(call);
        let id = |name, key| wire_id(wire_member(&call.value, name)?, key);
        let authorization = match route {
            Mutation::Transfer | Mutation::Offer => {
                Some((id("intent_id", true)?, id("session_id", false)?))
            }
            Mutation::Settlement | Mutation::Cancel => None,
        };
        let wire = Arc::new(CoinWireMutation {
            route,
            call: Arc::clone(&call),
            authorization,
            recovery: std::sync::OnceLock::new(),
        });
        // Scope the request binding to this Ledger instance. Browser and
        // legacy callers use the same transactions without a v2 binding.
        let mut ledger = self.clone();
        ledger.coin_wire_mutation = Some(Arc::clone(&wire));
        {
            let mut db = self.pool.acquire().await?;
            check_wire_binding(&mut db, key, &wire).await?;
        }
        let amount = if route == Mutation::Cancel {
            0
        } else {
            wire_amount(&call.value, "amount")?
        };
        let outcome = match route {
            Mutation::Transfer => {
                let sender = id("sender_account_id", false)?;
                let recipient = id("recipient_account_id", false)?;
                self.coin_account(sender).await?;
                self.coin_account(recipient).await?;
                ledger.transfer(key, sender, recipient, amount).await
            }
            Mutation::Offer => {
                let seller = id("seller_account_id", false)?;
                let price = wire_amount(&call.value, "gold_price")?;
                self.coin_account(seller).await?;
                ledger.reserve_offer(key, seller, amount, price).await
            }
            Mutation::Settlement => {
                let reservation = id("reservation_id", true)?;
                let buyer = id("buyer_account_id", false)?;
                self.coin_account(buyer).await?;
                ledger.settle(key, reservation, buyer, amount).await
            }
            Mutation::Cancel => {
                let seller = id("seller_account_id", false)?;
                self.coin_return_account(seller).await?;
                ledger
                    .release(key, seller, id("reservation_id", true)?)
                    .await
            }
        };
        let timed = match &outcome {
            Err(Error::Refused(Refusal::SensitiveHold { .. })) => wire
                .recovery
                .get()
                .map(|&refusal| (refusal, true, "outgoing_recovery_hold")),
            Err(Error::Refused(Refusal::CoinsPendingMaturity {
                transferable,
                eligible_at,
            })) => Some((
                (*transferable, *eligible_at),
                false,
                "coins_pending_maturity",
            )),
            _ => None,
        };
        if let Some(((transferable, eligible_at), recovery, result)) = timed {
            let actor = match route {
                Mutation::Transfer => Some(id("sender_account_id", false)?),
                Mutation::Offer => Some(id("seller_account_id", false)?),
                Mutation::Settlement | Mutation::Cancel => None,
            };
            if let Some(actor) = actor {
                let proof = wire.proof(key, actor).ok_or(Refusal::AuditDenied)?;
                let mut tx = self.pool.begin().await?;
                if !proof
                    .retain_timed(&mut tx, (transferable, eligible_at), recovery)
                    .await?
                {
                    return Err(Refusal::AuditDenied.into());
                }
                tx.commit().await?;
            }
            return Ok(wire_timed_refusal(
                StatusCode::CONFLICT,
                result,
                transferable,
                eligible_at,
            ));
        }
        let r = outcome?;
        let bytes = sqlx::query_scalar(
            "SELECT receipt FROM wallet_coin_wire_operations WHERE operation_id=$1",
        )
        .bind(key)
        .fetch_one(&self.pool)
        .await?;
        Ok(v2::receipt(bytes, r.replayed))
    }
}

impl Ledger<crate::wire::DatabasePolicy, crate::wire::DatabasePolicy, crate::wire::DatabasePolicy> {
    /// Compose on the same private mTLS listener as the legacy coin router.
    pub fn configured_coin_v2_router(pool: PgPool) -> Router {
        Self::coin_v2_router_from_config(pool, std::env::vars().collect())
    }

    fn coin_v2_router_from_config(pool: PgPool, vars: Vec<(String, String)>) -> Router {
        let wire_enabled = vars
            .iter()
            .any(|(name, value)| name == COINS_V2_WIRE_FLAG && value == "true");
        let identities = crate::wire::identities(vars);
        let enabled = wire_enabled && identities.is_ok();
        let policy = crate::wire::DatabasePolicy;
        Self::new(pool, WalletFlags { enabled }, policy, policy, policy)
            .coin_v2_router(enabled, identities.unwrap_or_default())
    }
}

const COINS_V2_WIRE_FLAG: &str = "OTERYN_COINS_V2_WIRE";

fn coins_v2_enabled() -> bool {
    std::env::var(COINS_V2_WIRE_FLAG).as_deref() == Ok("true")
}

async fn record_wire_operation(
    db: &mut PgConnection,
    key: Uuid,
    version: i16,
    call: &Call,
    value: Value,
) -> Result<(), Error> {
    let bytes = canonical::encode(&value).map_err(|_| Refusal::TransferStateUnknown)?;
    let insert = if version == 1 {
        "INSERT INTO wallet_coin_wire_v1_operations
            (operation_id,version,route,publisher,request_digest,receipt)
         VALUES($1,$2,$3,$4,sha256($5),$6)"
    } else {
        "INSERT INTO wallet_coin_wire_operations
            (operation_id,version,route,publisher,request_digest,receipt)
         VALUES($1,$2,$3,$4,sha256($5),$6)"
    };
    sqlx::query(insert)
        .bind(key)
        .bind(version)
        .bind(&call.suffix)
        .bind(call.publisher.as_bytes())
        .bind(&call.bytes)
        .bind(bytes)
        .execute(db)
        .await?;
    Ok(())
}

pub(crate) async fn legacy_wire_record_schema_exists(db: &mut PgConnection) -> Result<bool, Error> {
    Ok(
        sqlx::query_scalar("SELECT to_regclass('wallet_coin_wire_v1_operations') IS NOT NULL")
            .fetch_one(db)
            .await?,
    )
}

async fn coin_wire_schema_exists(db: &mut PgConnection) -> Result<bool, Error> {
    Ok(
        sqlx::query_scalar("SELECT to_regclass('wallet_coin_wire_operations') IS NOT NULL")
            .fetch_one(db)
            .await?,
    )
}

async fn versioned_wire_operation(db: &mut PgConnection, key: Uuid) -> Result<bool, Error> {
    // Legacy Wallet callers also run against pre-wire schemas during upgrades.
    if !coin_wire_schema_exists(db).await? {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM wallet_coin_wire_operations WHERE operation_id=$1 AND version=2)",
    )
    .bind(key)
    .fetch_one(db)
    .await?)
}

async fn check_wire_binding(
    db: &mut PgConnection,
    key: Uuid,
    wire: &CoinWireMutation,
) -> Result<(), Error> {
    let same: Option<bool> = sqlx::query_scalar(
        "SELECT COALESCE(w.version=2 AND w.route=$2 AND w.publisher=$3 AND w.request_digest=sha256($4),false)
         FROM wallet_operations o LEFT JOIN wallet_coin_wire_operations w ON o.id=w.operation_id
         WHERE o.id=$1",
    )
    .bind(key)
    .bind(wire.route.suffix())
    .bind(wire.call.publisher.as_bytes())
    .bind(&wire.call.bytes)
    .fetch_optional(db)
    .await?;
    if same == Some(false) {
        return Err(Refusal::IdempotencyConflict.into());
    }
    Ok(())
}

async fn check_wire_reservation(
    db: &mut PgConnection,
    reservation: Uuid,
    wire: Option<&CoinWireMutation>,
) -> Result<(), Error> {
    let compatible = if let Some(wire) = wire {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM wallet_coin_wire_operations
                           WHERE operation_id=$1 AND version=2 AND route='market/offers' AND publisher=$2)",
        )
        .bind(reservation)
        .bind(wire.call.publisher.as_bytes())
        .fetch_one(db)
        .await?
    } else {
        !versioned_wire_operation(db, reservation).await?
    };
    if !compatible {
        return Err(Refusal::ReservationMissing.into());
    }
    Ok(())
}

async fn check_settlement_scope(
    db: &mut PgConnection,
    reservation: Uuid,
    seller: Uuid,
    buyer: Uuid,
    wire: &CoinWireMutation,
) -> Result<(), Error> {
    let allowed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM wallet_reservations r
           JOIN wallet_operations o ON o.id=r.id
           JOIN wallet_coin_wire_operations w ON w.operation_id=o.id
           JOIN wallet_coin_wire_intents i ON i.operation_id=o.id
           WHERE r.id=$1 AND r.account_id=$2 AND o.account_id=r.account_id
             AND o.kind='reserve' AND o.amount=r.amount AND o.reason LIKE 'gold-price:%'
             AND w.version=2 AND w.route='market/offers' AND w.publisher=$4
             AND i.route=w.route AND i.publisher=w.publisher AND i.account_id=r.account_id
             AND i.consumed_at IS NOT NULL
             AND (i.settlement_buyer_id IS NULL OR i.settlement_buyer_id=$3))",
    )
    .bind(reservation)
    .bind(seller)
    .bind(buyer)
    .bind(wire.call.publisher.as_bytes())
    .fetch_one(db)
    .await?;
    if !allowed {
        return Err(Refusal::ReservationMissing.into());
    }
    Ok(())
}

async fn check_timed_refusal_proof(
    tx: &mut Transaction<'_, Postgres>,
    key: Uuid,
    account: Uuid,
    wire: &CoinWireMutation,
) -> Result<(), Error> {
    let proof = wire.proof(key, account).ok_or(Refusal::AuditDenied)?;
    if !proof.check(tx, false).await? {
        return Err(Refusal::AuditDenied.into());
    }
    Ok(())
}

async fn check_wire_maturity_refusal(
    tx: &mut Transaction<'_, Postgres>,
    key: Uuid,
    account: Uuid,
    wire: Option<&CoinWireMutation>,
    allocation: &Result<(), Error>,
) -> Result<(), Error> {
    if let Some(wire) = wire
        && matches!(
            allocation,
            Err(Error::Refused(Refusal::CoinsPendingMaturity { .. }))
        )
    {
        check_timed_refusal_proof(tx, key, account, wire).await?;
    }
    Ok(())
}

/// Sample the recovery refusal under the same Wallet lock as the attempted effect.
async fn check_wire_recovery(
    tx: &mut Transaction<'_, Postgres>,
    key: Uuid,
    account: Uuid,
    amount: Option<i64>,
    wire: Option<&CoinWireMutation>,
) -> Result<(), Error> {
    let Some(wire) = wire else {
        return Ok(());
    };
    let check = outgoing::check(tx, account).await;
    if let Err(Error::Refused(Refusal::SensitiveHold { until })) = &check {
        if matches!(wire.route, Mutation::Transfer | Mutation::Offer) {
            check_timed_refusal_proof(tx, key, account, wire).await?;
        }
        let (balance, deadline) = outgoing::recovery_deadline(tx, account, amount, *until).await?;
        let _ = wire.recovery.set((balance.transferable, deadline));
    }
    check
}

// A trusted in-process offer can be reconciled on the v2 wire only when an
// existing intent binds its exact amount, price, actor and publisher.
async fn retain_direct_offer_refusal(
    db: &mut PgConnection,
    key: Uuid,
    account: Uuid,
    amount: i64,
    price: i64,
    refusal: (i64, time::OffsetDateTime),
) -> Result<(), Error> {
    let binding: Option<(Vec<u8>, Uuid, Uuid)> = sqlx::query_as(
        "SELECT publisher,intent_id,session_id FROM wallet_coin_wire_intents
         WHERE operation_id=$1 AND account_id=$2 AND route='market/offers'",
    )
    .bind(key)
    .bind(account)
    .fetch_optional(&mut *db)
    .await?;
    if let Some((publisher, intent, session)) = binding {
        let bytes = canonical::encode(&object([
            ("operation_id", text(key)),
            ("seller_account_id", text(account)),
            ("amount", text(amount)),
            ("gold_price", text(price)),
            ("intent_id", text(intent)),
            ("session_id", text(session)),
        ]))
        .map_err(|_| Refusal::TransferStateUnknown)?;
        native_intent::Proof {
            operation: key,
            account,
            route: Mutation::Offer.suffix(),
            publisher: &publisher,
            bytes: &bytes,
            intent,
            session,
        }
        .retain_maturity(db, refusal)
        .await?;
    }
    Ok(())
}

pub(crate) fn wire_member<'a>(value: &'a Value, name: &str) -> Result<&'a str, Error> {
    match value.get(name) {
        Some(Value::String(s)) => Ok(s),
        _ => Err(Refusal::InvalidIdentifier.into()),
    }
}

pub(crate) fn wire_id(value: &str, key: bool) -> Result<Uuid, Error> {
    let id = Uuid::parse_str(value).map_err(|_| Refusal::InvalidIdentifier)?;
    valid_id(id)?;
    if key {
        valid_key(id)?;
        if id.get_variant() != uuid::Variant::RFC4122 {
            return Err(Refusal::InvalidIdentifier.into());
        }
    }
    if value != id.to_string() {
        return Err(Refusal::InvalidIdentifier.into());
    }
    Ok(id)
}

pub(crate) fn wire_amount(value: &Value, name: &str) -> Result<i64, Error> {
    let raw = wire_member(value, name)?;
    let amount: i64 = raw.parse().map_err(|_| Refusal::InvalidAmount)?;
    if amount <= 0 || raw != amount.to_string() {
        return Err(Refusal::InvalidAmount.into());
    }
    Ok(amount)
}

fn wire_history_page(query: Option<&str>) -> Result<HistoryPage, Error> {
    let mut page = HistoryPage::default();
    let mut members = std::collections::HashSet::new();
    for pair in query.into_iter().flat_map(|q| q.split('&')) {
        let (key, value) = pair.split_once('=').ok_or(Refusal::InvalidPage)?;
        if !members.insert(key) {
            return Err(Refusal::InvalidPage.into());
        }
        match key {
            "cursor" if value.is_empty() => {}
            "cursor" => page.before = Some(wire_id(value, true)?),
            "limit" => {
                page.limit = value.parse().map_err(|_| Refusal::InvalidPage)?;
                if value != page.limit.to_string() {
                    return Err(Refusal::InvalidPage.into());
                }
            }
            _ => return Err(Refusal::InvalidPage.into()),
        }
    }
    Ok(page)
}

fn wire_timestamp(date: time::OffsetDateTime) -> String {
    let utc = date.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}Z",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second(),
        utc.nanosecond()
    )
}

fn wire_timed_refusal(
    status: StatusCode,
    code: &str,
    transferable: i64,
    date: time::OffsetDateTime,
) -> Response {
    v2::response(
        status,
        &object([
            ("result", text(code)),
            ("transferable", text(transferable)),
            ("eligible_at", text(wire_timestamp(date))),
        ]),
        false,
    )
}

pub(crate) fn wire_error(error: Error) -> Response {
    let (status, code) = match error {
        Error::Refused(Refusal::CoinsPendingMaturity {
            transferable,
            eligible_at,
        }) => {
            return wire_timed_refusal(
                StatusCode::CONFLICT,
                "coins_pending_maturity",
                transferable,
                eligible_at,
            );
        }
        Error::Refused(Refusal::MarketRestoreFenced) => {
            (StatusCode::CONFLICT, "market_restore_fenced")
        }
        Error::Refused(Refusal::MarketNoSettlement) => (StatusCode::CONFLICT, "no_settlement"),
        Error::Refused(Refusal::MarketEvidenceIncomplete) => {
            (StatusCode::CONFLICT, "market_evidence_incomplete")
        }
        Error::Refused(Refusal::InsufficientFunds | Refusal::ReservationSettled) => {
            (StatusCode::CONFLICT, "insufficient_transferable")
        }
        Error::Refused(Refusal::AccountDenied) => (StatusCode::CONFLICT, "account_inactive"),
        Error::Refused(
            Refusal::TransferBlocked | Refusal::DebtOutstanding | Refusal::OutgoingFrozen,
        ) => (StatusCode::CONFLICT, "transfer_blocked"),
        Error::Refused(Refusal::AuditDenied) => {
            (StatusCode::CONFLICT, "outgoing_confirmation_required")
        }
        Error::Refused(Refusal::IdempotencyConflict) => {
            (StatusCode::CONFLICT, "idempotency_conflict")
        }
        Error::Refused(Refusal::UnknownAccount) => {
            (StatusCode::UNPROCESSABLE_ENTITY, "unknown_account")
        }
        Error::Storage(_)
        | Error::Refused(
            Refusal::Disabled
            | Refusal::TransferStateUnknown
            | Refusal::PurchaseEvidenceRequired
            | Refusal::SensitiveHold { .. },
        ) => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        _ => (StatusCode::UNPROCESSABLE_ENTITY, "invalid"),
    };
    v2::result(status, code)
}
