//! Verified native coin reversals with Character Bazaar seller liability.
#[path = "coin_store.rs"]
mod native;

pub(crate) use native::audit as audit_order;
#[cfg(test)]
pub(crate) use native::cutover_tests::Host as TestCoinHost;
pub use native::*;

use native::CoinProvider;

use crate::{
    Error, PaymentProvider, TestProvider, WebhookOutcome,
    coin::{CoinEvent, CoinSettings, EventState, OrderState, REVERSAL_REVIEW_CODE},
};
use serde_json::{Value, json};
use sqlx::{Acquire, PgConnection, PgPool, Postgres, Row, Transaction};
use std::{ops::Deref, sync::Arc};
use uuid::Uuid;

/// Keep checkout and non-Bazaar payment behavior in the native service.
#[derive(Debug)]
pub struct CoinPurchases {
    native: native::CoinPurchases,
    pool: PgPool,
    provider: CoinProvider,
    enabled: bool,
    bazaar_reversals: bool,
    refunds: Option<crate::refund_policy::Dispatch>,
}

impl Deref for CoinPurchases {
    type Target = native::CoinPurchases;

    fn deref(&self) -> &Self::Target {
        &self.native
    }
}

#[derive(sqlx::FromRow)]
struct ReversalOrder {
    id: Uuid,
    payer: Uuid,
    coins: i64,
    state: String,
    receipt_id: Option<Uuid>,
    sandbox_expired: bool,
    intent_state: String,
    provider_reference: String,
    minor_units: i64,
    currency: String,
    order_minor_units: i64,
    order_currency: String,
}

impl CoinPurchases {
    pub fn new(
        pool: PgPool,
        settings: CoinSettings,
        provider: TestProvider,
        host: Arc<dyn CoinHost>,
    ) -> Self {
        Self::with_provider(pool, settings, CoinProvider::Sandbox(provider), host)
    }

    pub fn with_stripe(
        pool: PgPool,
        settings: CoinSettings,
        provider: crate::stripe::StripeProvider,
        host: Arc<dyn CoinHost>,
    ) -> Self {
        Self::with_provider(pool, settings, CoinProvider::Stripe(provider), host)
    }

    fn with_provider(
        pool: PgPool,
        settings: CoinSettings,
        provider: CoinProvider,
        host: Arc<dyn CoinHost>,
    ) -> Self {
        Self {
            pool: pool.clone(),
            provider: provider.clone(),
            refunds: (settings.enabled
                && std::env::var("OTERYN_REFUNDS_ENABLED").as_deref() == Ok("true"))
            .then(|| Self::refund_dispatch(pool.clone(), settings.environment.clone(), &provider)),
            enabled: settings.enabled,
            bazaar_reversals: oteryn_wallet::coin_maturity_enabled()
                && std::env::var("OTERYN_BAZAAR_TIBIA_FUNDING").as_deref() == Ok("true"),
            native: native::CoinPurchases::with_provider(pool, settings, provider, host),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_maturity(mut self) -> Self {
        self.native = self.native.with_test_maturity();
        self
    }

    fn refund_dispatch(
        pool: PgPool,
        environment: String,
        provider: &CoinProvider,
    ) -> crate::refund_policy::Dispatch {
        let stripe = match provider {
            CoinProvider::Stripe(stripe) => Some(stripe.clone()),
            CoinProvider::Sandbox(_) => None,
        };
        crate::refund_policy::Dispatch::for_checkout(pool, environment, stripe)
    }

    #[cfg(test)]
    pub(crate) fn with_test_refunds(mut self, environment: &str) -> Self {
        self.refunds = Some(Self::refund_dispatch(
            self.pool.clone(),
            environment.into(),
            &self.provider,
        ));
        self
    }

    pub(crate) fn refunds_enabled(&self) -> bool {
        self.refunds.is_some()
    }

    pub async fn refund_order(
        &self,
        payer: Uuid,
        order: Uuid,
        request_id: Uuid,
        coins: i64,
    ) -> Result<crate::refund_policy::Refund, crate::refund_policy::Refusal> {
        use crate::refund_policy::Refusal;
        let refunds = self.refunds.as_ref().ok_or(Refusal::Disabled)?;
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let active: Option<bool> = sqlx::query_scalar(
            "SELECT status='active' AND email_verified_at IS NOT NULL FROM accounts WHERE id=$1 FOR SHARE",
        ).bind(payer).fetch_optional(&mut *tx).await?;
        if active != Some(true) {
            return Err(Refusal::UnavailablePurchase);
        }
        let intent: Uuid = sqlx::query_scalar(
            "SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1 AND payer_account_id=$2",
        ).bind(order).bind(payer).fetch_optional(&mut *tx).await?
            .ok_or(Refusal::UnavailablePurchase)?;
        let refund = refunds
            .queue_in(&mut tx, intent, request_id, Some(coins), payer, Some(payer))
            .await?;
        tx.commit().await?;
        Ok(refund)
    }

    fn verified(&self, body: &[u8], signature: &[u8]) -> Result<CoinEvent, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        if body.len() > 65536 {
            return Err(Error::InvalidInput);
        }
        self.provider.verify_webhook_signature(body, signature)?;
        CoinEvent::decode(body).ok_or(Error::InvalidInput)
    }

    pub async fn webhook(&self, body: &[u8], signature: &[u8]) -> Result<WebhookOutcome, Error> {
        let event = self.verified(body, signature)?;
        let mut tx = self.pool.begin().await?;
        let outcome = self.verified_webhook_in(&mut tx, &event).await;
        if matches!(outcome, Ok(_) | Err(Error::InvalidInput)) {
            tx.commit().await?;
        }
        outcome?.ok_or(Error::Unavailable)
    }

    /// A verified wait returns `None`; the caller commits it before answering 503.
    pub async fn webhook_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        body: &[u8],
        signature: &[u8],
    ) -> Result<Option<WebhookOutcome>, Error> {
        let event = self.verified(body, signature)?;
        self.verified_webhook_in(tx, &event).await
    }

