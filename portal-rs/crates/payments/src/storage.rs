use oteryn_db::outbox;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::{
    AccountReader, AccountState, Amount, Error, Intent, IntentState, PaymentFlags, PaymentProvider,
    TopUpJob, core::identifier,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookOutcome {
    Applied,
    Replay,
}

/// Callers provide account policy and the provider.
#[derive(Debug)]
pub struct Payments<P, A> {
    pool: PgPool,
    provider: P,
    accounts: A,
    flags: PaymentFlags,
    browser_topup_recovery: bool,
    browser_refunds: bool,
    native_refunds: bool,
}

/// Discover the immutable intent owner before taking the intent row. Staff
/// reconciliation retains accounts before its intent read, so every provider
/// and delivery path must use the same edge. Eligibility is checked later,
/// after the retained intent wait, through the owning policy.
pub(crate) async fn prepare_intent_account(
    connection: &mut sqlx::PgConnection,
    intent: Uuid,
    provider: &str,
) -> Result<Uuid, Error> {
    oteryn_db::mutation_budget(connection).await?;
    let account: Uuid =
        sqlx::query_scalar("SELECT account_id FROM payment_intents WHERE id=$1 AND provider=$2")
            .bind(intent)
            .bind(provider)
            .fetch_optional(&mut *connection)
            .await?
            .ok_or(Error::NotFound)?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
        .bind(account)
        .execute(connection)
        .await?;
    Ok(account)
}

impl<P: PaymentProvider, A: AccountReader> Payments<P, A> {
    pub fn new(pool: PgPool, provider: P, accounts: A, flags: PaymentFlags) -> Self {
        let browser_topup_recovery = browser_topups_enabled();
        Self {
            pool,
            provider,
            accounts,
            flags,
            browser_topup_recovery,
            browser_refunds: browser_topup_recovery && oteryn_wallet::coin_maturity_enabled(),
            native_refunds: native_test_refunds_enabled(),
        }
    }

    fn enabled(&self) -> Result<(), Error> {
        if !self.flags.enabled {
            return Err(Error::Disabled);
        }
        Ok(())
    }

    /// Only a read `Active` admits; a read non-active state denies. A failed read
    /// (timeout, storage error) is `Unavailable`: retryable, never a denial.
    async fn eligible(&self, account_id: Uuid) -> Result<(), Error> {
        match self.accounts.state(account_id).await {
            Ok(AccountState::Active) => Ok(()),
            Ok(_) => Err(Error::AccountDenied),
            Err(_) => Err(Error::Unavailable),
        }
    }

    pub async fn create_intent(&self, account_id: Uuid, amount: Amount) -> Result<Intent, Error> {
        self.enabled()?;
        amount.validate()?;
        if account_id.is_nil() {
            return Err(Error::InvalidInput);
        }
        identifier(self.provider.name())?;
        self.eligible(account_id).await?;
        let id = oteryn_core::new_id();
        let reference = self.provider.create_intent(id, &amount).await?;
        identifier(&reference)?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO payment_intents (id, account_id, provider, provider_reference, amount, currency, state) VALUES ($1,$2,$3,$4,$5,$6,'created')")
            .bind(id).bind(account_id).bind(self.provider.name()).bind(&reference)
            .bind(amount.minor_units).bind(&amount.currency).execute(&mut *tx).await?;
        IntentState::Created.transition(IntentState::Pending)?;
        sqlx::query(
            "UPDATE payment_intents SET state = 'pending', updated_at = now() WHERE id = $1",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Intent {
            id,
            account_id,
            amount,
            state: IntentState::Pending,
            provider_reference: reference,
        })
    }

    /// Idempotent creation under a caller-reserved UUIDv7 intent ID, which is also
    /// the provider creation key. A replay returns the stored intent when account
    /// and amount match; a different binding is refused.
    pub async fn ensure_intent(
        &self,
        id: Uuid,
        account_id: Uuid,
        amount: Amount,
    ) -> Result<Intent, Error> {
        self.enabled()?;
        amount.validate()?;
        if account_id.is_nil() || id.get_version_num() != 7 {
            return Err(Error::InvalidInput);
        }
        identifier(self.provider.name())?;
        let existing = |intent: Intent| {
            if intent.account_id == account_id && intent.amount == amount {
                Ok(intent)
            } else {
                Err(Error::InvalidInput)
            }
        };
        match self.intent(id).await {
            Ok(intent) => return existing(intent),
            Err(Error::NotFound) => {}
            Err(error) => return Err(error),
        }
        self.eligible(account_id).await?;
        let reference = self.provider.create_intent(id, &amount).await?;
        identifier(&reference)?;
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        match self.accounts.state_in(&mut tx, account_id).await {
            Ok(AccountState::Active) => {}
            Ok(_) => return Err(Error::AccountDenied),
            Err(_) => return Err(Error::Unavailable),
        }
        let inserted = sqlx::query("INSERT INTO payment_intents (id, account_id, provider, provider_reference, amount, currency, state) VALUES ($1,$2,$3,$4,$5,$6,'created') ON CONFLICT DO NOTHING")
            .bind(id).bind(account_id).bind(self.provider.name()).bind(&reference)
            .bind(amount.minor_units).bind(&amount.currency).execute(&mut *tx).await?.rows_affected();
        let intent = if inserted == 1 {
            // A checkout can finish creating its intent while expiry is running.
            // Take the order lock after inserting the intent, as webhooks do.
            let cancelled: Option<bool> = sqlx::query_scalar(
                "SELECT cancelled_at IS NOT NULL FROM coin_purchase_orders
                 WHERE payment_intent_id=$1 FOR UPDATE",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            if cancelled == Some(true) {
                return Err(Error::IllegalTransition);
            }
            IntentState::Created.transition(IntentState::Pending)?;
            sqlx::query(
                "UPDATE payment_intents SET state = 'pending', updated_at = now() WHERE id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            Intent {
                id,
                account_id,
                amount,
                state: IntentState::Pending,
                provider_reference: reference,
            }
        } else {
            existing(self.intent_in(&mut tx, id).await?)?
        };
        tx.commit().await?;
        Ok(intent)
    }

    pub async fn intent(&self, id: Uuid) -> Result<Intent, Error> {
        self.enabled()?;
        self.read_intent(id, None).await
    }

    /// Read an existing checkout for its owner during a pause in new payments.
    /// The account eligibility check still applies.
    pub async fn checkout_status(&self, id: Uuid, owner: Uuid) -> Result<Intent, Error> {
        self.read_intent(id, Some(owner)).await
    }

    async fn read_intent(&self, id: Uuid, owner: Option<Uuid>) -> Result<Intent, Error> {
        let row = sqlx::query(
            "SELECT account_id,amount,currency,state,provider_reference FROM payment_intents
             WHERE id=$1 AND provider=$2 AND ($3::uuid IS NULL OR account_id=$3)",
        )
        .bind(id)
        .bind(self.provider.name())
        .bind(owner)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::NotFound)?;
        let account_id = row.try_get("account_id")?;
        self.eligible(account_id).await?;
        Ok(Intent {
            id,
            account_id,
            amount: Amount {
                minor_units: row.try_get("amount")?,
                currency: row.try_get("currency")?,
            },
            state: IntentState::parse(row.try_get("state")?)?,
            provider_reference: row.try_get("provider_reference")?,
        })
    }

    /// Read and authorize without acquiring a second pool connection.
    pub async fn intent_in(
        &self,
        connection: &mut sqlx::PgConnection,
        id: Uuid,
    ) -> Result<Intent, Error> {
        self.enabled()?;
        let prepared = prepare_intent_account(connection, id, self.provider.name()).await?;
        let row = sqlx::query("SELECT account_id, amount, currency, state, provider_reference FROM payment_intents WHERE id=$1 AND provider=$2 FOR SHARE")
            .bind(id).bind(self.provider.name()).fetch_optional(&mut *connection).await?.ok_or(Error::NotFound)?;
        let account_id = row.try_get("account_id")?;
        if account_id != prepared {
            return Err(Error::InvalidInput);
        }
        if self.accounts.state_in(connection, account_id).await? != AccountState::Active {
            return Err(Error::AccountDenied);
        }
        Ok(Intent {
            id,
            account_id,
            amount: Amount {
                minor_units: row.try_get("amount")?,
                currency: row.try_get("currency")?,
            },
            state: IntentState::parse(row.try_get("state")?)?,
            provider_reference: row.try_get("provider_reference")?,
        })
    }

    /// Validate the credit a staff refund would reverse while the caller
    /// holds the intent lock. Undelivered intents keep the existing rail.
    pub async fn ensure_refundable_credit_in(
        &self,
        db: &mut sqlx::PgConnection,
        intent: &Intent,
    ) -> Result<(), Error> {
        self.enabled()?;
        let credited: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM wallet_operations WHERE id=$1 AND kind='top_up')",
        )
        .bind(intent.id)
        .fetch_one(&mut *db)
        .await?;
        if !credited {
            return Ok(());
        }
        if self.provider.name() == "test" {
            if self.browser_refunds
                && browser_credit(db, intent.id, intent.account_id, &intent.amount)
                    .await?
                    .is_some()
            {
                return Ok(());
            }
            if self.native_refunds && crate::coin_store::sandbox_receipt_in(db, intent).await? {
                return Ok(());
            }
        }
        Err(Error::IllegalTransition)
    }

    /// Validation, state change, invoice and outbox enqueue commit together.
    /// Duplicate captures can recover an interrupted browser checkout without
    /// creating another invoice or delivery job.
    pub async fn webhook(&self, body: &[u8], signature: &[u8]) -> Result<WebhookOutcome, Error> {
        self.enabled()?;
        if body.len() > 65536 {
            return Err(Error::InvalidInput);
        }
        self.provider.verify_webhook_signature(body, signature)?;
        let event = self.provider.parse_event(body)?;
        event.validate()?;
        identifier(self.provider.name())?;
        let mut tx = self.pool.begin().await?;
        let prepared_account =
            prepare_intent_account(&mut tx, event.intent_id, self.provider.name()).await?;
        // Lock before inserting an event: distinct concurrent events cannot upgrade FK locks.
        let row = sqlx::query("SELECT account_id, amount, currency, state, provider_reference FROM payment_intents WHERE id=$1 AND provider=$2 FOR UPDATE")
            .bind(event.intent_id).bind(self.provider.name()).fetch_optional(&mut *tx).await?.ok_or(Error::NotFound)?;
        if row.try_get::<Uuid, _>("account_id")? != prepared_account {
            return Err(Error::InvalidInput);
        }
        // Native coin orders apply their own events (`CoinPurchases::webhook`).
        let coin: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM coin_purchase_orders WHERE payment_intent_id=$1)",
        )
        .bind(event.intent_id)
        .fetch_one(&mut *tx)
        .await?;
        if coin {
            return Err(Error::NotFound);
        }
        let event_key = oteryn_core::new_id();
        let digest: [u8; 32] = Sha256::digest(body).into();
        let inserted = sqlx::query("INSERT INTO payment_events (id, provider, provider_event_id, intent_id, state) VALUES ($1,$2,$3,$4,$5) ON CONFLICT (provider,provider_event_id) DO NOTHING")
            .bind(event_key).bind(self.provider.name()).bind(&event.event_id).bind(event.intent_id).bind(event.state.as_str())
            .execute(&mut *tx).await?.rows_affected();
        let amount: i64 = row.try_get("amount")?;
        let currency: String = row.try_get("currency")?;
        let account_id: Uuid = row.try_get("account_id")?;
        if amount != event.amount.minor_units
            || currency != event.amount.currency
            || row.try_get::<String, _>("provider_reference")? != event.provider_reference
        {
            return Err(Error::InvalidInput);
        }
        if inserted == 0 {
            let same: bool = sqlx::query_scalar("SELECT intent_id=$3 AND state=$4 AND (browser_reversal_digest IS NULL OR browser_reversal_digest=$5)
                 FROM payment_events WHERE provider=$1 AND provider_event_id=$2")
                .bind(self.provider.name()).bind(&event.event_id).bind(event.intent_id).bind(event.state.as_str())
                .bind(&digest[..])
                .fetch_one(&mut *tx).await?;
            if !same {
                return Err(Error::InvalidInput);
            }
            if self.browser_topup_recovery
                && self.provider.name() == "test"
                && event.state == IntentState::Succeeded
                && IntentState::parse(row.try_get("state")?)? == IntentState::Succeeded
                && !approved_refund_in(&mut tx, event.intent_id).await?
            {
                recover_dead_browser_topup(&mut tx, event.intent_id, account_id, amount, &currency)
                    .await?;
            }
            tx.commit().await?;
            return Ok(WebhookOutcome::Replay);
        }
        let (browser_reversal, delivered) = if matches!(
            event.state,
            IntentState::Refunded | IntentState::Chargeback
        ) {
            // The delivery worker takes the same intent lock before crediting.
            let (browser, delivered): (bool, bool) = sqlx::query_as(
                "SELECT EXISTS(SELECT 1 FROM store_web_topups WHERE COALESCE(payment_intent_id,intended_payment_intent_id)=$1),
                        EXISTS(SELECT 1 FROM wallet_operations WHERE id=$1 AND kind='top_up')",
            )
            .bind(event.intent_id)
            .fetch_one(&mut *tx)
            .await?;
            if (browser && delivered && !(self.browser_refunds && self.provider.name() == "test"))
                || (!browser && event.state == IntentState::Refunded)
            {
                return Err(Error::IllegalTransition);
            }
            (browser, browser && delivered)
        } else {
            (false, false)
        };
        IntentState::parse(row.try_get("state")?)?.transition(event.state)?;
        let state = if browser_reversal {
            self.accounts.refund_state_in(&mut tx, account_id).await
        } else {
            self.accounts.state_in(&mut tx, account_id).await
        };
        match state {
            Ok(AccountState::Active) => {}
            Ok(_) => return Err(Error::AccountDenied),
            Err(_) => return Err(Error::Unavailable),
        }
        if event.state == IntentState::Succeeded {
            let coins: Option<i64> = sqlx::query_scalar(
                "SELECT coins FROM store_web_topups WHERE COALESCE(payment_intent_id,intended_payment_intent_id)=$1 AND account_id=$2 FOR SHARE",
            )
            .bind(event.intent_id)
            .bind(account_id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(coins) = coins {
                check_wallet_capacity(&mut tx, account_id, coins).await?;
            }
        }
        if delivered {
            reverse_browser_credit(&mut tx, &event, event_key, account_id).await?;
            sqlx::query("UPDATE payment_events SET browser_reversal_digest=$2 WHERE id=$1")
                .bind(event_key)
                .bind(&digest[..])
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("UPDATE payment_intents SET state=$2, updated_at=now() WHERE id=$1")
            .bind(event.intent_id)
            .bind(event.state.as_str())
            .execute(&mut *tx)
            .await?;
        if event.state == IntentState::Succeeded {
            sqlx::query("INSERT INTO invoices (id,intent_id,account_id,amount,currency) VALUES ($1,$2,$3,$4,$5)")
                .bind(oteryn_core::new_id()).bind(event.intent_id).bind(account_id).bind(amount).bind(&currency).execute(&mut *tx).await?;
            let payload = serde_json::to_string(&TopUpJob {
                intent_id: event.intent_id,
                account_id,
                amount,
                currency,
            })
            .map_err(|_| Error::InvalidInput)?;
            outbox::enqueue(
                &mut tx,
                "wallet.top_up",
                &payload,
                &event.intent_id.to_string(),
                outbox::OffsetDateTime::now_utc(),
                10,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(WebhookOutcome::Applied)
    }
}

/// The caller holds the intent lock shared by delivery and refunds. Repair
/// and requeue together, once, using the original job and its wallet key.
async fn recover_dead_browser_topup(
    db: &mut sqlx::PgConnection,
    intent: Uuid,
    account: Uuid,
    amount: i64,
    currency: &str,
) -> Result<(), Error> {
    // Keep the claim counter monotonic so an expired claim cannot finish a
    // revived job. The existing wallet worker still authorizes the credit.
    sqlx::query(
        "WITH dead_job AS (
             SELECT id FROM outbox
             WHERE kind='wallet.top_up' AND idempotency_key=$1::uuid::text
               AND state='dead' AND attempts < 100
               AND payload=jsonb_build_object(
                   'intent_id',$1::uuid,'account_id',$2::uuid,'amount',$3::bigint,'currency',$4::text)
             FOR UPDATE
         ), linked AS (
             UPDATE store_web_topups AS checkout
             SET payment_intent_id=$1, updated_at=now()
             FROM dead_job
             WHERE checkout.intended_payment_intent_id=$1 AND checkout.payment_intent_id IS NULL
               AND checkout.account_id=$2 AND checkout.minor_units=$3 AND checkout.currency=$4
               AND NOT EXISTS (SELECT 1 FROM store_web_topups WHERE payment_intent_id=$1)
               AND NOT EXISTS (SELECT 1 FROM wallet_operations WHERE id=$1)
             RETURNING checkout.operation_id, dead_job.id AS job_id
         ), revived AS (
             UPDATE outbox AS job
             SET state='pending', run_after=now(), updated_at=now(),
                 max_attempts=LEAST(job.attempts + job.max_attempts, 100)
             FROM linked WHERE job.id=linked.job_id
             RETURNING job.id, linked.operation_id
         )
         INSERT INTO audit_log(actor,action,target,before,after,request_id)
         SELECT NULL,'wallet.top_up.recovered',$1::uuid::text,
                jsonb_build_object('job',id,'state','dead'),
                jsonb_build_object('job',id,'state','pending','checkout',operation_id),
                id
         FROM revived",
    )
    .bind(intent)
    .bind(account)
    .bind(amount)
    .bind(currency)
    .execute(db)
    .await?;
    Ok(())
}

fn browser_topups_enabled() -> bool {
    std::env::var("OTERYN_ENV").as_deref() == Ok("testing")
        && std::env::var("OTERYN_SHOP_TEST_PAYMENTS_ENABLED").as_deref() == Ok("true")
        && std::env::var("OTERYN_WALLET_ENABLED").as_deref() == Ok("true")
}

pub(crate) fn native_test_refunds_enabled() -> bool {
    oteryn_wallet::coin_maturity_enabled()
        && matches!(
            std::env::var("OTERYN_ENV").as_deref(),
            Ok("testing" | "preprod")
        )
        && std::env::var("PORTAL_COIN_PURCHASES_ENABLED").as_deref() == Ok("true")
        && std::env::var("PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED").as_deref() == Ok("true")
        && std::env::var("OTERYN_WALLET_ENABLED").as_deref() == Ok("true")
}

/// Called with a payment intent lock. A definitive refusal releases the
/// delivery fence, while a queued, in-flight or dispatched refund retains it.
pub async fn approved_refund_in(
    db: &mut sqlx::PgConnection,
    intent: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM commerce_refunds r JOIN commerce_operations o ON o.id=r.operation_id
         WHERE r.intent_id=$1 AND
              (r.provider_reference IS NOT NULL OR o.result->>'refund_outcome' IS DISTINCT FROM 'refused'))",
    )
    .bind(intent)
    .fetch_one(db)
    .await
}

