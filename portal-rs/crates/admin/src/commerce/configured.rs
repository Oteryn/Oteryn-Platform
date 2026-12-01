//! Production domain composition. Domain flags are independent of the staff route flag.
use super::*;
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
    pub(super) coin_refunds: Option<CoinRefunds>,
}

#[derive(Debug, Clone)]
pub(super) struct CoinRefunds {
    pub(super) dispatch: oteryn_payments::refund_policy::Dispatch,
    provider: &'static str,
    environment: String,
}

impl CoinRefunds {
    pub(super) fn configured(
        pool: PgPool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        let dispatch = oteryn_payments::refund_policy::Dispatch::configured(pool, &lookup)?;
        // Dispatch gives the qualified sandbox precedence over Stripe.
        let sandbox = oteryn_payments::coin::CoinSettings::from_lookup(&lookup);
        let (provider, environment) = if sandbox.enabled {
            ("test", sandbox.environment)
        } else {
            ("stripe", format!("stripe:{}", lookup("OTERYN_ENV")?))
        };
        Some(Self {
            dispatch,
            provider,
            environment,
        })
    }
}

enum RefundRoute {
    Legacy,
    SandboxPreCredit,
    ExactLot(Option<i64>),
}

#[derive(sqlx::FromRow)]
pub(super) struct RefundTarget {
    pub(super) id: Uuid,
    pub(super) account_id: Uuid,
    provider: String,
    environment: Option<String>,
    sandbox_pre_credit: Option<bool>,
}

impl RefundTarget {
    fn route(&self) -> RefundRoute {
        match self.sandbox_pre_credit {
            Some(true) => RefundRoute::SandboxPreCredit,
            Some(false) => RefundRoute::ExactLot(None),
            None => RefundRoute::Legacy,
        }
    }
}

// GET reads these facts without locks. Mutations hold the intent lock before
// loading the same facts, so settlement cannot change the selected route.
pub(super) async fn refund_targets(
    db: &mut PgConnection,
    ids: &[Uuid],
) -> Result<Vec<RefundTarget>, sqlx::Error> {
    sqlx::query_as(
        "SELECT i.id,i.account_id,i.provider,o.environment,
           CASE WHEN o.id IS NOT NULL THEN i.provider='test' AND i.state='succeeded'
           AND o.environment IN ('testing','preprod') AND o.state='processing'
           AND o.payer_account_id=i.account_id AND o.minor_units=i.amount AND o.currency=i.currency
           AND o.review_required AND o.receipt_id IS NULL
           AND NOT EXISTS (SELECT 1 FROM coin_purchase_reversals r WHERE r.order_id=o.id)
           AND EXISTS (SELECT 1 FROM payment_events e WHERE e.intent_id=i.id
                        AND e.provider=i.provider AND e.state='succeeded')
           AND NOT EXISTS (SELECT 1 FROM wallet_operations w WHERE w.id=i.id AND w.kind='top_up')
           END AS sandbox_pre_credit
         FROM payment_intents i LEFT JOIN coin_purchase_orders o ON o.payment_intent_id=i.id
         WHERE i.id=ANY($1)",
    )
    .bind(ids)
    .fetch_all(db)
    .await
}

async fn refund_route_in(db: &mut PgConnection, request: &Request) -> Result<RefundRoute, Error> {
    match request.command {
        Command::RefundCoins { coins } => return Ok(RefundRoute::ExactLot(Some(coins))),
        Command::Refund => {}
        _ => return Ok(RefundRoute::Legacy),
    }

    // Commerce has already fenced the account. Serialize with verified
    // settlement before reading the order and Wallet credit in a new snapshot.
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM payment_intents WHERE id=$1 FOR UPDATE")
        .bind(request.target)
        .fetch_optional(&mut *db)
        .await?
        .ok_or(Error::Invalid)?;
    Ok(refund_targets(db, &[request.target])
        .await?
        .first()
        .ok_or(Error::Invalid)?
        .route())
}