    /// The authenticated adapter has resolved this event to the local intent.
    pub(crate) async fn verified_webhook_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        event: &CoinEvent,
    ) -> Result<Option<WebhookOutcome>, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        if matches!(event.state, EventState::Refunded | EventState::Chargeback) {
            let mut attempt = tx.begin().await?;
            match self.apply(&mut attempt, event).await {
                Ok(Disposition::Native) => {
                    // Retain routing locks through the native reversal.
                    attempt.commit().await?;
                }
                Err(Error::InvalidInput) => attempt.rollback().await?,
                Ok(Disposition::Done(outcome)) => {
                    attempt.commit().await?;
                    return Ok(outcome);
                }
                Err(error) => {
                    attempt.rollback().await?;
                    return Err(error);
                }
            }
        }
        self.native.apply_in(tx, event, None).await.map(Some)
    }

    async fn apply(&self, db: &mut PgConnection, event: &CoinEvent) -> Result<Disposition, Error> {
        lock_gate(db).await?;
        let provider = self.provider.name();
        let payer = crate::storage::prepare_intent_account(db, event.intent_id, provider).await?;
        let mut order: ReversalOrder = sqlx::query_as(
            "SELECT o.id,o.payer_account_id AS payer,o.coins,o.state,o.receipt_id,
                    o.sandbox_expired_at IS NOT NULL AS sandbox_expired,
                    i.state AS intent_state,i.provider_reference,i.amount AS minor_units,i.currency,
                    o.minor_units AS order_minor_units,o.currency AS order_currency
             FROM payment_intents i JOIN coin_purchase_orders o ON o.payment_intent_id=i.id
             WHERE i.id=$1 AND i.provider=$2 FOR UPDATE OF i,o",
        )
        .bind(event.intent_id)
        .bind(provider)
        .fetch_optional(&mut *db)
        .await?
        .ok_or(Error::NotFound)?;
        if order.sandbox_expired || order.receipt_id.is_none() {
            return Ok(Disposition::Native);
        }
        if order.payer != payer
            || order.minor_units != event.amount.minor_units
            || order.order_minor_units != order.minor_units
            || order.currency != event.amount.currency
            || order.order_currency != order.currency
            || order.provider_reference != event.provider_reference
        {
            return Err(Error::InvalidInput);
        }
        lock_wallets(db, order.id, payer).await?;
        let is_waiting = waiting(db, order.id, &event.event_id).await?;
        // Flag-off instances must still reverse funding committed by an
        // enabled instance or by a listing enrolled before a flag change.
        if !self.bazaar_reversals && !is_waiting && !tracked_purchase(db, order.id).await? {
            return Ok(Disposition::Native);
        }
        let first: Option<String> =
            sqlx::query_scalar("SELECT outcome FROM coin_purchase_reversals WHERE order_id=$1")
                .bind(order.id)
                .fetch_optional(&mut *db)
                .await?;
        if first.is_some() && !is_waiting {
            // Native advances refund to chargeback using the recorded outcome.
            return Ok(Disposition::Native);
        }
        let inserted = sqlx::query(
            "INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state)
             VALUES($1,$2,$3,$4,$5) ON CONFLICT(provider,provider_event_id) DO NOTHING",
        )
        .bind(oteryn_core::new_id())
        .bind(provider)
        .bind(&event.event_id)
        .bind(event.intent_id)
        .bind(event.state.as_str())
        .execute(&mut *db)
        .await?
        .rows_affected();
        if inserted == 0 {
            let same: bool = sqlx::query_scalar(
                "SELECT intent_id=$3 AND state=$4 FROM payment_events WHERE provider=$1 AND provider_event_id=$2",
            ).bind(provider).bind(&event.event_id).bind(event.intent_id).bind(event.state.as_str())
            .fetch_one(&mut *db).await?;
            if !same {
                return Err(Error::InvalidInput);
            }
            if !is_waiting
                || order.intent_state == event.state.as_str()
                || order.intent_state == "chargeback"
            {
                return Ok(Disposition::Done(Some(WebhookOutcome::Replay)));
            }
        }
        let (kind, target) = match event.state {
            EventState::Refunded => ("refund", OrderState::Refunded),
            EventState::Chargeback => ("chargeback", OrderState::Chargeback),
            _ => return Err(Error::InvalidInput),
        };
        if !OrderState::parse(&order.state).is_some_and(|state| state.may_become(target))
            || !(order.intent_state == "succeeded"
                || (order.intent_state == "refunded" && kind == "chargeback"))
        {
            return Err(Error::IllegalTransition);
        }
        if first.is_none() {
            order.coins -= crate::refund_policy::returned_coins_in(db, order.id).await?;
        }
        if first.is_none() && awaiting_game(db, &order, event).await? {
            return Ok(Disposition::Done(None));
        }

        let review = if let Some(first) = first {
            first != "debited"
        } else {
            let key = oteryn_core::new_id();
            let recovered = recover(db, key, &order).await?;
            let payer_short = recovered.debited + recovered.allocated < order.coins;
            if payer_short {
                sqlx::query(
                    "INSERT INTO coin_purchase_holds(account_id,order_id,reason)
                     VALUES($1,$2,'reversal_insufficient_balance') ON CONFLICT(account_id) DO NOTHING",
                ).bind(payer).bind(order.id).execute(&mut *db).await?;
            }
            let review = payer_short || recovered.seller_debt;
            let outcome = if review { "held" } else { "debited" };
            sqlx::query(
                "INSERT INTO coin_purchase_reversals
                    (id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome,bazaar_allocated)
                 VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
            ).bind(key).bind(order.id).bind(payer).bind(kind).bind(provider).bind(&event.event_id)
             .bind(order.coins).bind(recovered.debited).bind(outcome).bind(recovered.allocated)
             .execute(&mut *db).await?;
            audit(db,"coin_purchase.reversal_recorded",&order.id.to_string(),key,
                  json!({"state":order.state}),
                  json!({"kind":kind,"outcome":outcome,"coins":order.coins,"debited":recovered.debited,
                         "bazaar_allocated":recovered.allocated,"event_id":event.event_id,"payer_account_id":payer})).await?;
            review
        };
        close_waits(db, order.id).await?;
        sqlx::query("UPDATE payment_intents SET state=$2,updated_at=now() WHERE id=$1")
            .bind(event.intent_id)
            .bind(event.state.as_str())
            .execute(&mut *db)
            .await?;
        let code = if review {
            REVERSAL_REVIEW_CODE
        } else {
            target.code()
        };
        sqlx::query(
            "UPDATE coin_purchase_orders SET state=$2,revision=revision+1,code=$3,
                    review_required=review_required OR $4,updated_at=now() WHERE id=$1",
        )
        .bind(order.id)
        .bind(target.as_str())
        .bind(code)
        .bind(review)
        .execute(&mut *db)
        .await?;
        Ok(Disposition::Done(Some(WebhookOutcome::Applied)))
    }
}

