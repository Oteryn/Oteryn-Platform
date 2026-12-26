use oteryn_db::outbox;
use oteryn_web::session::BrowserSession;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::{
    AccountReader, AccountState, Amount, Error, Intent, IntentState, PaymentFlags, PaymentProvider,
    TopUpJob, core::identifier,
};

const TOP_UP_ATTEMPTS: i32 = 10;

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
    browser_top_up_recovery: bool,
    browser_refunds: bool,
    browser_reversals: bool,
    native_refunds: bool,
    /// Native test refunds without the maturity switch. It qualifies only the
    /// dispatch of a refund that staff approved before maturity was disabled.
    native_refund_rail: bool,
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
        let browser_reversals = browser_test_payments_enabled();
        Self {
            pool,
            provider,
            accounts,
            flags,
            browser_top_up_recovery: browser_reversals,
            browser_refunds: browser_reversals && oteryn_wallet::coin_maturity_enabled(),
            browser_reversals,
            native_refunds: native_test_refunds_enabled(),
            native_refund_rail: native_test_refund_rail_enabled(),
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
        self.ensure_intent_for_session(id, account_id, amount, None)
            .await
    }

    /// Revalidate the caller's browser session before publishing a new intent.
    pub async fn ensure_intent_for_session(
        &self,
        id: Uuid,
        account_id: Uuid,
        amount: Amount,
        session: Option<&BrowserSession>,
    ) -> Result<Intent, Error> {
        self.ensure_intent_with_session(id, account_id, amount, session, async |id, amount| {
            self.provider.create_intent(id, amount).await
        })
        .await
    }

    pub(crate) async fn ensure_intent_with_session(
        &self,
        id: Uuid,
        account_id: Uuid,
        amount: Amount,
        session: Option<&BrowserSession>,
        create: impl AsyncFnOnce(Uuid, &Amount) -> Result<String, Error>,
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
        let reference = create(id, &amount).await?;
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
            // A webhook or delivery worker can see the intent as soon as this
            // transaction commits. Publish the browser checkout link with it.
            sqlx::query(
                "UPDATE store_web_topups SET payment_intent_id=$1,updated_at=now()
                 WHERE intended_payment_intent_id=$1 AND payment_intent_id IS NULL
                   AND account_id=$2 AND minor_units=$3 AND currency=$4",
            )
            .bind(id)
            .bind(account_id)
            .bind(amount.minor_units)
            .bind(&amount.currency)
            .execute(&mut *tx)
            .await?;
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
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::SessionExpired);
        }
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
        self.ensure_refundable_credit(db, intent, false).await
    }

    /// Validate an already approved refund dispatch against its original
    /// credit. Maturity gates new approvals, not the dispatch of approved ones.
    pub async fn ensure_approved_refundable_credit_in(
        &self,
        db: &mut sqlx::PgConnection,
        intent: &Intent,
    ) -> Result<(), Error> {
        self.ensure_refundable_credit(db, intent, true).await
    }

    async fn ensure_refundable_credit(
        &self,
        db: &mut sqlx::PgConnection,
        intent: &Intent,
        dispatch: bool,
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
            if self.browser_reversals
                && (self.browser_refunds || approved_refund_in(db, intent.id).await?)
                && browser_credit(db, intent.id, intent.account_id, &intent.amount)
                    .await?
                    .is_some()
            {
                return Ok(());
            }
            let approved = dispatch
                && self.native_refund_rail
                && approved_test_refund_in(db, intent.id).await?;
            if (self.native_refunds || approved)
                && crate::coin_store::sandbox_receipt_in(db, intent).await?
            {
                return Ok(());
            }
        }
        Err(Error::IllegalTransition)
    }

    /// A payer can retry a dead, already-paid browser checkout. The payment
    /// intent lock serializes the retry with credit and provider reversal.
    pub async fn retry_browser_top_up(&self, intent: Uuid, payer: Uuid) -> Result<(), Error> {
        self.enabled()?;
        if self.provider.name() != "test" || !self.browser_top_up_recovery {
            return Err(Error::Disabled);
        }
        let mut tx = self.pool.begin().await?;
        if prepare_intent_account(&mut tx, intent, self.provider.name()).await? != payer {
            return Err(Error::NotFound);
        }
        let settlement: Option<(i64, String)> = sqlx::query_as(
            "SELECT i.amount,i.currency FROM payment_intents i
             WHERE i.id=$1 AND i.account_id=$2 AND i.provider='test' AND i.state='succeeded'
               AND EXISTS (SELECT FROM payment_events e WHERE e.intent_id=i.id
                           AND e.provider=i.provider AND e.state='succeeded')
             FOR UPDATE OF i",
        )
        .bind(intent)
        .bind(payer)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((amount, currency)) = settlement {
            redrive_browser_top_up(
                &mut tx,
                &TopUpJob {
                    intent_id: intent,
                    account_id: payer,
                    amount,
                    currency,
                },
                Some(payer),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Replays preserve the original payment, invoice and job key. A verified
    /// success replay can return its dead browser credit job to the worker.
    /// Validation, payment state and outbox changes commit together.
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
        let delivery = TopUpJob {
            intent_id: event.intent_id,
            account_id,
            amount,
            currency,
        };
        let recover_browser_top_up = self.browser_top_up_recovery
            && self.provider.name() == "test"
            && event.state == IntentState::Succeeded;
        let current = IntentState::parse(row.try_get("state")?)?;
        if inserted == 0 {
            let same: bool = sqlx::query_scalar("SELECT intent_id=$3 AND state=$4 AND (browser_reversal_digest IS NULL OR browser_reversal_digest=$5)
                 FROM payment_events WHERE provider=$1 AND provider_event_id=$2")
                .bind(self.provider.name()).bind(&event.event_id).bind(event.intent_id).bind(event.state.as_str())
                .bind(&digest[..])
                .fetch_one(&mut *tx).await?;
            if !same {
                return Err(Error::InvalidInput);
            }
            if recover_browser_top_up && current == IntentState::Succeeded {
                redrive_browser_top_up(&mut tx, &delivery, None).await?;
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
            if (browser && delivered && !(self.browser_reversals && self.provider.name() == "test"))
                || (!browser && event.state == IntentState::Refunded)
            {
                return Err(Error::IllegalTransition);
            }
            (browser, browser && delivered)
        } else {
            (false, false)
        };
        current.transition(event.state)?;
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
        if recover_browser_top_up
            && let Some((checkout, false)) = reserved_browser_top_up(&mut tx, &delivery).await?
        {
            link_browser_top_up(&mut tx, checkout, delivery.intent_id).await?;
        }
        if event.state == IntentState::Succeeded {
            let coins: Option<i64> = sqlx::query_scalar(
                "SELECT coins FROM store_web_topups WHERE COALESCE(payment_intent_id,intended_payment_intent_id)=$1 AND account_id=$2 FOR UPDATE",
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
            sqlx::query(issue_receipt(&mut tx).await?)
                .bind(oteryn_core::new_id())
                .bind(event.intent_id)
                .bind(account_id)
                .bind(amount)
                .bind(&delivery.currency)
                .execute(&mut *tx)
                .await?;
            let payload = serde_json::to_string(&delivery).map_err(|_| Error::InvalidInput)?;
            outbox::enqueue(
                &mut tx,
                "wallet.top_up",
                &payload,
                &event.intent_id.to_string(),
                outbox::OffsetDateTime::now_utc(),
                TOP_UP_ATTEMPTS,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(WebhookOutcome::Applied)
    }
}

/// Resolve a reservation or an older linked checkout under the intent lock.
async fn reserved_browser_top_up(
    db: &mut sqlx::PgConnection,
    delivery: &TopUpJob,
) -> Result<Option<(Uuid, bool)>, Error> {
    Ok(sqlx::query_as(
        "SELECT t.operation_id, t.payment_intent_id IS NOT NULL FROM store_web_topups t
         WHERE (t.intended_payment_intent_id=$1 OR
                (t.intended_payment_intent_id IS NULL AND t.payment_intent_id=$1))
           AND t.account_id=$2
           AND t.minor_units=$3 AND t.currency=$4
           AND t.coins BETWEEN 1 AND $5
           AND (t.payment_intent_id IS NULL OR t.payment_intent_id=$1)
           AND NOT EXISTS (
               SELECT 1 FROM store_web_topups other
               WHERE (other.payment_intent_id=$1 OR other.intended_payment_intent_id=$1)
                 AND other.operation_id<>t.operation_id
           )
         FOR UPDATE OF t",
    )
    .bind(delivery.intent_id)
    .bind(delivery.account_id)
    .bind(delivery.amount)
    .bind(&delivery.currency)
    .bind(oteryn_wallet::MAX_BALANCE)
    .fetch_optional(db)
    .await?)
}

async fn link_browser_top_up(
    db: &mut sqlx::PgConnection,
    checkout: Uuid,
    intent: Uuid,
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE store_web_topups SET payment_intent_id=$2, updated_at=now() WHERE operation_id=$1",
    )
    .bind(checkout)
    .bind(intent)
    .execute(db)
    .await?;
    Ok(())
}

/// Recover the original job from the verified settlement under the intent lock.
async fn redrive_browser_top_up(
    db: &mut sqlx::PgConnection,
    delivery: &TopUpJob,
    actor: Option<Uuid>,
) -> Result<(), Error> {
    let Some((checkout, linked)) = reserved_browser_top_up(db, delivery).await? else {
        return Ok(());
    };
    if approved_refund_in(db, delivery.intent_id).await? {
        return Ok(());
    }
    let key = delivery.intent_id.to_string();
    let payload = serde_json::to_string(delivery).map_err(|_| Error::InvalidInput)?;
    // The verified checkout, invoice and job payload establish the binding; a
    // worker's last error can reflect a temporary storage failure or a final
    // lease expiry. Extend the original budget once. Keeping attempts
    // monotonic fences a worker whose lease expired before the replay.
    let job: Option<Uuid> = sqlx::query_scalar(
        "UPDATE outbox SET state='pending', max_attempts=max_attempts+$6,
                           run_after=now(), leased_until=NULL,last_error=NULL, updated_at=now()
         WHERE kind='wallet.top_up' AND idempotency_key=$1::uuid::text AND state='dead'
           AND attempts=max_attempts AND max_attempts=$6 AND payload=$5::text::jsonb
           AND NOT EXISTS (SELECT 1 FROM wallet_operations WHERE id=$1)
           AND EXISTS (
               SELECT 1 FROM invoices
               WHERE intent_id=$1 AND account_id=$2 AND amount=$3 AND currency=$4
           )
         RETURNING id",
    )
    .bind(delivery.intent_id)
    .bind(delivery.account_id)
    .bind(delivery.amount)
    .bind(&delivery.currency)
    .bind(payload)
    .bind(TOP_UP_ATTEMPTS)
    .fetch_optional(&mut *db)
    .await?;
    if let Some(job) = job {
        if !linked {
            link_browser_top_up(db, checkout, delivery.intent_id).await?;
        }
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             SELECT $3::uuid,'wallet.top_up.requeued',$1,
                    jsonb_build_object('job',$2::uuid,'state','dead'),
                    jsonb_build_object('job',$2::uuid,'state','pending'),$1::text::uuid
             UNION ALL
             SELECT NULL,'wallet.top_up.redriven',$1,'null'::jsonb,
                    jsonb_build_object('job',$2::uuid),$2
             WHERE $3::uuid IS NULL",
        )
        .bind(key)
        .bind(job)
        .bind(actor)
        .execute(db)
        .await?;
    }
    Ok(())
}

fn browser_test_payments_enabled() -> bool {
    std::env::var("OTERYN_ENV").as_deref() == Ok("testing")
        && std::env::var("OTERYN_SHOP_TEST_PAYMENTS_ENABLED").as_deref() == Ok("true")
        && std::env::var("OTERYN_WALLET_ENABLED").as_deref() == Ok("true")
}

pub(crate) fn native_test_refunds_enabled() -> bool {
    oteryn_wallet::coin_maturity_enabled() && native_test_refund_rail_enabled()
}

fn native_test_refund_rail_enabled() -> bool {
    matches!(
        std::env::var("OTERYN_ENV").as_deref(),
        Ok("testing" | "preprod")
    ) && std::env::var("PORTAL_COIN_PURCHASES_ENABLED").as_deref() == Ok("true")
        && std::env::var("PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED").as_deref() == Ok("true")
        && std::env::var("OTERYN_WALLET_ENABLED").as_deref() == Ok("true")
}

// The approval is immutable and bound to the delivered test intent.
async fn approved_test_refund_in(
    db: &mut sqlx::PgConnection,
    intent: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT FROM commerce_refunds r
            JOIN commerce_operations o ON o.id=r.operation_id
            JOIN payment_intents i ON i.id=r.intent_id
            WHERE i.id=$1 AND i.provider='test' AND r.provider=i.provider
              AND r.account_id=i.account_id AND r.amount=i.amount AND r.currency=i.currency
              AND o.target_id=i.id AND o.command->>'kind'='refund'
              AND o.approved_by IS NOT NULL AND o.result IS NOT NULL
              AND o.result->>'refund_outcome' IS DISTINCT FROM 'refused')",
    )
    .bind(intent)
    .fetch_one(db)
    .await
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

// Snapshot the agreed line in the existing receipt transaction. Older
// invoices keep their original amount and can use the saved order facts.
pub(crate) const ISSUE_RECEIPT: &str = "
    INSERT INTO invoices (id,intent_id,account_id,amount,currency,line_version,line_order,line_coins,line_exponent)
    SELECT $1,$2,$3,$4,$5,CASE WHEN l.intent_id IS NOT NULL THEN 1 END,l.order_id,l.coins,l.exponent
    FROM (VALUES (1)) seed(n)
    LEFT JOIN sandbox_payment_lines l ON l.intent_id=$2 AND l.account_id=$3";

/// A payment can settle before the receipt-line migration has run. It then
/// gets the original receipt, which the pages read from the saved order.
pub(crate) async fn issue_receipt(
    connection: &mut sqlx::PgConnection,
) -> Result<&'static str, sqlx::Error> {
    Ok(if receipt_lines(connection).await? {
        ISSUE_RECEIPT
    } else {
        "INSERT INTO invoices (id,intent_id,account_id,amount,currency) VALUES ($1,$2,$3,$4,$5)"
    })
}

pub(crate) async fn receipt_lines(
    executor: impl sqlx::PgExecutor<'_>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT to_regclass('sandbox_payment_lines') IS NOT NULL")
        .fetch_one(executor)
        .await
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
        payments.browser_top_up_recovery = false;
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

        payments.browser_top_up_recovery = true;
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
                    (SELECT count(*) FROM audit_log WHERE action='wallet.top_up.redriven')",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(counts, (1, 1, 1));
        assert!(outbox::claim(&pool, 1, 30).await?.is_empty());

        pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_round_three_test_payment_replay_recovers_only_the_bound_dead_job()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pool, admin, schema) = browser_test_pool("browser_payment").await?;
        let provider = TestProvider::new(&[42; 32])?;
        let mut payments = Payments::new(
            pool.clone(),
            provider.clone(),
            Active,
            PaymentFlags { enabled: true },
        );
        payments.browser_top_up_recovery = true;
        let payer = Uuid::now_v7();
        let intent = payments
            .create_intent(
                payer,
                Amount {
                    minor_units: 149,
                    currency: "EUR".into(),
                },
            )
            .await?;
        let event = PaymentEvent {
            event_id: "verified-checkout-interruption".to_owned(),
            intent_id: intent.id,
            provider_reference: intent.provider_reference,
            amount: intent.amount,
            state: IntentState::Succeeded,
        };
        let body = serde_json::to_vec(&event)?;
        let sig = provider.sign(&body)?;
        // Recreate the old durable state: a verified success, invoice and
        // exhausted job, with nothing linking the reserved checkout yet.
        assert_eq!(
            payments.webhook(&body, &sig).await?,
            WebhookOutcome::Applied
        );
        let job: Uuid = sqlx::query_scalar(
            "UPDATE outbox SET state='dead',attempts=max_attempts,last_error='top-up checkout missing'
             WHERE kind='wallet.top_up' AND idempotency_key=$1 RETURNING id",
        )
        .bind(intent.id.to_string())
        .fetch_one(&pool)
        .await?;
        let checkout = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,
                 minor_units,currency,intended_payment_intent_id) VALUES($1,$2,'fixture',25,150,'EUR',$3)",
        )
        .bind(checkout)
        .bind(payer)
        .bind(intent.id)
        .execute(&pool)
        .await?;
        assert!(matches!(
            payments.webhook(&body, &[0; 32]).await,
            Err(Error::BadSignature)
        ));
        assert_eq!(payments.webhook(&body, &sig).await?, WebhookOutcome::Replay);
        let state: (String, Option<Uuid>) = sqlx::query_as(
            "SELECT o.state,t.payment_intent_id FROM outbox o,store_web_topups t
             WHERE o.id=$1 AND t.operation_id=$2",
        )
        .bind(job)
        .bind(checkout)
        .fetch_one(&pool)
        .await?;
        assert_eq!(state, ("dead".into(), None));

        sqlx::query("UPDATE store_web_topups SET minor_units=149 WHERE operation_id=$1")
            .bind(checkout)
            .execute(&pool)
            .await?;
        for _ in 0..2 {
            assert_eq!(payments.webhook(&body, &sig).await?, WebhookOutcome::Replay);
        }
        let state: (String, Option<Uuid>, i32, i64, i64) = sqlx::query_as(
            "SELECT o.state,t.payment_intent_id,o.attempts,
                (SELECT count(*) FROM invoices WHERE intent_id=$3),
                (SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='wallet.top_up.redriven')
             FROM outbox o,store_web_topups t WHERE o.id=$1 AND t.operation_id=$2",
        )
        .bind(job)
        .bind(checkout)
        .bind(intent.id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            state,
            ("pending".into(), Some(intent.id), TOP_UP_ATTEMPTS, 1, 1)
        );
        pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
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
        payments.browser_reversals = false;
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
        let intent_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,
                 minor_units,currency,intended_payment_intent_id) VALUES($1,$2,'test-package',25,$3,$4,$1)",
        )
        .bind(intent_id)
        .bind(payer)
        .bind(amount.minor_units)
        .bind(&amount.currency)
        .execute(&pool)
        .await?;
        let intent = payments
            .ensure_intent(intent_id, payer, amount.clone())
            .await?;
        let linked: Option<Uuid> = sqlx::query_scalar(
            "SELECT payment_intent_id FROM store_web_topups WHERE operation_id=$1",
        )
        .bind(intent_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(linked, Some(intent_id));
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
        // The signed browser rail remains enabled after maturity is rolled back.
        payments.browser_reversals = true;
        let mut tx = pool.begin().await?;
        let intent = payments.intent_in(&mut tx, event.intent_id).await?;
        assert!(matches!(
            payments.ensure_refundable_credit_in(&mut tx, &intent).await,
            Err(Error::IllegalTransition)
        ));
        tx.rollback().await?;
        let mut tx = pool.begin().await?;
        sqlx::query(
            "WITH approved AS (
                INSERT INTO commerce_operations(id,actor_id,target_id,command,reason_sha256,
                                                requires_approval,approved_by,result)
                VALUES (uuidv7(),uuidv7(),$1,'{}',repeat('0',64),true,uuidv7(),'{}')
                RETURNING id
             )
             INSERT INTO commerce_refunds(operation_id,intent_id,account_id,amount,currency,
                                          provider,provider_reference,state)
             SELECT id,$1,$2,$3,$4,'test','dispatched-fixture','done' FROM approved",
        )
        .bind(intent.id)
        .bind(payer)
        .bind(intent.amount.minor_units)
        .bind(&intent.amount.currency)
        .execute(&mut *tx)
        .await?;
        payments
            .ensure_refundable_credit_in(&mut tx, &intent)
            .await?;
        tx.commit().await?;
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
        oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
        Ok(())
    }

    #[tokio::test]
    async fn signed_browser_success_recovers_original_dead_top_up_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let (pool, admin, schema) = browser_test_pool("browser_payment").await?;
        let provider = TestProvider::new(&[42; 32])?;
        let mut payments = Payments::new(
            pool.clone(),
            provider.clone(),
            Active,
            PaymentFlags { enabled: true },
        );
        let payer = Uuid::now_v7();
        let amount = Amount {
            minor_units: 149,
            currency: "EUR".into(),
        };

        for (legacy, final_lease_expires) in [(true, false), (false, false), (false, true)] {
            // The old process accepted success before the checkout linked the intent.
            payments.browser_top_up_recovery = !legacy;
            let intent = payments.create_intent(payer, amount.clone()).await?;
            sqlx::query(
                "INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,
                     minor_units,currency,intended_payment_intent_id)
                 VALUES($1,$2,'test-package',25,$3,$4,$1)",
            )
            .bind(intent.id)
            .bind(payer)
            .bind(amount.minor_units)
            .bind(&amount.currency)
            .execute(&pool)
            .await?;
            let event = PaymentEvent {
                event_id: Uuid::now_v7().to_string(),
                intent_id: intent.id,
                provider_reference: intent.provider_reference,
                amount: amount.clone(),
                state: IntentState::Succeeded,
            };
            let body = serde_json::to_vec(&event)?;
            let signature = provider.sign(&body)?;
            assert_eq!(
                payments.webhook(&body, &signature).await?,
                WebhookOutcome::Applied
            );
            let key = intent.id.to_string();
            let original_job: Uuid = sqlx::query_scalar(
                "SELECT id FROM outbox WHERE kind='wallet.top_up' AND idempotency_key=$1",
            )
            .bind(&key)
            .fetch_one(&pool)
            .await?;

            if legacy {
                sqlx::query("UPDATE outbox SET attempts=max_attempts-1 WHERE id=$1")
                    .bind(original_job)
                    .execute(&pool)
                    .await?;
                let expired = outbox::claim(&pool, 1, 60)
                    .await?
                    .pop()
                    .ok_or("original delivery was not claimed")?;
                assert_eq!(expired.id, original_job);
                assert!(
                    outbox::finish(&pool, &expired, Some("top-up checkout missing"), false).await?
                );
                assert!(outbox::claim(&pool, 1, 60).await?.is_empty());

                // A signed replay while disabled still leaves the dead job alone.
                assert_eq!(
                    payments.webhook(&body, &signature).await?,
                    WebhookOutcome::Replay
                );
                assert!(outbox::claim(&pool, 1, 60).await?.is_empty());
                payments.browser_top_up_recovery = true;
                assert!(matches!(
                    payments.webhook(&body, &[0; 32]).await,
                    Err(Error::BadSignature)
                ));
                assert!(outbox::claim(&pool, 1, 60).await?.is_empty());

                // A valid signature cannot requeue a job whose payload names another account.
                let payload: String =
                    sqlx::query_scalar("SELECT payload::text FROM outbox WHERE id=$1")
                        .bind(original_job)
                        .fetch_one(&pool)
                        .await?;
                sqlx::query("UPDATE outbox SET payload=jsonb_set(payload,'{account_id}',to_jsonb($2::uuid)) WHERE id=$1")
                    .bind(original_job).bind(Uuid::now_v7()).execute(&pool).await?;
                assert_eq!(
                    payments.webhook(&body, &signature).await?,
                    WebhookOutcome::Replay
                );
                assert!(outbox::claim(&pool, 1, 60).await?.is_empty());
                sqlx::query("UPDATE outbox SET payload=$2::text::jsonb WHERE id=$1")
                    .bind(original_job)
                    .bind(payload)
                    .execute(&pool)
                    .await?;

                assert_eq!(
                    payments.webhook(&body, &signature).await?,
                    WebhookOutcome::Replay
                );
                let redriven = outbox::claim(&pool, 1, 60)
                    .await?
                    .pop()
                    .ok_or("signed replay left the original job dead")?;
                assert_eq!(redriven.id, original_job);
                assert_eq!(redriven.attempts, expired.attempts + 1);
                assert!(!outbox::finish(&pool, &expired, None, false).await?);

                // Exhaust redrive without a credit and confirm the same replay is bounded.
                assert!(outbox::finish(&pool, &redriven, Some("temporary error"), false).await?);
                sqlx::query(
                    "UPDATE outbox SET attempts=max_attempts-1, run_after=now() WHERE id=$1",
                )
                .bind(original_job)
                .execute(&pool)
                .await?;
                let final_attempt = outbox::claim(&pool, 1, 60)
                    .await?
                    .pop()
                    .ok_or("last redrive attempt was not claimed")?;
                assert!(
                    outbox::finish(
                        &pool,
                        &final_attempt,
                        Some("top-up checkout missing"),
                        false
                    )
                    .await?
                );
                assert_eq!(
                    payments.webhook(&body, &signature).await?,
                    WebhookOutcome::Replay
                );
                assert!(outbox::claim(&pool, 1, 60).await?.is_empty());
                let audits: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM audit_log WHERE action='wallet.top_up.redriven' AND request_id=$1",
                )
                .bind(original_job)
                .fetch_one(&pool)
                .await?;
                assert_eq!(audits, 1);
            } else {
                // This checkout was linked before delivery failed. The last
                // error need not report that the checkout was missing.
                if final_lease_expires {
                    // An older checkout carries only its linked intent.
                    sqlx::query(
                        "UPDATE store_web_topups SET intended_payment_intent_id=NULL WHERE operation_id=$1",
                    )
                    .bind(intent.id)
                    .execute(&pool)
                    .await?;
                }
                sqlx::query("UPDATE outbox SET attempts=max_attempts-1 WHERE id=$1")
                    .bind(original_job)
                    .execute(&pool)
                    .await?;
                let final_attempt = outbox::claim(&pool, 1, 60)
                    .await?
                    .pop()
                    .ok_or("last original attempt was not claimed")?;
                assert_eq!(final_attempt.id, original_job);
                if final_lease_expires {
                    sqlx::query("UPDATE outbox SET leased_until=now() WHERE id=$1")
                        .bind(original_job)
                        .execute(&pool)
                        .await?;
                    assert!(outbox::claim(&pool, 1, 60).await?.is_empty());
                    let dead: (String, String) =
                        sqlx::query_as("SELECT state,last_error FROM outbox WHERE id=$1")
                            .bind(original_job)
                            .fetch_one(&pool)
                            .await?;
                    assert_eq!(
                        dead,
                        ("dead".into(), "lease expired on final attempt".into())
                    );
                } else {
                    assert!(
                        outbox::finish(
                            &pool,
                            &final_attempt,
                            Some("top-up storage unavailable"),
                            false
                        )
                        .await?
                    );
                }
                assert_eq!(
                    payments.webhook(&body, &signature).await?,
                    WebhookOutcome::Replay
                );
                let retried = outbox::claim(&pool, 1, 60)
                    .await?
                    .pop()
                    .ok_or("signed replay left the linked job dead")?;
                assert_eq!(retried.id, original_job);
                assert_eq!(retried.attempts, final_attempt.attempts + 1);
                assert!(!outbox::finish(&pool, &final_attempt, None, false).await?);
                assert!(outbox::finish(&pool, &retried, None, false).await?);
            }

            let linked: Option<Uuid> = sqlx::query_scalar(
                "SELECT payment_intent_id FROM store_web_topups WHERE operation_id=$1",
            )
            .bind(intent.id)
            .fetch_one(&pool)
            .await?;
            assert_eq!(linked, Some(intent.id));
            let (events, invoices, jobs): (i64, i64, i64) = sqlx::query_as(
                "SELECT (SELECT count(*) FROM payment_events WHERE intent_id=$1),
                        (SELECT count(*) FROM invoices WHERE intent_id=$1),
                        (SELECT count(*) FROM outbox WHERE kind='wallet.top_up' AND payload->>'intent_id'=$2)",
            )
            .bind(intent.id)
            .bind(&key)
            .fetch_one(&pool)
            .await?;
            assert_eq!((events, invoices, jobs), (1, 1, 1));
        }

        pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
        Ok(())
    }
}
