//! Production domain composition. Domain flags are independent of the staff route flag.
use super::*;
use oteryn_payments::refund_policy::Refund;
use oteryn_payments::{TestProvider, coin::CoinSettings, provider_webhook::WebhookSettings};
use oteryn_store::premium;
use oteryn_wallet as wallet;
use sqlx::PgConnection;
use std::sync::Arc;

#[derive(Debug, Clone, Copy)]
pub struct DomainAuthority;
impl wallet::AccountStateReader for DomainAuthority {
    async fn state(&self, connection: &mut PgConnection, account: Uuid) -> wallet::AccountState {
        match sqlx::query_scalar::<_, bool>("SELECT status='active' AND email_verified_at IS NOT NULL FROM accounts WHERE id=$1 FOR SHARE")
            .bind(account).fetch_optional(connection).await {
            Ok(Some(true)) => wallet::AccountState::Active,
            _ => wallet::AccountState::Unknown,
        }
    }
}
impl wallet::TransferBlockCheck for DomainAuthority {
    async fn permission(&self, _: &mut PgConnection, _: Uuid) -> wallet::TransferPermission {
        // Commerce never uses player-to-player transfers.
        wallet::TransferPermission::Unknown
    }
}
impl wallet::AuditHook for DomainAuthority {
    async fn adjustment(
        &self,
        connection: &mut PgConnection,
        event: &wallet::AdjustmentAudit,
    ) -> bool {
        let allowed = sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM accounts a JOIN account_roles ar ON ar.account_id=a.id JOIN role_permissions rp ON rp.role_id=ar.role_id WHERE a.id=$1 AND a.status='active' AND rp.permission='marketplace.manage')")
            .bind(event.actor_id).fetch_one(&mut *connection).await.unwrap_or(false);
        if !allowed {
            return false;
        }
        sqlx::query("INSERT INTO audit_log(actor,action,target,before,after,request_id) VALUES($1,'commerce.wallet.adjusted',$2,$3,$4,$5)")
            .bind(event.actor_id).bind(event.account_id.to_string())
            .bind(json!({"available":event.before.available,"reserved":event.before.reserved}))
            .bind(json!({"available":event.after.available,"reserved":event.after.reserved,"amount":event.amount}))
            .bind(event.operation_id).execute(connection).await.is_ok()
    }
}
impl premium::Accounts for DomainAuthority {
    fn state<'a>(
        &'a self,
        account: Uuid,
        connection: &'a mut PgConnection,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<premium::AccountState, premium::Error>> + Send + 'a>,
    > {
        Box::pin(async move {
            Ok(
                match wallet::AccountStateReader::state(self, connection, account).await {
                    wallet::AccountState::Active => premium::AccountState::Known,
                    _ => premium::AccountState::Unknown,
                },
            )
        })
    }
}
#[derive(Debug)]
pub struct ConfiguredPayments {
    legacy: Option<TestPaymentAdapter>,
    pub(super) coin_refunds: Option<oteryn_payments::refund_policy::Dispatch>,
    browser_receiver: bool,
    native_receiver: bool,
}

pub(super) enum RefundRoute {
    Legacy,
    SandboxPreCredit,
    ExactLot(Option<i64>),
}

pub(super) async fn refund_route_in(
    db: &mut PgConnection,
    target: Uuid,
    command: &Command,
) -> Result<RefundRoute, Error> {
    match command {
        Command::RefundCoins { coins } => return Ok(RefundRoute::ExactLot(Some(*coins))),
        Command::Refund => {}
        _ => return Ok(RefundRoute::Legacy),
    }

    // Commerce has already fenced the account. Serialize with verified
    // settlement before reading the order and Wallet credit in a new snapshot.
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM payment_intents WHERE id=$1 FOR UPDATE")
        .bind(target)
        .fetch_optional(&mut *db)
        .await?
        .ok_or(Error::Invalid)?;
    let pre_credit: Option<bool> = sqlx::query_scalar(
        "SELECT i.provider='test' AND i.state='succeeded'
           AND o.environment IN ('testing','preprod') AND o.state='processing'
           AND o.payer_account_id=i.account_id AND o.minor_units=i.amount AND o.currency=i.currency
           AND o.review_required AND o.receipt_id IS NULL
           AND NOT EXISTS (SELECT 1 FROM coin_purchase_reversals r WHERE r.order_id=o.id)
           AND EXISTS (SELECT 1 FROM payment_events e WHERE e.intent_id=i.id
                        AND e.provider=i.provider AND e.state='succeeded')
           AND NOT EXISTS (SELECT 1 FROM wallet_operations w WHERE w.id=i.id AND w.kind='top_up')
         FROM coin_purchase_orders o JOIN payment_intents i ON i.id=o.payment_intent_id
         WHERE i.id=$1",
    )
    .bind(target)
    .fetch_optional(db)
    .await?;
    Ok(match pre_credit {
        Some(true) => RefundRoute::SandboxPreCredit,
        Some(false) => RefundRoute::ExactLot(None),
        None => RefundRoute::Legacy,
    })
}