enum Disposition {
    Native,
    Done(Option<WebhookOutcome>),
}

async fn tracked_purchase(db: &mut PgConnection, purchase: Uuid) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM wallet_bazaar_sale_allocations WHERE purchase_id=$1)
             OR EXISTS(SELECT 1 FROM bazaar_live_funding WHERE purchase_id=$1)
             OR EXISTS(SELECT 1 FROM bazaar_reversal_waits WHERE order_id=$1)",
    )
    .bind(purchase)
    .fetch_one(db)
    .await?)
}

async fn audit(
    db: &mut PgConnection,
    action: &str,
    target: &str,
    key: Uuid,
    before: Value,
    after: Value,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 VALUES(NULL,$1,$2,$3::text::jsonb,$4::text::jsonb,$5)",
    )
    .bind(action)
    .bind(target)
    .bind(before.to_string())
    .bind(after.to_string())
    .bind(key)
    .execute(db)
    .await?;
    Ok(())
}
struct Recovered {
    pub allocated: i64,
    pub debited: i64,
    pub seller_debt: bool,
}

struct SaleAllocation {
    id: Uuid,
    seller: Uuid,
    lot: Option<Uuid>,
    before: i64,
    gross: i64,
    price: i64,
    seller_net: i64,
}

fn wallet_error(error: oteryn_wallet::Error) -> Error {
    match error {
        oteryn_wallet::Error::Storage(error) => Error::Database(error),
        oteryn_wallet::Error::Refused(_) => Error::Unavailable,
    }
}

/// The exclusive Bazaar mutation gate precedes identity, order, listing and
/// Wallet locks. Game receipt reconciliation and hold mutations use its shared
/// side, so none can change liability while the affected rows are discovered.
async fn lock_gate(db: &mut PgConnection) -> Result<(), Error> {
    oteryn_db::mutation_budget(db).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(64002)")
        .execute(db)
        .await?;
    Ok(())
}