fn refund_review_matches(route: &RefundRoute, review: &Value) -> bool {
    let pre_credit = matches!(route, RefundRoute::SandboxPreCredit);
    !(review["sandbox_pre_credit"] == true && !pre_credit
        || review.get("coins").is_some() && pre_credit)
}

/// Provider capability for staff refund forms and pending rows.
#[derive(Debug, Default, Clone, Copy)]
pub struct RefundAvailability<'a> {
    pub(super) legacy: bool,
    pub(super) coin: Option<(&'a str, &'a str)>,
}

impl RefundAvailability<'_> {
    pub(super) fn can_submit(self, command: &Command) -> bool {
        match command {
            Command::Refund => self.legacy || self.coin.is_some(),
            Command::RefundCoins { .. } => self.coin.is_some(),
            _ => true,
        }
    }

    pub(super) fn approval_notice(
        self,
        kind: &str,
        target: &RefundTarget,
        review: &Value,
    ) -> Option<&'static str> {
        let route = if kind == "refund_coins" {
            RefundRoute::ExactLot(None)
        } else {
            target.route()
        };
        if kind == "refund" && !refund_review_matches(&route, review) {
            return Some("conflict");
        }
        let available = match route {
            RefundRoute::Legacy | RefundRoute::SandboxPreCredit => {
                self.legacy && target.provider == "test"
            }
            RefundRoute::ExactLot(_) => self.coin.is_some_and(|(provider, environment)| {
                target.provider == provider && target.environment.as_deref() == Some(environment)
            }),
        };
        (!available).then_some("refund-provider-unavailable")
    }
}

impl PaymentActions for ConfiguredPayments {
    fn refund_availability(&self) -> RefundAvailability<'_> {
        RefundAvailability {
            legacy: self
                .legacy
                .as_ref()
                .is_some_and(|legacy| legacy.refund_availability().legacy),
            coin: self
                .coin_refunds
                .as_ref()
                .map(|coin| (coin.provider, coin.environment.as_str())),
        }
    }

    async fn inspect(
        &self,
        connection: &mut PgConnection,
        request: &Request,
    ) -> Result<Value, Error> {
        let route = refund_route_in(connection, request).await?;
        if let RefundRoute::ExactLot(coins) = route {
            let policy = self.coin_refunds.as_ref().ok_or(Error::Disabled)?;
            let quote = policy
                .dispatch
                .preview_in(connection, request.target, coins)
                .await?;
            return Ok(
                json!({"coins":quote.coins,"amount":quote.amount.minor_units,"currency":quote.amount.currency}),
            );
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
        let route = refund_route_in(tx, request).await?;
        if matches!(request.command, Command::Refund) {
            let review: Value = sqlx::query_scalar(
                "SELECT COALESCE(review,'{}'::jsonb) FROM commerce_operations WHERE id=$1",
            )
            .bind(request.request_id)
            .fetch_one(&mut **tx)
            .await?;
            // Require a new review if credit arrived after a pre-credit quote.
            if !refund_review_matches(&route, &review) {
                return Err(Error::Conflict);
            }
        }
        if let RefundRoute::ExactLot(coins) = route {
            let policy = self.coin_refunds.as_ref().ok_or(Error::Disabled)?;
            let actor: Uuid =
                sqlx::query_scalar("SELECT actor_id FROM commerce_operations WHERE id=$1")
                    .bind(request.request_id)
                    .fetch_one(&mut **tx)
                    .await?;
            let refund = policy
                .dispatch
                .queue_in(tx, request.target, request.request_id, coins, actor, None)
                .await?;
            return Ok(
                json!({"intent":refund.intent,"queued":true,"coins":refund.coins,
                "amount":refund.amount.minor_units,"currency":refund.amount.currency}),
            );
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
pub fn domain_effects(
    pool: PgPool,
    flags: Flags,
    payments: Option<TestPaymentAdapter>,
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
        payments: ConfiguredPayments {
            legacy: payments,
            coin_refunds: CoinRefunds::configured(pool, |key| std::env::var(key).ok()),
        },
    }
}