impl ConfiguredPayments {
    pub(super) fn new(
        pool: PgPool,
        legacy: Option<TestPaymentAdapter>,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let on = |key| lookup(key).as_deref() == Some("true");
        Self {
            legacy,
            browser_receiver: on("OTERYN_SHOP_ENABLED")
                && on("OTERYN_SHOP_TOP_UPS_ENABLED")
                && on("OTERYN_WALLET_ENABLED")
                && on("OTERYN_PAYMENTS_ENABLED")
                && TestProvider::configured_browser(&lookup).is_some(),
            native_receiver: CoinSettings::from_lookup(&lookup).enabled
                && WebhookSettings::from_lookup(&lookup).is_some(),
            coin_refunds: oteryn_payments::refund_policy::Dispatch::configured(pool, lookup),
        }
    }

    fn browser_refund_route(&self) -> Result<RefundRoute, Error> {
        self.browser_receiver
            .then_some(RefundRoute::Legacy)
            .ok_or(Error::Unavailable)
    }

    async fn refund_route_in(
        &self,
        db: &mut PgConnection,
        request: &Request,
    ) -> Result<RefundRoute, Error> {
        if !matches!(
            request.command,
            Command::Refund | Command::RefundCoins { .. }
        ) {
            return Err(Error::Invalid);
        }
        Ok(
            match refund_route_in(db, request.target, &request.command).await? {
                RefundRoute::SandboxPreCredit if !self.native_receiver => {
                    return Err(Error::Unavailable);
                }
                RefundRoute::Legacy => {
                    let browser_bound: bool = sqlx::query_scalar(
                        "SELECT EXISTS (
                    SELECT FROM store_web_topups t JOIN payment_intents i
                      ON COALESCE(t.payment_intent_id,t.intended_payment_intent_id)=i.id
                    WHERE i.id=$1 AND i.provider='test' AND t.account_id=i.account_id
                      AND t.minor_units=i.amount AND t.currency=i.currency
                )",
                    )
                    .bind(request.target)
                    .fetch_one(db)
                    .await?;
                    if !browser_bound {
                        return Err(Error::Conflict);
                    }
                    self.browser_refund_route()?
                }
                route => route,
            },
        )
    }
}

fn refund_review(quote: &Refund) -> Value {
    json!({
        "coins": quote.coins,
        "amount": quote.amount.minor_units,
        "currency": quote.amount.currency,
    })
}

async fn reconcile_in(db: &mut PgConnection, intent: Uuid) -> Result<Value, Error> {
    // Commerce already retains the payer's account lock. Keep the existing
    // active-payer check while reading the intent independently of its provider.
    let (active, review): (bool, Value) = sqlx::query_as(
        "SELECT a.status='active',
                jsonb_build_object('account',i.account_id,'amount',i.amount,'currency',i.currency,'state',i.state)
         FROM payment_intents i JOIN accounts a ON a.id=i.account_id WHERE i.id=$1 FOR SHARE OF i",
    )
    .bind(intent)
    .fetch_optional(db)
    .await?
    .ok_or(Error::Invalid)?;
    if !active {
        return Err(Error::Denied);
    }
    Ok(review)
}

impl PaymentActions for ConfiguredPayments {
    fn refund_providers(&self) -> RefundProviders {
        RefundProviders {
            legacy: self
                .legacy
                .as_ref()
                .is_some_and(|legacy| legacy.refund_providers().legacy),
            coin: self.coin_refunds.is_some(),
        }
    }

    fn supports_payment_intent_review(&self) -> bool {
        self.legacy
            .as_ref()
            .is_some_and(PaymentActions::supports_payment_intent_review)
    }

    async fn inspect(
        &self,
        connection: &mut PgConnection,
        request: &Request,
    ) -> Result<Value, Error> {
        if matches!(request.command, Command::Reconcile) {
            return reconcile_in(connection, request.target).await;
        }
        let route = self.refund_route_in(connection, request).await?;
        if let RefundRoute::ExactLot(coins) = route {
            let policy = self.coin_refunds.as_ref().ok_or(Error::Disabled)?;
            let quote = policy.preview_in(connection, request.target, coins).await?;
            return Ok(refund_review(&quote));
        }
        let mut review = self
            .legacy
            .as_ref()
            .ok_or(Error::Unavailable)?
            .inspect(connection, request)
            .await?;
        if matches!(route, RefundRoute::SandboxPreCredit) {
            review["sandbox_pre_credit"] = json!(true);
        }
        Ok(review)
    }