/// Discover sellers under the exclusive gate and lock them with the payer in
/// Wallet account order. Hold these locks through route selection and recovery.
async fn lock_wallets(db: &mut PgConnection, purchase: Uuid, payer: Uuid) -> Result<(), Error> {
    sqlx::query(
        "SELECT account_id FROM wallet_accounts
         WHERE account_id=$2 OR account_id IN (
             SELECT s.seller FROM wallet_bazaar_sale_allocations a
             JOIN bazaar_settlements s ON s.id=a.sale_id
             WHERE a.purchase_id=$1 AND s.buyer=$2 AND s.completed_at IS NOT NULL
         ) ORDER BY account_id FOR UPDATE",
    )
    .bind(purchase)
    .bind(payer)
    .fetch_all(db)
    .await?;
    Ok(())
}

async fn awaiting_game(
    db: &mut PgConnection,
    order: &ReversalOrder,
    event: &CoinEvent,
) -> Result<bool, Error> {
    let purchase = order.id;
    let ambiguous: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM bazaar_live_funding f
            JOIN bazaar_listings l ON l.id=f.listing_id
            WHERE f.purchase_id=$1 AND f.account_id=$2 AND l.kind='character' AND l.state='awaiting_delivery'
              AND NOT EXISTS (SELECT 1 FROM bazaar_funding_reversals r WHERE r.listing_id=l.id)
              AND (EXISTS (SELECT 1 FROM bazaar_all_transfers t
                    WHERE t.listing_id=l.id AND t.purpose='BAZAAR_SETTLEMENT')
                OR EXISTS (SELECT 1 FROM bazaar_game_outbox o WHERE o.listing_id=l.id
                    AND o.command='BindBazaarCharacterTransfer'
                    AND o.intent::jsonb->>'purpose'='BAZAAR_SETTLEMENT'))
        )",
    )
    .bind(purchase)
    .bind(order.payer)
    .fetch_one(&mut *db)
    .await?;
    if ambiguous {
        sqlx::query(
            "INSERT INTO bazaar_reversal_waits(order_id,provider_event_id) VALUES($1,$2)
             ON CONFLICT DO NOTHING",
        )
        .bind(purchase)
        .bind(&event.event_id)
        .execute(db)
        .await?;
    }
    Ok(ambiguous)
}

async fn waiting(db: &mut PgConnection, purchase: Uuid, event: &str) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM bazaar_reversal_waits WHERE order_id=$1 AND provider_event_id=$2)
             OR EXISTS(SELECT 1 FROM bazaar_closed_reversal_waits WHERE order_id=$1 AND provider_event_id=$2)",
    )
    .bind(purchase)
    .bind(event)
    .fetch_one(db)
    .await?)
}

async fn close_waits(db: &mut PgConnection, purchase: Uuid) -> Result<(), Error> {
    sqlx::query(
        "WITH closed AS (
             DELETE FROM bazaar_reversal_waits WHERE order_id=$1
             RETURNING order_id,provider_event_id,created_at
         ) INSERT INTO bazaar_closed_reversal_waits(order_id,provider_event_id,created_at)
           SELECT order_id,provider_event_id,created_at FROM closed",
    )
    .bind(purchase)
    .execute(db)
    .await?;
    Ok(())
}