async fn browser_credit(
    db: &mut sqlx::PgConnection,
    intent: Uuid,
    payer: Uuid,
    amount: &Amount,
) -> Result<Option<(Uuid, i64)>, Error> {
    Ok(sqlx::query_as(
        "SELECT i.id,t.coins FROM store_web_topups t
         JOIN invoices i ON i.intent_id=t.payment_intent_id AND i.account_id=t.account_id
             AND i.amount=t.minor_units AND i.currency=t.currency
         JOIN wallet_operations w ON w.id=i.intent_id AND w.account_id=i.account_id
             AND w.kind='top_up' AND w.amount=t.coins AND w.reference_id=w.account_id
             AND w.reason='wallet-top-up:' || w.id::text
         JOIN wallet_entries e ON e.operation_id=w.id AND e.account_id=w.account_id
             AND e.available_delta=t.coins AND e.reserved_delta=0
         WHERE i.intent_id=$1 AND i.account_id=$2 AND i.amount=$3 AND i.currency=$4
         FOR SHARE OF t",
    )
    .bind(intent)
    .bind(payer)
    .bind(amount.minor_units)
    .bind(&amount.currency)
    .fetch_optional(db)
    .await?)
}

/// The caller holds the original intent lock, shared with top-up delivery.
async fn reverse_browser_credit(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event: &crate::PaymentEvent,
    key: Uuid,
    payer: Uuid,
) -> Result<(), Error> {
    let (receipt, coins) = browser_credit(tx, event.intent_id, payer, &event.amount)
        .await?
        .ok_or(Error::InvalidInput)?;
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(payer)
        .fetch_one(&mut **tx)
        .await?;
    let reversed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM browser_topup_reversals WHERE intent_id=$1 AND receipt_id=$2)",
    )
    .bind(event.intent_id)
    .bind(receipt)
    .fetch_one(&mut **tx)
    .await?;
    if reversed {
        // A verified refund can advance to chargeback with the same receipt.
        return Ok(());
    }
    let debited =
        oteryn_wallet::bazaar_funding::reverse_purchase_in(tx, key, payer, event.intent_id, coins)
            .await
            .map_err(crate::coin_store::wallet_error)?;
    sqlx::query(
        "INSERT INTO browser_topup_reversals(id,intent_id,receipt_id,payer,coins,debited)
         VALUES($1,$2,$3,$4,$5,$6)",
    )
    .bind(key)
    .bind(event.intent_id)
    .bind(receipt)
    .bind(payer)
    .bind(coins)
    .bind(debited)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
         VALUES(NULL,'wallet.top_up.reversed',$1,'null',
                jsonb_build_object('receipt',$2::uuid,'coins',$3::bigint,'debited',$4::bigint),$5)",
    )
    .bind(event.intent_id.to_string())
    .bind(receipt)
    .bind(coins)
    .bind(debited)
    .bind(key)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Serialize the checkout decision with wallet mutations. Include reserved