    async fn apply(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        request: &Request,
    ) -> Result<Value, Error> {
        if matches!(request.command, Command::Reconcile) {
            let review = reconcile_in(tx, request.target).await?;
            return Ok(json!({
                "resolution_code":"reviewed_no_payment_state_change",
                "state":review["state"],
                "intent":request.target
            }));
        }
        let route = self.refund_route_in(tx, request).await?;
        if matches!(
            request.command,
            Command::Refund | Command::RefundCoins { .. }
        ) {
            let (actor, review): (Uuid, Value) = sqlx::query_as(
                "SELECT actor_id, COALESCE(review,'{}'::jsonb) FROM commerce_operations WHERE id=$1",
            )
            .bind(request.request_id)
            .fetch_one(&mut **tx)
            .await?;
            // Require a new review if credit arrived after a pre-credit quote.
            if (review["sandbox_pre_credit"] == true
                && !matches!(route, RefundRoute::SandboxPreCredit))
                || (review.get("coins").is_some() && matches!(route, RefundRoute::SandboxPreCredit))
            {
                return Err(Error::Conflict);
            }
            if let RefundRoute::ExactLot(coins) = route {
                let policy = self.coin_refunds.as_ref().ok_or(Error::Disabled)?;
                // The preview holds the payment and purchase locks through booking.
                let current = policy.preview_in(tx, request.target, coins).await?;
                if review != refund_review(&current) {
                    return Err(Error::Conflict);
                }
                let refund = policy
                    .queue_in(tx, request.target, request.request_id, coins, actor, None)
                    .await?;
                return Ok(
                    json!({"intent":refund.intent,"queued":true,"coins":refund.coins,
                    "amount":refund.amount.minor_units,"currency":refund.amount.currency}),
                );
            }
        }
        self.legacy
            .as_ref()
            .ok_or(Error::Unavailable)?
            .apply(tx, request)
            .await
    }
}

pub type ConfiguredEffects =
    LedgerEffects<DomainAuthority, DomainAuthority, DomainAuthority, ConfiguredPayments>;

/// Shared by configured HTTP composition and the binary worker. The existing test
/// provider is available only outside production and only with explicit custody.
pub fn configured_payment_adapter(
    pool: PgPool,
) -> Result<Option<TestPaymentAdapter>, Box<dyn std::error::Error>> {
    if std::env::var("OTERYN_PAYMENTS_ENABLED").as_deref() != Ok("true")
        || std::env::var("OTERYN_ENV").as_deref() == Ok("production")
    {
        return Ok(None);
    }
    const KEY_FILE: &str = "OTERYN_COMMERCE_TEST_PROVIDER_KEY_FILE";
    let Some(path) = std::env::var_os(KEY_FILE) else {
        return Ok(None);
    };
    let mut key = zeroize::Zeroizing::new(Vec::new());
    std::io::Read::read_to_end(
        &mut oteryn_core::secret_file::open(KEY_FILE, path)?,
        &mut key,
    )
    .map_err(|_| "could not read OTERYN_COMMERCE_TEST_PROVIDER_KEY_FILE")?;
    let provider = oteryn_payments::TestProvider::new(&key)?;
    Ok(Some(TestPaymentAdapter::new(
        pool,
        provider,
        oteryn_payments::PaymentFlags { enabled: true },
    )))
}
/// `store` must already say whether the Game exchange is really available.
pub fn domain_effects(
    pool: PgPool,
    flags: Flags,
    payments: Option<TestPaymentAdapter>,
    store: oteryn_store::purchase::Settings,
) -> ConfiguredEffects {
    LedgerEffects {
        wallet: wallet::Ledger::new(
            pool.clone(),
            wallet::WalletFlags {
                enabled: flags.wallet,
            },
            DomainAuthority,
            DomainAuthority,
            DomainAuthority,
        ),
        premium: premium::repository::Ledger::new(
            pool.clone(),
            Arc::new(DomainAuthority),
            flags.premium,
        ),
        payments: ConfiguredPayments::new(pool.clone(), payments, |key| std::env::var(key).ok()),
        store: oteryn_store::delivery::Delivery::new(pool, store),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn browser_refunds_require_mounted_webhook_receiver() -> Result<(), sqlx::Error> {
        let pool = oteryn_db::lazy_pool("postgres://unused@127.0.0.1:1/unused")?;
        let configure = |disabled| {
            ConfiguredPayments::new(pool.clone(), None, |key| {
                Some(
                    match key {
                        "OTERYN_ENV" => "testing",
                        "OTERYN_SHOP_TEST_PAYMENT_KEY" => "browser-payment-test-key-fixture",
                        "OTERYN_SHOP_TEST_PAYMENTS_ENABLED"
                        | "OTERYN_SHOP_ENABLED"
                        | "OTERYN_SHOP_TOP_UPS_ENABLED"
                        | "OTERYN_WALLET_ENABLED"
                        | "OTERYN_PAYMENTS_ENABLED" => {
                            if Some(key) == disabled {
                                "false"
                            } else {
                                "true"
                            }
                        }
                        _ => return None,
                    }
                    .to_owned(),
                )
            })
        };
        assert!(matches!(
            configure(None).browser_refund_route(),
            Ok(RefundRoute::Legacy)
        ));
        for flag in [
            "OTERYN_SHOP_TEST_PAYMENTS_ENABLED",
            "OTERYN_SHOP_ENABLED",
            "OTERYN_SHOP_TOP_UPS_ENABLED",
            "OTERYN_WALLET_ENABLED",
            "OTERYN_PAYMENTS_ENABLED",
        ] {
            assert!(
                matches!(
                    configure(Some(flag)).browser_refund_route(),
                    Err(Error::Unavailable)
                ),
                "{flag}"
            );
        }
        Ok(())
    }
}