/// A verified order reversal has already passed the provider's exact
/// amount/currency check. The current provider only sends full reversals.
async fn recover(
    db: &mut PgConnection,
    key: Uuid,
    order: &ReversalOrder,
) -> Result<Recovered, Error> {
    let purchase = order.id;
    let holds = sqlx::query(
        "SELECT l.id,l.state::text,h.amount,h.settlement_id FROM bazaar_listings l
         JOIN bazaar_coin_holds h ON h.id=l.id
         WHERE h.account_id=$2 AND h.amount>0 AND NOT h.completed AND l.kind='character'
           AND EXISTS (SELECT 1 FROM bazaar_live_funding f
             WHERE f.listing_id=l.id AND f.account_id=h.account_id AND f.purchase_id=$1)
         ORDER BY l.id FOR UPDATE OF l,h",
    )
    .bind(purchase)
    .bind(order.payer)
    .fetch_all(&mut *db)
    .await?;
    let allocations: Vec<SaleAllocation> =
        sqlx::query_as::<_, (Uuid, Uuid, Option<Uuid>, i64, i64, i64, i64)>(
            "SELECT a.id,s.seller,a.seller_lot_id,a.gross_before,a.gross,s.amount,s.seller_net
         FROM wallet_bazaar_sale_allocations a JOIN bazaar_settlements s ON s.id=a.sale_id
         WHERE a.purchase_id=$1 AND s.buyer=$2 AND s.completed_at IS NOT NULL
         ORDER BY s.completed_at,s.id,a.position,a.id FOR UPDATE OF s",
        )
        .bind(purchase)
        .bind(order.payer)
        .fetch_all(&mut *db)
        .await?
        .into_iter()
        .map(
            |(id, seller, lot, before, gross, price, seller_net)| SaleAllocation {
                id,
                seller,
                lot,
                before,
                gross,
                price,
                seller_net,
            },
        )
        .collect();

    for hold in holds {
        let listing: Uuid = hold.try_get("id")?;
        let amount: i64 = hold.try_get("amount")?;
        let sale: Option<Uuid> = hold.try_get("settlement_id")?;
        cancel_hold(db, purchase, order.payer, listing, sale, amount).await?;
        if hold.try_get::<String, _>("state")? == "active" {
            sqlx::query("UPDATE bazaar_listings SET leader=NULL,leader_max=NULL,reservation=NULL WHERE id=$1")
                .bind(listing).execute(&mut *db).await?;
        }
    }

    let mut result = Recovered {
        allocated: 0,
        debited: 0,
        seller_debt: false,
    };
    for a in allocations {
        let gross = a.gross.min(order.coins - result.allocated);
        if gross == 0 {
            break;
        }
        let net_at = |funded| i128::from(funded) * i128::from(a.seller_net) / i128::from(a.price);
        let net = (net_at(a.before + gross) - net_at(a.before)) as i64;
        let liability = oteryn_core::new_id();
        let debit = oteryn_core::new_id();
        let debited = oteryn_wallet::bazaar_funding::claw_back_in(db, debit, a.seller, a.lot, net)
            .await
            .map_err(wallet_error)?;
        sqlx::query(
            "INSERT INTO bazaar_chargeback_allocations
             (id,reversal_id,sale_allocation_id,seller,gross,net,commission,debited,debit_operation_id)
             VALUES($1,$2,$3,$4,$5,$6,$5-$6,$7,$8)",
        )
        .bind(liability).bind(key).bind(a.id).bind(a.seller).bind(gross).bind(net)
        .bind(debited).bind((debited>0).then_some(debit)).execute(&mut *db).await?;
        audit(
            db,
            "coin_purchase.bazaar_seller_reversal",
            &a.id.to_string(),
            key,
            serde_json::Value::Null,
            json!({"payer":order.payer, "seller":a.seller, "liability":liability,
                   "gross":gross, "net":net, "commission_reversed":gross-net,
                   "debited":debited, "debt":net-debited}),
        )
        .await?;
        result.allocated += gross;
        result.seller_debt |= debited < net;
    }

    result.debited = oteryn_wallet::bazaar_funding::reverse_purchase_in(
        db,
        key,
        order.payer,
        purchase,
        order.coins - result.allocated,
    )
    .await
    .map_err(wallet_error)?;
    // Any surviving mature balance is now unattributed. A reversed purchase
    // can never be assigned to a later sale or restored by a refund.
    sqlx::query("UPDATE wallet_purchase_lots SET remaining=0 WHERE purchase_id=$1 AND remaining>0")
        .bind(purchase)
        .execute(db)
        .await?;
    Ok(result)
}