/// coins and capacity already promised to incoming payouts.
async fn check_wallet_capacity(
    tx: &mut sqlx::PgConnection,
    account: Uuid,
    coins: i64,
) -> Result<(), Error> {
    if !(1..=oteryn_wallet::MAX_BALANCE).contains(&coins) {
        return Err(Error::InvalidInput);
    }
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(account)
        .fetch_one(&mut *tx)
        .await?;
    let held: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM coin_purchase_holds WHERE account_id=$1)")
            .bind(account)
            .fetch_one(&mut *tx)
            .await?;
    if held {
        return Err(Error::AccountDenied);
    }
    let incoming = oteryn_wallet::incoming_capacity_with_topup_in(tx, account, coins)
        .await
        .map_err(|error| match error {
            oteryn_wallet::Error::Refused(_) => Error::InvalidInput,
            oteryn_wallet::Error::Storage(_) => Error::Unavailable,
        })?;
    let fits: bool = sqlx::query_scalar(
        "SELECT COALESCE(sum(available_delta),0) + COALESCE(sum(reserved_delta),0) + $2::bigint <= $3::bigint FROM wallet_entries WHERE account_id=$1",
    ).bind(account).bind(incoming).bind(oteryn_wallet::MAX_BALANCE).fetch_one(tx).await?;
    if !fits {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        PaymentEvent, TestProvider,
        coin_store::{CoinHost, Debit, TestCoinHost},
    };
    use sqlx::{AssertSqlSafe, PgConnection, postgres::PgPoolOptions};

    struct Active;
    impl AccountReader for Active {
        async fn state(&self, _: Uuid) -> Result<AccountState, Error> {
            Ok(AccountState::Active)
        }

        async fn state_in(&self, _: &mut PgConnection, _: Uuid) -> Result<AccountState, Error> {
            Ok(AccountState::Active)
        }
    }

    async fn browser_test_pool(
        prefix: &str,
    ) -> Result<(PgPool, PgPool, String), Box<dyn std::error::Error>> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let admin = PgPool::connect(&url).await?;
        let schema = format!("{prefix}_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let pool = PgPoolOptions::new()
            .after_connect({
                let schema = schema.clone();
                move |db, _| {
                    let schema = schema.clone();
                    Box::pin(async move {
                        sqlx::query("SELECT set_config('search_path',$1,false)")
                            .bind(schema)
                            .execute(db)
                            .await?;
                        Ok(())
                    })
                }
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok((pool, admin, schema))
    }

    #[tokio::test]
    async fn signed_browser_capture_replay_revives_the_original_dead_topup()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pool, admin, schema) = browser_test_pool("browser_topup_replay").await?;
        let provider = TestProvider::new(&[42; 32])?;
        let mut payments = Payments::new(
            pool.clone(),
            provider.clone(),
            Active,
            PaymentFlags { enabled: true },
        );
        payments.browser_topup_recovery = false;
        let payer = Uuid::now_v7();
        let amount = Amount {
            minor_units: 149,
            currency: "EUR".to_owned(),
        };
        let intent = payments.create_intent(payer, amount.clone()).await?;
        sqlx::query(
            "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,
                 minor_units,currency,intended_payment_intent_id) VALUES($1,$2,'test-package',25,$3,$4,$1)",
        )
        .bind(intent.id)
        .bind(payer)
        .bind(amount.minor_units)
        .bind(&amount.currency)
        .execute(&pool)
        .await?;
        let mut event = PaymentEvent {
            event_id: "test-capture".to_owned(),
            intent_id: intent.id,
            provider_reference: intent.provider_reference,
            amount,
            state: IntentState::Succeeded,
        };
        let body = serde_json::to_vec(&event)?;
        let signature = provider.sign(&body)?;
        assert_eq!(
            payments.webhook(&body, &signature).await?,
            WebhookOutcome::Applied
        );

        sqlx::query("UPDATE outbox SET attempts=max_attempts-1 WHERE kind='wallet.top_up'")
            .execute(&pool)
            .await?;
        let original = outbox::claim(&pool, 1, 30).await?.remove(0);
        assert!(outbox::finish(&pool, &original, Some("top-up checkout missing"), false).await?);
        assert_eq!(
            payments.webhook(&body, &signature).await?,
            WebhookOutcome::Replay
        );
        assert!(outbox::claim(&pool, 1, 30).await?.is_empty());

        payments.browser_topup_recovery = true;
        assert!(matches!(
            payments.webhook(&body, &[0; 32]).await,
            Err(Error::BadSignature)
        ));
        event.amount.minor_units += 1;
        let wrong = serde_json::to_vec(&event)?;
        assert!(matches!(
            payments.webhook(&wrong, &provider.sign(&wrong)?).await,
            Err(Error::InvalidInput)
        ));
        assert!(outbox::claim(&pool, 1, 30).await?.is_empty());
        let link: Option<Uuid> = sqlx::query_scalar(
            "SELECT payment_intent_id FROM store_web_topups WHERE operation_id=$1",
        )
        .bind(intent.id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(link, None);

        let (first, second) = tokio::join!(
            payments.webhook(&body, &signature),
            payments.webhook(&body, &signature)
        );
        assert_eq!(first?, WebhookOutcome::Replay);
        assert_eq!(second?, WebhookOutcome::Replay);
        let link: Option<Uuid> = sqlx::query_scalar(
            "SELECT payment_intent_id FROM store_web_topups WHERE operation_id=$1",
        )
        .bind(intent.id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(link, Some(intent.id));
        let revived = outbox::claim(&pool, 1, 30).await?.remove(0);
        assert_eq!(revived.id, original.id);
        assert_eq!(revived.payload, original.payload);
        assert_eq!(revived.attempts, original.attempts + 1);
        assert!(!outbox::finish(&pool, &original, None, false).await?);
        assert!(outbox::finish(&pool, &revived, None, false).await?);
        assert_eq!(
            payments.webhook(&body, &signature).await?,
            WebhookOutcome::Replay
        );
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM invoices), (SELECT count(*) FROM outbox),
                    (SELECT count(*) FROM audit_log WHERE action='wallet.top_up.recovered')",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(counts, (1, 1, 1));
        assert!(outbox::claim(&pool, 1, 30).await?.is_empty());

        pool.close().await;
        sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn verified_browser_refund_binds_receipt_and_recovers_spent_credit_as_debt()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pool, admin, schema) = browser_test_pool("browser_reversal").await?;
        let provider = TestProvider::new(&[42; 32])?;
        let mut payments = Payments::new(
            pool.clone(),
            provider.clone(),
            Active,
            PaymentFlags { enabled: true },
        );
        payments.browser_refunds = false;
        let payer = Uuid::now_v7();
        let amount = Amount {
            minor_units: 149,
            currency: "EUR".to_owned(),
        };
        let intent = payments.create_intent(payer, amount.clone()).await?;
        let paused = Payments::new(
            pool.clone(),
            provider.clone(),
            Active,
            PaymentFlags { enabled: false },
        );
        assert!(matches!(
            paused.intent(intent.id).await,
            Err(Error::Disabled)
        ));
        assert_eq!(
            paused.checkout_status(intent.id, payer).await?.state,
            intent.state
        );
        assert!(matches!(
            paused.checkout_status(intent.id, Uuid::now_v7()).await,
            Err(Error::NotFound)
        ));
        sqlx::query(
            "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,
                 minor_units,currency,payment_intent_id) VALUES($1,$2,'test-package',25,$3,$4,$1)",
        )
        .bind(intent.id)
        .bind(payer)
        .bind(amount.minor_units)
        .bind(&amount.currency)
        .execute(&pool)
        .await?;
        let mut event = PaymentEvent {
            event_id: "test-credit".to_owned(),
            intent_id: intent.id,
            provider_reference: intent.provider_reference,
            amount,
            state: IntentState::Succeeded,
        };
        let body = serde_json::to_vec(&event)?;
        payments.webhook(&body, &provider.sign(&body)?).await?;
        let wallet = TestCoinHost(pool.clone());
        let mut tx = pool.begin().await?;
        wallet.credit_in(&mut tx, intent.id, payer, 25).await?;
        assert_eq!(
            wallet
                .reverse_in(&mut tx, Uuid::now_v7(), payer, 15)
                .await?,
            Debit::Debited
        );
        tx.commit().await?;

        event.event_id = "test-refund".to_owned();
        event.state = IntentState::Refunded;
        let refund = serde_json::to_vec(&event)?;
        let signature = provider.sign(&refund)?;
        assert!(matches!(
            payments.webhook(&refund, &signature).await,
            Err(Error::IllegalTransition)
        ));
        payments.browser_refunds = true;
        assert!(matches!(
            payments.webhook(&refund, &[0; 32]).await,
            Err(Error::BadSignature)
        ));
        event.amount.minor_units -= 1;
        let wrong = serde_json::to_vec(&event)?;
        assert!(matches!(
            payments.webhook(&wrong, &provider.sign(&wrong)?).await,
            Err(Error::InvalidInput)
        ));
        assert_eq!(
            payments.webhook(&refund, &signature).await?,
            WebhookOutcome::Applied
        );
        assert_eq!(
            payments.webhook(&refund, &signature).await?,
            WebhookOutcome::Replay
        );

        let mut changed = refund.clone();
        changed.push(b' ');
        assert!(matches!(
            payments.webhook(&changed, &provider.sign(&changed)?).await,
            Err(Error::InvalidInput)
        ));
        event.amount.minor_units += 1;
        event.event_id = "test-chargeback".to_owned();
        event.state = IntentState::Chargeback;
        let chargeback = serde_json::to_vec(&event)?;
        assert_eq!(
            payments
                .webhook(&chargeback, &provider.sign(&chargeback)?)
                .await?,
            WebhookOutcome::Applied
        );
        let result: (i64, i64, i64) = sqlx::query_as(
            "SELECT r.coins,r.debited,d.owed FROM browser_topup_reversals r
             JOIN invoices i ON i.id=r.receipt_id JOIN coin_outstanding_debts d ON d.reversal_id=r.id
             WHERE i.intent_id=$1",
        )
        .bind(intent.id).fetch_one(&pool).await?;
        assert_eq!(result, (25, 10, 15));
        assert_eq!(wallet.wallet(payer).await?.available, 0);
        let mut tx = pool.begin().await?;
        wallet.credit_in(&mut tx, Uuid::now_v7(), payer, 20).await?;
        assert_eq!(oteryn_wallet::outstanding_debt(&mut tx, payer).await?, 0);
        tx.commit().await?;
        assert_eq!(wallet.wallet(payer).await?.available, 5);

        pool.close().await;
        sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await?;
        Ok(())
    }
}