async fn cancel_hold(
    db: &mut PgConnection,
    purchase: Uuid,
    payer: Uuid,
    listing: Uuid,
    sale: Option<Uuid>,
    amount: i64,
) -> Result<(), Error> {
    let operation = oteryn_core::new_id();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
         VALUES($1,'release',$2,$3,$4,'bazaar-funding-reversal')",
    )
    .bind(operation)
    .bind(payer)
    .bind(amount)
    .bind(sale.unwrap_or(listing))
    .execute(&mut *db)
    .await?;
    oteryn_wallet::bazaar_funding::dispose_in(db, operation, (listing, payer), amount, true)
        .await
        .map_err(wallet_error)?;
    sqlx::query(
        "UPDATE bazaar_coin_holds SET amount=0,completed=true WHERE id=$1 AND account_id=$2",
    )
    .bind(listing)
    .bind(payer)
    .execute(&mut *db)
    .await?;
    if let Some(sale) = sale {
        sqlx::query("DELETE FROM wallet_incoming_capacity WHERE id=$1")
            .bind(sale)
            .execute(&mut *db)
            .await?;
        sqlx::query("UPDATE bazaar_coin_dispositions SET completed=true WHERE settlement_id=$1")
            .bind(sale)
            .execute(&mut *db)
            .await?;
    }
    sqlx::query("INSERT INTO bazaar_funding_reversals(listing_id,order_id) VALUES($1,$2) ON CONFLICT DO NOTHING")
        .bind(listing).bind(purchase).execute(&mut *db).await?;
    sqlx::query("UPDATE bazaar_authority_assets SET cancel_requested=true WHERE listing_id=$1")
        .bind(listing)
        .execute(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Amount, IntentState, PaymentEvent,
        coin::{CoinOrderRequest, parse_packages},
        provider_webhook::{
            PATH, ProviderWebhook, SIGNATURE_HEADER, TIMESTAMP_HEADER, WebhookSettings, router,
            sign,
        },
    };
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use oteryn_wallet::{
        self as wallet, AdjustmentAudit, AdjustmentKind, AuditHook, Ledger, TransferBlockCheck,
        TransferPermission, WalletFlags,
    };
    use sqlx::postgres::PgPoolOptions;
    use tower::ServiceExt;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    const PACKAGE: &str = r#"[{"id":"01934f10-7c02-7001-805b-3b1122334402","title":"500 coins","coins":500,"price":{"minor_units":499,"currency":"EUR","exponent":2},"valid_for_seconds":120}]"#;

    #[derive(Clone)]
    struct Host(PgPool);

    impl Host {
        fn ledger(&self) -> Ledger<oteryn_store::purchase::DatabaseAccounts, Self, Self> {
            Ledger::new(
                self.0.clone(),
                WalletFlags { enabled: true },
                oteryn_store::purchase::DatabaseAccounts,
                self.clone(),
                self.clone(),
            )
        }
    }
    impl TransferBlockCheck for Host {
        async fn permission(&self, _: &mut PgConnection, _: Uuid) -> TransferPermission {
            TransferPermission::Blocked
        }
    }
    impl AuditHook for Host {
        async fn adjustment(&self, _: &mut PgConnection, _: &AdjustmentAudit) -> bool {
            true
        }
    }
    impl CoinHost for Host {
        fn payer<'a>(&'a self, _bearer: &'a str) -> HostFuture<'a, Result<Uuid, CoinError>> {
            Box::pin(async { Err(CoinError::Unauthorized) })
        }
        fn ownership(&self, _: Uuid, _: Uuid) -> HostFuture<'_, Ownership> {
            Box::pin(async { Ownership::NotOwned })
        }
        fn restriction_in<'a>(
            &'a self,
            db: &'a mut PgConnection,
            payer: Uuid,
        ) -> HostFuture<'a, Result<Option<String>, CoinError>> {
            Box::pin(async move {
                Ok(sqlx::query_scalar(
                    "SELECT account_value_restriction(id) FROM accounts WHERE id=$1 FOR SHARE",
                )
                .bind(payer)
                .fetch_one(db)
                .await?)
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
                self.ledger()
                    .with_adjustment_kind(AdjustmentKind::TopUp)
                    .adjust_in(
                        tx,
                        key,
                        payer,
                        coins,
                        payer,
                        &format!("wallet-top-up:{key}"),
                    )
                    .await
                    .map(|_| ())
                    .map_err(|_| CoinError::Unavailable)
            })
        }
        fn reverse_in<'a>(
            &'a self,
            _: &'a mut Transaction<'static, Postgres>,
            _: Uuid,
            _: Uuid,
            _: i64,
        ) -> HostFuture<'a, Result<Debit, CoinError>> {
            Box::pin(async { Err(CoinError::Unavailable) })
        }
        fn wallet(&self, payer: Uuid) -> HostFuture<'_, Result<WalletSnapshot, CoinError>> {
            Box::pin(async move {
                let balance = self
                    .ledger()
                    .balance(payer)
                    .await
                    .map_err(|_| CoinError::Unavailable)?;
                Ok(WalletSnapshot {
                    revision: 1,
                    total: balance.available + balance.reserved,
                    available: balance.available,
                })
            })
        }
    }

    async fn payment_test_pool() -> TestResult<(PgPool, PgPool, String)> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let admin = PgPool::connect(&url).await?;
        let schema = format!("bazaar_chargeback_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .after_connect(move |conn, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok((admin, pool, schema))
    }
    struct SellerSale {
        service: CoinPurchases,
        provider: TestProvider,
        payer: Uuid,
        seller: Uuid,
        order: crate::coin::CoinOrder,
        intent_id: Uuid,
        provider_reference: String,
        listing: Uuid,
        sale: Uuid,
    }

    async fn seller_sale(pool: &PgPool, gross: i64, payer_balance: i64) -> TestResult<SellerSale> {
        let payer = Uuid::now_v7();
        let seller = Uuid::now_v7();
        for account in [payer, seller] {
            sqlx::query(
                "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
             VALUES($1,$2,now(),'unused','active','en')",
            )
            .bind(account)
            .bind(format!("{account}@example.invalid"))
            .execute(pool)
            .await?;
        }
        let provider = TestProvider::new(&[9; 32])?;
        let host = Host(pool.clone());
        let mut service = CoinPurchases::new(
            pool.clone(),
            CoinSettings {
                enabled: true,
                packages: parse_packages(PACKAGE).ok_or("invalid package fixture")?,
                origin: "https://portal.example".into(),
                environment: "testing".into(),
            },
            provider.clone(),
            Arc::new(host.clone()),
        )
        .with_test_maturity();
        service.bazaar_reversals = true;
        let catalogue = service.catalogue(payer, None).await?;
        let package = catalogue.packages.first().ok_or("missing package")?;
        let order = service
            .create_order(
                payer,
                &CoinOrderRequest {
                    request_id: Uuid::now_v7(),
                    package_id: package.id,
                    quote_id: package.quote_id,
                    character_id: None,
                },
            )
            .await?;
        let (intent_id, provider_reference): (Uuid, String) = sqlx::query_as(
            "SELECT id,provider_reference FROM payment_intents
         WHERE id=(SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1)",
        )
        .bind(order.order_id)
        .fetch_one(pool)
        .await?;

        sqlx::query(
        "UPDATE coin_purchase_orders SET sandbox_captured_at=now()-interval '181 days' WHERE id=$1",
    )
    .bind(order.order_id)
    .execute(pool)
    .await?;
        let paid = serde_json::to_vec(&PaymentEvent {
            event_id: "historical-credit".into(),
            intent_id,
            provider_reference: provider_reference.clone(),
            amount: Amount {
                minor_units: order.price.minor_units,
                currency: order.price.currency.clone(),
            },
            state: IntentState::Succeeded,
        })?;
        assert_eq!(
            service.webhook(&paid, &provider.sign(&paid)?).await?,
            WebhookOutcome::Applied
        );
        assert_eq!(
            service.order(payer, order.request_id).await?.state,
            OrderState::Paid
        );

        let listing = Uuid::now_v7();
        let sale = Uuid::now_v7();
        let capture = Uuid::now_v7();
        let mut tx = pool.begin().await?;
        sqlx::query("UPDATE wallet_purchase_lots SET remaining=$2 WHERE purchase_id=$1")
            .bind(order.order_id)
            .bind(payer_balance)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
            .bind(seller)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id IN ($1,$2) ORDER BY account_id FOR UPDATE")
        .bind(payer).bind(seller).fetch_all(&mut *tx).await?;
        sqlx::query("INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at,leader,leader_max,reservation,tibia_funding,mature_coin_funding)
                 VALUES($1,$2,'character','auction','coins',$4,false,'completed',now(),$3,$4,$1,true,true)")
        .bind(listing).bind(seller).bind(payer).bind(gross).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO bazaar_settlements(id,listing_id,buyer,seller,currency,amount,commission,seller_net,reservation,idempotency_key,completed_at)
                 VALUES($1,$2,$3,$4,'coins',$5,$5-450,450,$2,'fixture',now())")
        .bind(sale).bind(listing).bind(payer).bind(seller).bind(gross).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,counterparty_id,amount,reference_id)
                 VALUES($1,'capture',$2,$3,$4,$5)",
        )
        .bind(capture)
        .bind(payer)
        .bind(seller)
        .bind(gross)
        .bind(sale)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
                 VALUES($1,$2,$3,$4,0)",
        )
        .bind(Uuid::now_v7())
        .bind(capture)
        .bind(payer)
        .bind(payer_balance - order.coins)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
        "INSERT INTO wallet_lot_allocations(operation_id,position,purchase_id,coins,was_pending)
                 VALUES($1,1,$2,$3,false)",
    )
    .bind(capture)
    .bind(order.order_id)
    .bind(gross)
    .execute(&mut *tx)
    .await?;
        wallet::bazaar_funding::credit_sale_in(&mut tx, capture, sale, seller, gross, 450).await?;
        tx.commit().await?;
        Ok(SellerSale {
            service,
            provider,
            payer,
            seller,
            order,
            intent_id,
            provider_reference,
            listing,
            sale,
        })
    }

    async fn seller_reversal(spent: i64, first_state: IntentState) -> TestResult {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let (admin, pool, schema) = payment_test_pool().await?;
        let SellerSale {
            service,
            provider,
            payer,
            seller,
            order,
            intent_id,
            provider_reference,
            listing,
            sale,
        } = seller_sale(&pool, 499, 0).await?;
        let host = Host(pool.clone());
        if spent > 0 {
            let mut tx = pool.begin().await?;
            host.ledger()
                .with_coin_maturity(true)
                .adjust_in(
                    &mut tx,
                    Uuid::now_v7(),
                    seller,
                    -spent,
                    seller,
                    "seller-spend-fixture",
                )
                .await?;
            tx.commit().await?;
        }
        // Unrelated mature funds must be left alone even when proceeds are short.
        let mut tx = pool.begin().await?;
        host.credit_in(&mut tx, Uuid::now_v7(), seller, 25).await?;
        tx.commit().await?;
        let event = |state, event_id: &str| {
            serde_json::to_vec(&PaymentEvent {
                event_id: event_id.to_owned(),
                intent_id,
                provider_reference: provider_reference.clone(),
                amount: Amount {
                    minor_units: order.price.minor_units,
                    currency: order.price.currency.clone(),
                },
                state,
            })
        };
        let body = event(first_state, "seller-reversal")?;
        let sig = provider.sign(&body)?;
        assert_eq!(service.webhook(&body, &sig).await?, WebhookOutcome::Applied);
        assert_eq!(service.webhook(&body, &sig).await?, WebhookOutcome::Replay);
        if first_state == IntentState::Refunded {
            let body = event(IntentState::Chargeback, "seller-later-chargeback")?;
            assert_eq!(
                service.webhook(&body, &provider.sign(&body)?).await?,
                WebhookOutcome::Applied
            );
        }
        let reversal: (Uuid, Uuid, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT r.payer_account_id,c.seller,c.gross,c.net,c.commission,c.debited
         FROM bazaar_chargeback_allocations c
         JOIN coin_purchase_reversals r ON r.id=c.reversal_id
         WHERE c.sale_allocation_id=(SELECT id FROM wallet_bazaar_sale_allocations WHERE sale_id=$1)",
    ).bind(sale).fetch_one(&pool).await?;
        assert_eq!(reversal, (payer, seller, 499, 450, 49, 450 - spent));
        assert_eq!(host.ledger().balance(seller).await?.available, 25);
        assert_eq!(host.ledger().balance(payer).await?.available, 0);
        let mut tx = pool.begin().await?;
        assert_eq!(wallet::outstanding_debt(&mut tx, seller).await?, spent);
        assert_eq!(wallet::outstanding_debt(&mut tx, payer).await?, 1);
        if spent > 0 {
            assert!(matches!(
                wallet::unlocked_in(&mut tx, seller).await,
                Err(wallet::Error::Refused(wallet::Refusal::DebtOutstanding))
            ));
            host.credit_in(&mut tx, Uuid::now_v7(), seller, spent + 10)
                .await?;
            assert_eq!(wallet::outstanding_debt(&mut tx, seller).await?, 0);
        }
        tx.commit().await?;
        assert_eq!(
            host.ledger().balance(seller).await?.available,
            25 + if spent > 0 { 10 } else { 0 }
        );
        assert_eq!(sqlx::query_scalar::<_,i64>(
        "SELECT count(*) FROM audit_log WHERE action='coin_purchase.reversal_recorded' AND target=$1",
    ).bind(order.order_id.to_string()).fetch_one(&pool).await?,1);
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT state::text FROM bazaar_listings WHERE id=$1")
                .bind(listing)
                .fetch_one(&pool)
                .await?,
            "completed"
        );

        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await?;
        admin.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn bazaar_chargeback_debits_seller_and_replays() -> TestResult {
        seller_reversal(0, IntentState::Chargeback).await
    }

    #[tokio::test]
    async fn bazaar_chargeback_records_seller_shortfall_once() -> TestResult {
        seller_reversal(225, IntentState::Refunded).await
    }

    async fn provider_full_recovery(payer_debit: i64, bazaar_gross: i64) -> TestResult {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let (admin, pool, schema) = payment_test_pool().await?;
        let SellerSale {
            service,
            provider,
            payer,
            seller,
            order,
            provider_reference,
            ..
        } = seller_sale(&pool, bazaar_gross, payer_debit).await?;
        let ledger = Host(pool.clone()).ledger();
        assert_eq!(ledger.balance(payer).await?.available, payer_debit);
        assert_eq!(ledger.balance(seller).await?.available, 450);
        let paid = service.order(payer, order.request_id).await?;
        assert!(paid.receipt_id.is_some());
        let service = Arc::new(service);
        let secret = "provider-full-recovery-secret-0123456789abcdef";
        let settings = WebhookSettings::from_lookup(|key| match key {
            "PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED" => Some("true".into()),
            "PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET" => Some(secret.into()),
            _ => None,
        })
        .ok_or("invalid provider webhook settings")?;
        let app = router(Some(Arc::new(ProviderWebhook::new(
            pool.clone(),
            service.clone(),
            provider,
            settings,
        ))));
        let body = serde_json::to_vec(&json!({
            "version": 1,
            "event_id": "full-recovery",
            "type": "chargeback",
            "order_reference": provider_reference,
            "amount": {"minor_units": order.price.minor_units, "currency": order.price.currency},
        }))?;
        let timestamp = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs(),
        )?;
        let signature =
            sign(secret.as_bytes(), timestamp, &body).ok_or("cannot sign provider event")?;
        for replay in [false, true] {
            let request = Request::post(PATH)
                .header(header::CONTENT_TYPE, "application/json")
                .header(TIMESTAMP_HEADER, timestamp)
                .header(SIGNATURE_HEADER, &signature)
                .body(Body::from(body.clone()))?;
            let response = app.clone().oneshot(request).await?;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "provider replay={replay}"
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&to_bytes(response.into_body(), 1024).await?)?,
                json!({"version": 1, "event_id": "full-recovery", "outcome": "applied", "replay": replay})
            );
        }
        let reversal: (String, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT r.outcome,r.coins,r.debited,r.bazaar_allocated,a.debited
             FROM coin_purchase_reversals r
             JOIN bazaar_chargeback_allocations a ON a.reversal_id=r.id
             WHERE r.order_id=$1",
        )
        .bind(order.order_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            reversal,
            (
                "debited".into(),
                order.coins,
                payer_debit,
                bazaar_gross,
                450
            )
        );
        assert_eq!(ledger.balance(payer).await?.available, 0);
        assert_eq!(ledger.balance(seller).await?.available, 0);
        let reversed = service.order(payer, order.request_id).await?;
        assert_eq!(reversed.state, OrderState::Chargeback);
        assert!(!reversed.review_required);
        assert_eq!(reversed.receipt_id, paid.receipt_id);
        let journal: String = sqlx::query_scalar(
            "SELECT outcome FROM payment_provider_webhook_events WHERE event_id='full-recovery'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(journal, "applied");
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await?;
        admin.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn provider_chargeback_fully_recovers_with_zero_payer_debit() -> TestResult {
        provider_full_recovery(0, 500).await
    }

    #[tokio::test]
    async fn provider_chargeback_fully_recovers_with_nonzero_payer_debit() -> TestResult {
        provider_full_recovery(1, 499).await
    }
}
