//! Durable native coin orders: quotes, atomic order creation, the signed sandbox
//! webhook, the single wallet credit and its single reversal (refund or
//! chargeback). Identity, character ownership and the wallet are supplied by the
//! composing binary through `CoinHost`.
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
    sync::Arc,
};

use oteryn_db::outbox::OffsetDateTime;
use oteryn_wallet::{PurchaseCapture, PurchaseLot, PurchasePolicy, Refusal, coin_maturity_enabled};
use oteryn_web::session::BrowserSession;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use crate::coin::{
    CoinBalance, CoinCatalogue, CoinEvent, CoinOrder, CoinOrderRequest, CoinPackage, CoinSettings,
    EventState, MAX_COINS, MAX_RECENT_ORDERS, OrderState, PackageDef, Price, REVERSAL_REVIEW_CODE,
    REVIEW_CODE, VERSION,
};
use crate::{
    AccountReader, AccountState, Amount, Error, Intent, IntentState, PaymentEvent, PaymentFlags,
    PaymentProvider, Payments, TestProvider, WebhookOutcome,
    stripe::{METHOD as STRIPE_METHOD, StripeProvider},
};

const SANDBOX_METHOD: &str = "test:sandbox";

#[derive(Serialize, Deserialize)]
pub(crate) struct MaturityQuote {
    revision: String,
    method_holds: BTreeMap<String, i16>,
    trust_age_days: i32,
    trust_purchases: i64,
    trusted_at_quote: bool,
    #[serde(default)]
    trust_methods: BTreeSet<String>,
    #[serde(default)]
    stripe_merchant: Option<String>,
}

impl MaturityQuote {
    async fn for_payer(
        db: &mut PgConnection,
        payer: Uuid,
        stripe_merchant: Option<&str>,
    ) -> Result<Self, CoinError> {
        let method_holds: BTreeMap<String, i16> = serde_json::from_str(
            &std::env::var("OTERYN_COIN_MATURITY_METHOD_HOLDS").unwrap_or_else(|_| "{}".to_owned()),
        )
        .map_err(|_| CoinError::Unavailable)?;
        if method_holds.iter().any(|(code, days)| {
            !matches!(*days, 30 | 180)
                || !(1..=128).contains(&code.len())
                || !code.bytes().all(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || b":._-".contains(&byte)
                })
        }) {
            return Err(CoinError::Unavailable);
        }
        let trust_methods: BTreeSet<String> = if stripe_merchant.is_some() {
            serde_json::from_str(
                &std::env::var("OTERYN_COIN_MATURITY_TRUST_METHODS")
                    .unwrap_or_else(|_| "[]".to_owned()),
            )
            .map_err(|_| CoinError::Unavailable)?
        } else {
            BTreeSet::new()
        };
        if trust_methods.iter().any(|method| {
            let Some(market) = method
                .strip_prefix("stripe:card:")
                .and_then(|method| method.strip_suffix(":3ds_authenticated"))
            else {
                return true;
            };
            market.len() != 2 || !market.bytes().all(|byte| byte.is_ascii_lowercase())
        }) {
            return Err(CoinError::Unavailable);
        }
        let trust_age_days = std::env::var("OTERYN_COIN_MATURITY_TRUST_AGE_DAYS")
            .unwrap_or_else(|_| "90".to_owned())
            .parse::<i32>()
            .ok()
            .filter(|days| *days >= 0)
            .ok_or(CoinError::Unavailable)?;
        let trust_purchases = std::env::var("OTERYN_COIN_MATURITY_TRUST_PURCHASES")
            .unwrap_or_else(|_| "3".to_owned())
            .parse::<i64>()
            .ok()
            .filter(|purchases| *purchases > 0)
            .ok_or(CoinError::Unavailable)?;

        // The caller holds the identity lock. The wallet may not exist yet.
        sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1) ON CONFLICT DO NOTHING")
            .bind(payer)
            .execute(&mut *db)
            .await?;
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
            .bind(payer)
            .fetch_one(&mut *db)
            .await?;
        let as_of = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *db)
            .await?;
        let trusted_at_quote =
            oteryn_wallet::purchase_trust_in(db, payer, as_of, trust_age_days, trust_purchases)
                .await
                .map_err(|_| CoinError::Unavailable)?;
        let settings = serde_json::to_vec(&(
            &method_holds,
            trust_age_days,
            trust_purchases,
            &trust_methods,
            stripe_merchant,
        ))
        .map_err(|_| CoinError::Unavailable)?;
        Ok(Self {
            revision: format!("v1:{:x}", Sha256::digest(settings)),
            method_holds,
            trust_age_days,
            trust_purchases,
            trusted_at_quote,
            trust_methods,
            stripe_merchant: stripe_merchant.map(str::to_owned),
        })
    }

    pub(crate) fn matches_stripe(policy: &str, merchant: &str) -> bool {
        serde_json::from_str::<Self>(policy).is_ok_and(|policy| {
            policy.stripe_merchant.as_deref() == Some(merchant)
                && (1..=128).contains(&policy.revision.len())
                && !policy.revision.chars().any(char::is_control)
                && policy.trust_age_days >= 0
                && policy.trust_purchases > 0
                && policy
                    .method_holds
                    .values()
                    .all(|days| matches!(days, 30 | 180))
        })
    }

    fn policy(&self, method: &str) -> PurchasePolicy<'_> {
        PurchasePolicy {
            revision: &self.revision,
            hold_days: self.method_holds.get(method).copied().unwrap_or(30),
            trust_age_days: self.trust_age_days,
            trust_purchases: self.trust_purchases,
            trusted_at_quote: self.trusted_at_quote,
            method_allows_trust: self.trust_methods.contains(method),
        }
    }
}

/// Refusals mapped one to one onto the contract's HTTP codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CoinError {
    #[error("invalid data")]
    Invalid,
    #[error("authentication required")]
    Unauthorized,
    #[error("not permitted")]
    Forbidden,
    #[error("unknown request")]
    NotFound,
    #[error("request conflicts with durable state")]
    Conflict,
    #[error("temporarily unavailable")]
    Unavailable,
}
impl CoinError {
    fn from_payment_session(error: Error) -> Self {
        match error {
            Error::SessionExpired => Self::Unauthorized,
            _ => Self::Unavailable,
        }
    }
}

impl From<sqlx::Error> for CoinError {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}

/// Allowance for retained quotes and issuance per payer and provider scope in a rolling hour.
/// Consumed quotes count while recent or attached to an unpaid order.
pub const MAX_OUTSTANDING_QUOTES: i64 = 100;
/// Maximum expired, unconsumed quotes pruned by one catalogue request.
pub const QUOTE_PRUNE_BATCH: i64 = 100;

pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
    Owned,
    NotOwned,
    Unavailable,
}

fn ownership_result(ownership: Ownership) -> Result<(), CoinError> {
    match ownership {
        Ownership::Owned => Ok(()),
        Ownership::NotOwned => Err(CoinError::Forbidden),
        Ownership::Unavailable => Err(CoinError::Unavailable),
    }
}

/// One consistent wallet read for the payer. There is one coin class:
/// `available` is the whole unreserved balance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalletSnapshot {
    pub revision: i64,
    pub total: i64,
    pub available: i64,
}

/// Outcome of reversing one purchase credit in the caller's transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Debit {
    /// The whole credit was debited from the unreserved coin balance.
    Debited,
    /// The unreserved coin balance no longer covers it; nothing was debited.
    Insufficient,
}

/// Adapters owned by the composing binary. Failures must never grant access.
pub trait CoinHost: Send + Sync {
    /// Resolve a `game:account-services` bearer token to its current account.
    fn payer<'a>(&'a self, bearer: &'a str) -> HostFuture<'a, Result<Uuid, CoinError>>;
    /// Whether the payer currently owns the character.
    fn ownership(&self, payer: Uuid, character: Uuid) -> HostFuture<'_, Ownership>;
    /// Revalidate ownership under the caller's transaction and retain the
    /// projection fence through its commit. Hosts without a fence refuse.
    fn ownership_in<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: Uuid,
        _: Uuid,
    ) -> HostFuture<'a, Ownership> {
        Box::pin(async { Ownership::Unavailable })
    }
    /// Why the payer may not buy now (`None`: eligible), read (and locked) in
    /// the caller's transaction. A missing account is a restriction.
    fn restriction_in<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        payer: Uuid,
    ) -> HostFuture<'a, Result<Option<String>, CoinError>>;
    /// Credit once under the wallet lock, enforcing MAX_COINS on the total.
    /// Return Conflict without a credit when the ceiling would be exceeded;
    /// the caller then retains the paid settlement for reconciliation.
    fn credit_in<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        key: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> HostFuture<'a, Result<(), CoinError>>;
    /// Debit the requested recovery from the unreserved balance under the
    /// caller's Wallet lock, keyed by `key`, regardless of payer restrictions.
    fn reverse_in<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        key: Uuid,
        payer: Uuid,
        coins: i64,
    ) -> HostFuture<'a, Result<Debit, CoinError>>;
    fn wallet(&self, payer: Uuid) -> HostFuture<'_, Result<WalletSnapshot, CoinError>>;

    /// Read the wallet in the same database snapshot as the purchase review state.
    fn wallet_in<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        payer: Uuid,
    ) -> HostFuture<'a, Result<WalletSnapshot, CoinError>> {
        Box::pin(async move {
            if payer.is_nil() || self.restriction_in(tx, payer).await?.is_some() {
                return Err(CoinError::Unavailable);
            }
            let (balance, revision) = oteryn_wallet::read_snapshot_in(tx, payer)
                .await
                .map_err(|_| CoinError::Unavailable)?;
            Ok(WalletSnapshot {
                revision,
                total: balance
                    .available
                    .checked_add(balance.reserved)
                    .ok_or(CoinError::Unavailable)?,
                available: balance.available,
            })
        })
    }
}

/// A host storage failure inside a verified event is retryable (the event
/// rolls back and the provider redelivers it); any other host refusal stays a
/// denial.
fn host_error(error: CoinError) -> Error {
    match error {
        CoinError::Unavailable => Error::Unavailable,
        _ => Error::AccountDenied,
    }
}

/// Append one `audit_log` row on the caller's connection or transaction.
pub(crate) async fn audit(
    connection: &mut PgConnection,
    actor: Option<Uuid>,
    action: &str,
    target: &str,
    request: Uuid,
    before: Value,
    after: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO audit_log(actor,action,target,before,after,request_id) VALUES($1,$2,$3,$4::text::jsonb,$5::text::jsonb,$6)")
        .bind(actor).bind(action).bind(target).bind(before.to_string()).bind(after.to_string()).bind(request)
        .execute(connection).await?;
    Ok(())
}

/// Payments account policy through the host; errors deny.
pub struct HostAccounts {
    pool: PgPool,
    host: Arc<dyn CoinHost>,
}
impl std::fmt::Debug for HostAccounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostAccounts").finish_non_exhaustive()
    }
}
impl AccountReader for HostAccounts {
    async fn state_in(
        &self,
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<AccountState, Error> {
        Ok(match self.host.restriction_in(connection, id).await {
            Ok(None) => AccountState::Active,
            Ok(Some(_)) => AccountState::Restricted,
            Err(CoinError::Unavailable) => return Err(Error::Unavailable),
            Err(_) => AccountState::Unknown,
        })
    }
    async fn state(&self, account_id: Uuid) -> Result<AccountState, Error> {
        let mut connection = self.pool.acquire().await?;
        Ok(
            match self.host.restriction_in(&mut connection, account_id).await {
                Ok(None) => AccountState::Active,
                Ok(Some(_)) => AccountState::Restricted,
                Err(CoinError::Unavailable) => return Err(Error::Unavailable),
                Err(_) => AccountState::Unknown,
            },
        )
    }
}

macro_rules! order_columns {
    () => {
        order_columns!("code")
    };
    ($code:expr) => {
        concat!(
            "id,payer_account_id,payment_intent_id,request_id,revision,package_id,quote_id,character_id,coins,minor_units,currency,exponent,state,checkout_url,receipt_id,review_required,",
            $code,
            ",sandbox_expired_at IS NOT NULL AS sandbox_expired,environment,
         CASE WHEN checkout_url IS NOT NULL AND environment LIKE 'stripe:%' THEN (
             SELECT q.maturity_policy->>'stripe_merchant'
             FROM coin_purchase_quotes q
             WHERE q.id=coin_purchase_orders.quote_id AND (
                 coin_purchase_orders.stripe_checkout_started_at IS NULL OR EXISTS (
                     SELECT 1 FROM stripe_checkout_requests r
                     WHERE r.order_id=coin_purchase_orders.id
                       AND r.environment=coin_purchase_orders.environment
                       AND r.merchant=q.maturity_policy->>'stripe_merchant'
                 )
             )
         ) END AS checkout_merchant"
        )
    };
}

#[derive(Debug, Clone)]
struct OrderRow {
    order: CoinOrder,
    payer: Uuid,
    intent: Uuid,
    sandbox_expired: bool,
    environment: String,
    checkout_merchant: Option<String>,
}

pub(crate) struct CheckoutStatus {
    pub(crate) order: CoinOrder,
    pub(crate) bound: bool,
    pub(crate) sandbox_actions: bool,
    pub(crate) can_pay: bool,
    pub(crate) retry_credit: bool,
}

pub(super) struct SandboxDecision {
    record_capture: bool,
}

fn stripe_environment(environment: &str) -> bool {
    environment.starts_with("stripe:")
}

async fn lock_character_issuance(tx: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(22005160000)")
        .execute(tx)
        .await?;
    Ok(())
}

async fn lock_character_purchase_account(
    tx: &mut PgConnection,
    payer: Uuid,
) -> Result<(), sqlx::Error> {
    // Character creation can hold this row while waiting to publish through
    // the issuer. Defer the purchase if the row is busy so the issuer can proceed.
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE NOWAIT")
        .bind(payer)
        .fetch_optional(tx)
        .await?;
    Ok(())
}

fn order_row(row: &PgRow) -> Result<OrderRow, CoinError> {
    let exponent: i16 = row.try_get("exponent")?;
    let state: String = row.try_get("state")?;
    let environment: String = row.try_get("environment")?;
    Ok(OrderRow {
        payer: row.try_get("payer_account_id")?,
        intent: row.try_get("payment_intent_id")?,
        sandbox_expired: row.try_get("sandbox_expired")?,
        checkout_merchant: row.try_get("checkout_merchant")?,
        order: CoinOrder {
            version: VERSION,
            order_id: row.try_get("id")?,
            request_id: row.try_get("request_id")?,
            revision: row.try_get("revision")?,
            package_id: row.try_get("package_id")?,
            quote_id: row.try_get("quote_id")?,
            character_id: row.try_get("character_id")?,
            coins: row.try_get("coins")?,
            price: Price {
                minor_units: row.try_get("minor_units")?,
                currency: row.try_get("currency")?,
                exponent: u8::try_from(exponent).map_err(|_| CoinError::Unavailable)?,
            },
            sandbox: environment != "stripe:production",
            state: OrderState::parse(&state).ok_or(CoinError::Unavailable)?,
            checkout_url: row.try_get("checkout_url")?,
            receipt_id: row.try_get("receipt_id")?,
            review_required: row.try_get("review_required")?,
            code: row.try_get("code")?,
        },
        environment,
    })
}
fn binding(package: Uuid, quote: Uuid, character: Option<Uuid>) -> Value {
    json!({"package_id": package, "quote_id": quote, "character_id": character})
}
enum Created {
    Inserted(OrderRow),
    Existing(OrderRow),
}

#[derive(Clone, Debug)]
pub(super) enum CoinProvider {
    Sandbox(TestProvider),
    Stripe(StripeProvider),
}

impl CoinProvider {
    pub(super) fn merchant(&self) -> Option<&str> {
        match self {
            Self::Stripe(provider) => provider.merchant(),
            Self::Sandbox(_) => None,
        }
    }

    fn sandbox(&self) -> bool {
        matches!(self, Self::Sandbox(_))
    }

    fn sign(&self, body: &[u8]) -> Result<Vec<u8>, Error> {
        match self {
            Self::Sandbox(provider) => provider.sign(body),
            Self::Stripe(_) => Err(Error::Disabled),
        }
    }
}

impl PaymentProvider for CoinProvider {
    fn name(&self) -> &'static str {
        match self {
            Self::Sandbox(provider) => provider.name(),
            Self::Stripe(provider) => provider.name(),
        }
    }

    async fn create_intent(&self, id: Uuid, amount: &Amount) -> Result<String, Error> {
        match self {
            Self::Sandbox(provider) => provider.create_intent(id, amount).await,
            Self::Stripe(provider) => provider.create_intent(id, amount).await,
        }
    }

    fn verify_webhook_signature(&self, body: &[u8], signature: &[u8]) -> Result<(), Error> {
        match self {
            Self::Sandbox(provider) => provider.verify_webhook_signature(body, signature),
            // Stripe deliveries are authenticated and translated by the Stripe adapter.
            Self::Stripe(_) => Err(Error::BadSignature),
        }
    }

    fn parse_event(&self, body: &[u8]) -> Result<PaymentEvent, Error> {
        match self {
            Self::Sandbox(provider) => provider.parse_event(body),
            Self::Stripe(provider) => provider.parse_event(body),
        }
    }

    async fn refund(&self, id: Uuid, amount: &Amount) -> Result<String, Error> {
        match self {
            Self::Sandbox(provider) => provider.refund(id, amount).await,
            Self::Stripe(provider) => provider.refund(id, amount).await,
        }
    }
}

/// Durable local purchase state shared by the configured checkout providers.
pub struct CoinPurchases {
    pool: PgPool,
    settings: CoinSettings,
    provider: CoinProvider,
    payments: Payments<CoinProvider, HostAccounts>,
    host: Arc<dyn CoinHost>,
    coin_maturity: bool,
}
impl std::fmt::Debug for CoinPurchases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoinPurchases").finish_non_exhaustive()
    }
}

impl CoinPurchases {
    #[cfg(test)]
    fn new(
        pool: PgPool,
        settings: CoinSettings,
        provider: TestProvider,
        host: Arc<dyn CoinHost>,
    ) -> Self {
        Self::with_provider(pool, settings, CoinProvider::Sandbox(provider), host)
    }

    pub(super) fn with_provider(
        pool: PgPool,
        settings: CoinSettings,
        provider: CoinProvider,
        host: Arc<dyn CoinHost>,
    ) -> Self {
        let payments = Payments::new(
            pool.clone(),
            provider.clone(),
            HostAccounts {
                pool: pool.clone(),
                host: host.clone(),
            },
            PaymentFlags {
                enabled: settings.enabled,
            },
        );
        Self {
            pool,
            settings,
            provider,
            payments,
            host,
            coin_maturity: coin_maturity_enabled(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_maturity(mut self) -> Self {
        self.coin_maturity = true;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_test_maturity_flag(mut self, enabled: bool) -> Self {
        self.coin_maturity = enabled;
        self
    }

    pub(super) fn maturity_enabled(&self) -> bool {
        self.coin_maturity
    }

    fn enabled(&self) -> Result<(), CoinError> {
        if self.settings.enabled {
            Ok(())
        } else {
            Err(CoinError::Unavailable)
        }
    }

    fn issuance_enabled(&self) -> Result<(), CoinError> {
        self.enabled()?;
        if self.provider.merchant().is_some()
            && (!self.coin_maturity || self.settings.packages.is_empty())
        {
            return Err(CoinError::Unavailable);
        }
        self.checkout_configured()
    }

    fn checkout_configured(&self) -> Result<(), CoinError> {
        match &self.provider {
            CoinProvider::Stripe(provider) if !provider.checkout_ready => {
                Err(CoinError::Unavailable)
            }
            _ => Ok(()),
        }
    }

    /// The payer always comes from the token, never from the request.
    pub async fn payer(&self, bearer: &str) -> Result<Uuid, CoinError> {
        self.enabled()?;
        self.host.payer(bearer).await
    }

    /// Why the payer may not buy now: the host's account restrictions (taking
    /// its account lock), then a coin purchase hold. Errors deny.
    async fn restriction(
        &self,
        connection: &mut PgConnection,
        payer: Uuid,
    ) -> Result<Option<String>, CoinError> {
        if let Some(reason) = self.host.restriction_in(connection, payer).await? {
            return Ok(Some(reason));
        }
        let held: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM coin_purchase_holds WHERE account_id=$1)",
        )
        .bind(payer)
        .fetch_one(connection)
        .await?;
        Ok(held.then(|| "coin_purchase_hold".to_owned()))
    }

    /// The refusal of a restricted payer is audited after the caller's
    /// transaction has rolled back, so it survives the refusal.
    async fn refused(
        &self,
        payer: Uuid,
        request: Uuid,
        stage: &str,
        reason: &str,
        session: Option<&BrowserSession>,
    ) -> Result<(), CoinError> {
        let mut tx = self.pool.begin().await?;
        audit(
            &mut tx,
            Some(payer),
            "coin_purchase.payment_refused",
            &payer.to_string(),
            request,
            Value::Null,
            json!({"stage": stage, "reason": reason}),
        )
        .await?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(CoinError::Unauthorized);
        }
        tx.commit().await?;
        Ok(())
    }

    /// Read any payment restriction and whether the order has a maturity policy.
    async fn payment_eligibility(
        &self,
        payer: Uuid,
        order: Uuid,
    ) -> Result<(Option<String>, bool), CoinError> {
        let mut connection = self.pool.acquire().await?;
        let restriction = self.restriction(&mut connection, payer).await?;
        let policy: Option<String> = sqlx::query_scalar(
            "SELECT q.maturity_policy::text
             FROM coin_purchase_orders o JOIN coin_purchase_quotes q ON q.id=o.quote_id
             WHERE o.id=$1 AND o.payer_account_id=$2",
        )
        .bind(order)
        .bind(payer)
        .fetch_one(&mut *connection)
        .await?;
        let has_policy = policy.is_some();
        let requote = match self.provider.merchant() {
            Some(merchant) => {
                !self.coin_maturity
                    || !policy
                        .as_deref()
                        .is_some_and(|policy| MaturityQuote::matches_stripe(policy, merchant))
            }
            None => self.coin_maturity && !has_policy,
        };
        let restriction =
            restriction.or_else(|| requote.then(|| "purchase_requote_required".to_owned()));
        Ok((restriction, has_policy))
    }

    /// Checkout and sandbox payment refuse a restricted payer before any
    /// provider call (409, changed account eligibility).
    async fn payable(
        &self,
        payer: Uuid,
        order: Uuid,
        stage: &str,
        session: Option<&BrowserSession>,
    ) -> Result<bool, CoinError> {
        let (restriction, has_policy) = self.payment_eligibility(payer, order).await?;
        match restriction {
            None => {
                self.require_payment_window(payer, order, stage, session)
                    .await?;
                Ok(has_policy)
            }
            Some(reason) => {
                self.refused(payer, order, stage, &reason, session).await?;
                Err(CoinError::Conflict)
            }
        }
    }

    async fn require_payment_window(
        &self,
        payer: Uuid,
        order: Uuid,
        stage: &str,
        session: Option<&BrowserSession>,
    ) -> Result<(), CoinError> {
        if crate::order_expiry::payment_admission_time(&self.pool, order)
            .await?
            .is_none()
        {
            self.refused(payer, order, stage, "unpaid_24h", session)
                .await?;
            return Err(CoinError::Conflict);
        }
        Ok(())
    }

    /// An identical replay returns the current order; any changed binding is
    /// refused with 409 and audited, and never creates or alters an order.
    async fn replay(
        &self,
        payer: Uuid,
        existing: OrderRow,
        request: &CoinOrderRequest,
        session: Option<&BrowserSession>,
    ) -> Result<CoinOrder, CoinError> {
        let order = &existing.order;
        if order.package_id == request.package_id
            && order.quote_id == request.quote_id
            && order.character_id == request.character_id
        {
            return Ok(self.public_order(existing));
        }
        let mut tx = self.pool.begin().await?;
        audit(
            &mut tx,
            Some(payer),
            "coin_purchase.request_replay_refused",
            &request.request_id.to_string(),
            request.request_id,
            binding(order.package_id, order.quote_id, order.character_id),
            binding(request.package_id, request.quote_id, request.character_id),
        )
        .await?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(CoinError::Unauthorized);
        }
        tx.commit().await?;
        Err(CoinError::Conflict)
    }

    async fn owned(&self, payer: Uuid, character: Uuid) -> Result<(), CoinError> {
        ownership_result(self.host.ownership(payer, character).await)
    }

    pub(crate) fn browser_packages(&self) -> &[PackageDef] {
        &self.settings.packages
    }

    /// Read one page of the payer's orders, newest first, independently of
    /// quote issuance. Returns the cursor for the next page, if any.
    pub(crate) async fn order_history(
        &self,
        payer: Uuid,
        account_only: bool,
        after: Option<Uuid>,
    ) -> Result<(Vec<CoinOrder>, Option<Uuid>), CoinError> {
        self.enabled()?;
        let mut connection = self.pool.acquire().await?;
        let mut orders = self
            .recent_orders(
                &mut connection,
                payer,
                account_only,
                after,
                MAX_RECENT_ORDERS + 1,
            )
            .await?;
        let next = if i64::try_from(orders.len()).ok() == Some(MAX_RECENT_ORDERS + 1) {
            orders.pop();
            orders.last().map(|order| order.order_id)
        } else {
            None
        };
        Ok((orders, next))
    }

    pub(crate) async fn browser_quote(
        &self,
        payer: Uuid,
        package: Uuid,
        session: &BrowserSession,
    ) -> Result<CoinPackage, CoinError> {
        if !self
            .browser_packages()
            .iter()
            .any(|entry| entry.id == package)
        {
            return Err(CoinError::Invalid);
        }
        self.catalogue_for(payer, None, Some(package), Some(session))
            .await?
            .packages
            .pop()
            .ok_or(CoinError::Invalid)
    }

    /// Issues independent quotes within a bounded payer and provider allowance, then
    /// reuses matching live quotes. Expired unused quotes are pruned in batches.
    pub async fn catalogue(
        &self,
        payer: Uuid,
        character: Option<Uuid>,
    ) -> Result<CoinCatalogue, CoinError> {
        self.catalogue_for(payer, character, None, None).await
    }

    async fn catalogue_for(
        &self,
        payer: Uuid,
        character: Option<Uuid>,
        browser_package: Option<Uuid>,
        session: Option<&BrowserSession>,
    ) -> Result<CoinCatalogue, CoinError> {
        self.issuance_enabled()?;
        if let Some(character) = character {
            self.owned(payer, character).await?;
        }
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        if character.is_some() {
            lock_character_issuance(&mut tx).await?;
        }
        if browser_package.is_some() && self.restriction(&mut tx, payer).await?.is_some() {
            return Err(CoinError::Conflict);
        }
        let maturity_enabled = self.coin_maturity;
        if maturity_enabled {
            if character.is_some() {
                lock_character_purchase_account(&mut tx, payer).await?;
            } else {
                sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
                    .bind(payer)
                    .fetch_optional(&mut *tx)
                    .await?;
            }
        }
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 90105))")
            .bind(payer)
            .execute(&mut *tx)
            .await?;
        if let Some(character) = character {
            ownership_result(self.host.ownership_in(&mut tx, payer, character).await)?;
        }
        if maturity_enabled {
            // Retire unused incompatible quotes before counting the allowance.
            // Consumed quotes retain the exact evidence accepted by their orders.
            sqlx::query(
                "DELETE FROM coin_purchase_quotes WHERE id IN (
                     SELECT q.id FROM coin_purchase_quotes q
                     WHERE q.payer_account_id=$1 AND q.environment=$2
                       AND q.consumed_at IS NULL AND q.maturity_policy IS NULL
                       AND NOT EXISTS (SELECT FROM coin_purchase_orders o WHERE o.quote_id=q.id)
                     ORDER BY id LIMIT $3
                 )",
            )
            .bind(payer)
            .bind(&self.settings.environment)
            .bind(MAX_OUTSTANDING_QUOTES)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("DELETE FROM coin_purchase_quotes WHERE id IN (SELECT q.id FROM coin_purchase_quotes q WHERE q.payer_account_id=$1 AND q.consumed_at IS NULL AND q.expires_at<=clock_timestamp() AND q.created_at<=clock_timestamp()-interval '1 hour' AND NOT EXISTS (SELECT 1 FROM coin_purchase_orders o WHERE o.quote_id=q.id) ORDER BY q.created_at,q.id LIMIT $2 FOR UPDATE OF q)")
            .bind(payer).bind(QUOTE_PRUNE_BATCH).execute(&mut *tx).await?;
        let mut outstanding = self.capacity_used(&mut tx, payer, true).await?;
        // A refused catalogue retains cleanup but issues no partial catalogue.
        sqlx::query("SAVEPOINT quote_issuance")
            .execute(&mut *tx)
            .await?;
        let maturity_policy = if maturity_enabled {
            let policy = MaturityQuote::for_payer(&mut tx, payer, self.provider.merchant()).await?;
            Some(serde_json::to_string(&policy).map_err(|_| CoinError::Unavailable)?)
        } else {
            None
        };
        let mut packages = Vec::with_capacity(self.settings.packages.len());
        for package in self
            .settings
            .packages
            .iter()
            .filter(|package| browser_package.is_none_or(|id| id == package.id))
        {
            let (quote, valid_for_seconds) = if outstanding >= MAX_OUTSTANDING_QUOTES {
                let existing: Option<(Uuid, i32)> = sqlx::query_as("SELECT id, greatest(1, floor(extract(epoch FROM expires_at-clock_timestamp())))::integer FROM coin_purchase_quotes WHERE payer_account_id=$1 AND character_id IS NOT DISTINCT FROM $2 AND package_id=$3 AND coins=$4 AND minor_units=$5 AND currency=$6 AND exponent=$7 AND environment=$8 AND consumed_at IS NULL AND expires_at>=clock_timestamp()+interval '1 second' AND (NOT $9 OR maturity_policy IS NOT NULL) AND (maturity_policy->>'stripe_merchant') IS NOT DISTINCT FROM $10 ORDER BY created_at DESC LIMIT 1")
                    .bind(payer).bind(character).bind(package.id).bind(package.coins)
                    .bind(package.price.minor_units).bind(&package.price.currency).bind(i16::from(package.price.exponent))
                    .bind(&self.settings.environment).bind(maturity_enabled).bind(self.provider.merchant()).fetch_optional(&mut *tx).await?;
                let Some((id, seconds)) = existing else {
                    sqlx::query("ROLLBACK TO SAVEPOINT quote_issuance")
                        .execute(&mut *tx)
                        .await?;
                    if let Some(session) = session
                        && !session.live_in(&mut tx).await?
                    {
                        return Err(CoinError::Unauthorized);
                    }
                    tx.commit().await?;
                    return Err(CoinError::Unavailable);
                };
                (
                    id,
                    u16::try_from(seconds).map_err(|_| CoinError::Unavailable)?,
                )
            } else {
                let quote = oteryn_core::new_id();
                sqlx::query("INSERT INTO coin_purchase_quotes (id,payer_account_id,character_id,package_id,coins,minor_units,currency,exponent,environment,expires_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,clock_timestamp()+make_interval(secs=>$10))")
                    .bind(quote).bind(payer).bind(character).bind(package.id).bind(package.coins)
                    .bind(package.price.minor_units).bind(&package.price.currency).bind(i16::from(package.price.exponent))
                    .bind(&self.settings.environment).bind(f64::from(package.valid_for_seconds))
                    .execute(&mut *tx).await?;
                outstanding += 1;
                if let Some(policy) = &maturity_policy {
                    sqlx::query("UPDATE coin_purchase_quotes SET maturity_policy=$2::text::jsonb WHERE id=$1")
                        .bind(quote).bind(policy).execute(&mut *tx).await?;
                }
                (quote, package.valid_for_seconds)
            };
            packages.push(CoinPackage {
                id: package.id,
                quote_id: quote,
                title: package.title.clone(),
                coins: package.coins,
                price: package.price.clone(),
                valid_for_seconds,
            });
        }
        let recent_orders = if browser_package.is_none() {
            self.recent_orders(&mut tx, payer, false, None, MAX_RECENT_ORDERS)
                .await?
        } else {
            vec![]
        };
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(CoinError::Unauthorized);
        }
        tx.commit().await?;
        Ok(CoinCatalogue {
            version: VERSION,
            sandbox: self.settings.environment != "stripe:production",
            character_id: character,
            packages,
            recent_orders,
        })
    }

    /// Both budgets share one definition of unpaid exposure in the active
    /// provider environment (and merchant under maturity). Orders of another
    /// environment stay replayable without counting here. A verified full
    /// reversal before delivery keeps the order in review but frees its slot.
    async fn capacity_used(
        &self,
        tx: &mut PgConnection,
        payer: Uuid,
        include_unused_and_recent: bool,
    ) -> Result<i64, CoinError> {
        Ok(sqlx::query_scalar(
            "SELECT count(*) FROM (
                SELECT 1
                FROM coin_purchase_quotes q
                LEFT JOIN coin_purchase_orders o ON o.quote_id=q.id
                WHERE q.payer_account_id=$1 AND q.environment=$2
                  AND (NOT $4 OR (q.maturity_policy->>'stripe_merchant') IS NOT DISTINCT FROM $3)
                  AND (NOT $4 OR q.maturity_policy IS NOT NULL OR
                    (o.id IS NOT NULL AND
                     (o.state <> 'awaiting_payment' OR o.review_required
                      OR o.sandbox_captured_at IS NOT NULL
                      OR o.stripe_checkout_started_at IS NOT NULL)))
                  AND (
                    ($5 AND (q.consumed_at IS NULL OR q.created_at>clock_timestamp()-interval '1 hour'))
                    OR (o.state IN ('awaiting_payment','processing') AND NOT EXISTS (
                        SELECT FROM coin_purchase_reversals r
                        JOIN payment_intents i ON i.id=o.payment_intent_id AND i.provider=r.provider
                        WHERE r.order_id=o.id AND r.outcome='fenced' AND NOT r.partial
                          AND i.state IN ('refunded','chargeback')
                    ))
                  )
                LIMIT $6
             ) eligible",
        )
        .bind(payer)
        .bind(&self.settings.environment)
        .bind(self.provider.merchant())
        .bind(self.coin_maturity)
        .bind(include_unused_and_recent)
        .bind(MAX_OUTSTANDING_QUOTES)
        .fetch_one(tx)
        .await?)
    }

    async fn recent_orders(
        &self,
        connection: &mut PgConnection,
        payer: Uuid,
        account_only: bool,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<CoinOrder>, CoinError> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            // Browser reads show an exhausted refund delivery; the native
            // order wire keeps the stored code.
            order_columns!(concat!(
                "CASE WHEN $3 AND ",
                crate::refund_policy::refund_delivery_exhausted!("coin_purchase_orders"),
                " THEN 'COIN_ORDER_REFUND_EXHAUSTED' ELSE code END AS code"
            )),
            " FROM coin_purchase_orders
              WHERE payer_account_id=$1 AND (NOT $3 OR character_id IS NULL)
                AND ($4::uuid IS NULL OR (created_at,id) < (
                    SELECT created_at,id FROM coin_purchase_orders
                    WHERE payer_account_id=$1 AND id=$4 AND (NOT $3 OR character_id IS NULL)
                ))
              ORDER BY created_at DESC, id DESC LIMIT $2"
        ))
        .bind(payer)
        .bind(limit)
        .bind(account_only)
        .bind(after)
        .fetch_all(connection)
        .await?;
        rows.iter()
            .map(|row| order_row(row).map(|row| self.public_order(row)))
            .collect()
    }

    /// Reservations are excluded. Review tracks unresolved processing and active holds.
    pub async fn balance(&self, payer: Uuid) -> Result<CoinBalance, CoinError> {
        self.enabled()?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut *tx)
            .await?;
        let wallet = self.host.wallet_in(&mut tx, payer).await?;
        // Orders are retained and every review transition advances their revision.
        // A hold contributes one on creation and two after its audited release.
        // A historical review adds a revision so clients that cached the old
        // balance flag can accept the changed projection after deployment.
        let (review_required, purchase_revision): (bool, i64) = sqlx::query_as(
            "WITH orders AS (
                SELECT COALESCE(bool_or(review_required) FILTER (WHERE state='processing'), false)
                           AS processing_review,
                       COALESCE(sum(revision), 0)
                           + count(*) FILTER (WHERE review_required AND state<>'processing')
                           AS revision
                FROM coin_purchase_orders WHERE payer_account_id=$1
             ), hold AS (
                SELECT EXISTS(SELECT 1 FROM coin_purchase_holds WHERE account_id=$1) AS present
             )
             SELECT orders.processing_review OR hold.present,
                    (orders.revision + hold.present::integer + 2 * (
                        SELECT count(*) FROM coin_purchase_hold_releases WHERE account_id=$1
                    ))::bigint
             FROM orders, hold",
        )
        .bind(payer)
        .fetch_one(&mut *tx)
        .await?;
        let revision = wallet
            .revision
            .checked_add(purchase_revision)
            .ok_or(CoinError::Unavailable)?;
        let consistent = wallet.revision > 0
            && (0..=MAX_COINS).contains(&wallet.total)
            && (0..=wallet.total).contains(&wallet.available);
        if !consistent {
            return Err(CoinError::Unavailable);
        }
        let has_lots: bool =
            sqlx::query_scalar("SELECT to_regclass('wallet_purchase_lots') IS NOT NULL")
                .fetch_one(&mut *tx)
                .await?;
        let balance = CoinBalance {
            version: VERSION,
            revision,
            total_coins: wallet.total,
            available_coins: wallet.available,
            transferable_coins: if self.coin_maturity || has_lots {
                let pending: i64 = sqlx::query_scalar(
                    "SELECT COALESCE(sum(remaining),0)::bigint FROM wallet_purchase_lots
                     WHERE account_id=$1 AND remaining>0 AND matures_at>statement_timestamp()",
                )
                .bind(payer)
                .fetch_one(&mut *tx)
                .await?;
                wallet
                    .available
                    .checked_sub(pending)
                    .filter(|n| *n >= 0)
                    .ok_or(CoinError::Unavailable)?
            } else {
                wallet.available
            },
            review_required,
        };
        tx.commit().await?;
        Ok(balance)
    }

    async fn find(&self, payer: Uuid, request: Uuid) -> Result<Option<OrderRow>, CoinError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            order_columns!(),
            " FROM coin_purchase_orders WHERE payer_account_id=$1 AND request_id=$2"
        ))
        .bind(payer)
        .bind(request)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(order_row).transpose()
    }

    async fn find_order(&self, payer: Uuid, order: Uuid) -> Result<OrderRow, CoinError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            order_columns!(),
            " FROM coin_purchase_orders WHERE id=$1 AND payer_account_id=$2"
        ))
        .bind(order)
        .bind(payer)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(CoinError::NotFound)?;
        order_row(&row)
    }

    fn checkout_available(&self, row: &OrderRow) -> bool {
        row.environment == self.environment()
            && if stripe_environment(&row.environment) {
                !self.provider.sandbox()
                    && !self.settings.packages.is_empty()
                    && self.issuance_enabled().is_ok()
            } else {
                self.provider.sandbox()
            }
    }

    fn public_order(&self, mut row: OrderRow) -> CoinOrder {
        // A fresh Stripe checkout uses the quote's merchant. Once started, it
        // also needs a durable checkout request for that same merchant.
        let merchant_matches = self
            .provider
            .merchant()
            .is_none_or(|merchant| row.checkout_merchant.as_deref() == Some(merchant));
        if !self.checkout_available(&row) || !merchant_matches {
            row.order.checkout_url = None;
        }
        row.order
    }

    /// Status authorizes against the payer only, not current character ownership.
    pub async fn order(&self, payer: Uuid, request: Uuid) -> Result<CoinOrder, CoinError> {
        self.enabled()?;
        self.find(payer, request)
            .await?
            .map(|row| self.public_order(row))
            .ok_or(CoinError::NotFound)
    }

    /// Retry a payer's verified payment after restrictions or the wallet
    /// ceiling clear. The account, intent, order and wallet lock order matches
    /// webhook settlement and reversal.
    pub async fn reconcile(&self, payer: Uuid, request: Uuid) -> Result<CoinOrder, CoinError> {
        self.reconcile_with_session(payer, request, None).await
    }

    async fn has_retryable_settlement(
        connection: &mut PgConnection,
        order: &OrderRow,
        provider: &str,
    ) -> Result<bool, CoinError> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT FROM payment_events WHERE intent_id=$1 AND provider=$2 AND state='succeeded'
             ) AND NOT EXISTS (
                SELECT FROM coin_purchase_reversals WHERE order_id=$3
             ) AND NOT EXISTS (
                SELECT FROM stripe_pre_credit_refunds WHERE order_id=$3 AND outcome IS DISTINCT FROM 'refused'
             )",
        )
        .bind(order.intent)
        .bind(provider)
        .bind(order.order.order_id)
        .fetch_one(connection)
        .await?)
    }

    pub(crate) async fn reconcile_with_session(
        &self,
        payer: Uuid,
        request: Uuid,
        session: Option<&BrowserSession>,
    ) -> Result<CoinOrder, CoinError> {
        self.enabled()?;
        let found = self
            .find(payer, request)
            .await?
            .ok_or(CoinError::NotFound)?;
        if found.environment != self.settings.environment {
            return Err(CoinError::NotFound);
        }
        let mut tx = self.pool.begin().await?;
        if self.provider.merchant().is_some() {
            // Serialize payer reconciliation with the signed checkout inbox.
            sqlx::query(
                "SELECT order_id FROM stripe_checkout_requests WHERE order_id=$1 FOR UPDATE",
            )
            .bind(found.order.order_id)
            .execute(&mut *tx)
            .await?;
        }
        let provider = self.provider.name();
        let account = crate::storage::prepare_intent_account(&mut tx, found.intent, provider)
            .await
            .map_err(|error| match error {
                Error::NotFound => CoinError::Conflict,
                _ => CoinError::Unavailable,
            })?;
        if account != payer {
            return Err(CoinError::Conflict);
        }
        let intent = sqlx::query(
            "SELECT account_id,state,amount,currency FROM payment_intents
             WHERE id=$1 AND provider=$2 FOR UPDATE",
        )
        .bind(found.intent)
        .bind(provider)
        .fetch_one(&mut *tx)
        .await?;
        let order = Self::lock_order(&mut tx, found.intent)
            .await?
            .ok_or(CoinError::NotFound)?;
        let order = order_row(&order)?;
        if order.payer != payer
            || order.environment != self.environment()
            || order.order.request_id != request
            || intent.try_get::<Uuid, _>("account_id")? != payer
            || intent.try_get::<i64, _>("amount")? != order.order.price.minor_units
            || intent.try_get::<String, _>("currency")? != order.order.price.currency
        {
            return Err(CoinError::Conflict);
        }
        if order.order.state == OrderState::Paid {
            return Ok(order.order);
        }
        if order.order.state != OrderState::Processing
            || order.order.receipt_id.is_some()
            || intent.try_get::<String, _>("state")? != "succeeded"
        {
            return Err(CoinError::Conflict);
        }
        // A verified dispute win reopens the order even if the review bit was lost.
        let reopened = order.order.review_required
            || (self.provider.merchant().is_some()
                && sqlx::query_scalar(
                    "SELECT EXISTS (SELECT FROM stripe_dispute_reinstatements WHERE order_id=$1)",
                )
                .bind(order.order.order_id)
                .fetch_one(&mut *tx)
                .await?);
        if !reopened
            || !Self::has_retryable_settlement(&mut tx, &order, provider).await?
            || self.try_credit(&mut tx, &order).await?.is_some()
        {
            return Err(CoinError::Conflict);
        }
        let reconciled = Self::finish_order(&mut tx, &order, OrderState::Paid, false).await?;
        audit(
            &mut tx,
            Some(payer),
            "coin_purchase.payment_reconciled",
            &order.order.order_id.to_string(),
            request,
            json!({"state": order.order.state}),
            json!({"state": reconciled.state, "intent_id": order.intent, "receipt_id": reconciled.receipt_id}),
        )
        .await?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(CoinError::Unauthorized);
        }
        tx.commit().await?;
        Ok(reconciled)
    }

    /// Replays first (even after quote expiry), then ownership, then one
    /// transaction that rechecks eligibility and the quote and consumes it.
    /// Provider I/O happens after commit under the reserved intent ID.
    pub async fn create_order(
        &self,
        payer: Uuid,
        request: &CoinOrderRequest,
    ) -> Result<CoinOrder, CoinError> {
        self.create_order_with_session(payer, request, None).await
    }

    pub(crate) async fn create_order_with_session(
        &self,
        payer: Uuid,
        request: &CoinOrderRequest,
        session: Option<&BrowserSession>,
    ) -> Result<CoinOrder, CoinError> {
        self.enabled()?;
        if let Some(existing) = self.find(payer, request.request_id).await? {
            return self.replay(payer, existing, request, session).await;
        }
        self.checkout_configured()?;
        let row = match self.insert_order(payer, request, session).await? {
            Created::Inserted(row) => row,
            Created::Existing(row) => return self.replay(payer, row, request, session).await,
        };
        // The checkout page retries a failed binding; the order is durable already.
        if self.provider.sandbox() {
            let result = self.ensure_intent_with_session(&row, session).await;
            if matches!(result, Err(Error::SessionExpired)) {
                return Err(CoinError::Unauthorized);
            }
        }
        Ok(self.public_order(row))
    }

    async fn insert_order(
        &self,
        payer: Uuid,
        request: &CoinOrderRequest,
        session: Option<&BrowserSession>,
    ) -> Result<Created, CoinError> {
        let ownership = match request.character_id {
            Some(character) => self.owned(payer, character).await,
            None => Ok(()),
        };
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        if request.character_id.is_some() {
            // Match Character Authority's lock order before taking the account,
            // payer and wallet locks. Keep the fence through quote consumption.
            lock_character_issuance(&mut tx).await?;
            lock_character_purchase_account(&mut tx, payer).await?;
        }
        // Keep the host's account lock ahead of the payer lock. An eligibility
        // refusal applies only after checking for an order committed during the wait.
        let restriction = if ownership.is_ok() {
            self.restriction(&mut tx, payer).await
        } else {
            Ok(None)
        };
        // Share the payer lock with issuance; replays bypass allocation budgets.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 90105))")
            .bind(payer)
            .execute(&mut *tx)
            .await?;
        let prior = sqlx::query(concat!(
            "SELECT ",
            order_columns!(),
            " FROM coin_purchase_orders WHERE payer_account_id=$1 AND request_id=$2"
        ))
        .bind(payer)
        .bind(request.request_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(prior) = prior {
            tx.rollback().await?;
            return Ok(Created::Existing(order_row(&prior)?));
        }
        ownership?;
        if let Some(reason) = restriction? {
            tx.rollback().await?;
            self.refused(payer, request.request_id, "order", &reason, session)
                .await?;
            return Err(CoinError::Conflict);
        }
        // A reversal records its hold under the wallet row lock: share it, then
        // recheck, so a hold committed while this create waited is not missed.
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR SHARE")
            .bind(payer)
            .fetch_optional(&mut *tx)
            .await?;
        let held: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM coin_purchase_holds WHERE account_id=$1)",
        )
        .bind(payer)
        .fetch_one(&mut *tx)
        .await?;
        if held {
            tx.rollback().await?;
            self.refused(
                payer,
                request.request_id,
                "order",
                "coin_purchase_hold",
                session,
            )
            .await?;
            return Err(CoinError::Conflict);
        }
        self.issuance_enabled()?;
        let quote = sqlx::query("SELECT payer_account_id,character_id,package_id,coins,minor_units,currency,exponent,environment,maturity_policy IS NOT NULL AS has_policy,maturity_policy::text AS maturity_policy,
                maturity_policy->>'stripe_merchant' AS stripe_merchant,consumed_at IS NOT NULL AS consumed FROM coin_purchase_quotes WHERE id=$1 FOR UPDATE")
            .bind(request.quote_id).fetch_optional(&mut *tx).await?.ok_or(CoinError::Conflict)?;
        if quote.try_get::<bool, _>("consumed")? {
            tx.rollback().await?;
            // A concurrent identical create may have consumed it first.
            return match self.find(payer, request.request_id).await? {
                Some(existing) => Ok(Created::Existing(existing)),
                None => Err(CoinError::Conflict),
            };
        }
        let policy: Option<String> = quote.try_get("maturity_policy")?;
        if quote.try_get::<Uuid, _>("payer_account_id")? != payer
            || quote.try_get::<Option<Uuid>, _>("character_id")? != request.character_id
            || quote.try_get::<Uuid, _>("package_id")? != request.package_id
            || quote.try_get::<String, _>("environment")? != self.settings.environment
            || (!self.provider.sandbox()
                && quote.try_get::<i64, _>("minor_units")? < crate::stripe::MIN_PLN_MINOR_UNITS)
            || (self.coin_maturity && !quote.try_get::<bool, _>("has_policy")?)
            || (self.coin_maturity
                && quote
                    .try_get::<Option<String>, _>("stripe_merchant")?
                    .as_deref()
                    != self.provider.merchant())
            // A Stripe order needs the same valid policy the checkout requires.
            || self.provider.merchant().is_some_and(|merchant| {
                !policy
                    .as_deref()
                    .is_some_and(|policy| MaturityQuote::matches_stripe(policy, merchant))
            })
        {
            return Err(CoinError::Conflict);
        }
        if let Some(character) = request.character_id {
            ownership_result(self.host.ownership_in(&mut tx, payer, character).await)?;
        }
        let live: bool = sqlx::query_scalar(
            "SELECT expires_at>clock_timestamp() FROM coin_purchase_quotes WHERE id=$1",
        )
        .bind(request.quote_id)
        .fetch_one(&mut *tx)
        .await?;
        if !live {
            return Err(CoinError::Conflict);
        }
        if self.capacity_used(&mut tx, payer, false).await? >= MAX_OUTSTANDING_QUOTES {
            return Err(CoinError::Unavailable);
        }
        let id = oteryn_core::new_id();
        let state = OrderState::AwaitingPayment;
        let inserted = sqlx::query(concat!(
            "INSERT INTO coin_purchase_orders (id,payer_account_id,request_id,quote_id,package_id,character_id,coins,minor_units,currency,exponent,environment,payment_intent_id,state,checkout_url,code) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15) ON CONFLICT (payer_account_id,request_id) DO NOTHING RETURNING ",
            order_columns!()
        ))
        .bind(id).bind(payer).bind(request.request_id).bind(request.quote_id).bind(request.package_id)
        .bind(request.character_id).bind(quote.try_get::<i64, _>("coins")?)
        .bind(quote.try_get::<i64, _>("minor_units")?).bind(quote.try_get::<String, _>("currency")?)
        .bind(quote.try_get::<i16, _>("exponent")?).bind(&self.settings.environment)
        .bind(if self.provider.sandbox() { oteryn_core::new_id() } else { id })
        .bind(state.as_str()).bind(self.settings.checkout_url(id))
        .bind(state.code())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(inserted) = inserted else {
            tx.rollback().await?;
            return self
                .find(payer, request.request_id)
                .await?
                .map(Created::Existing)
                .ok_or(CoinError::Unavailable);
        };
        sqlx::query(
            "UPDATE coin_purchase_quotes SET consumed_at=clock_timestamp(), updated_at=now() WHERE id=$1",
        )
        .bind(request.quote_id)
        .execute(&mut *tx)
        .await?;
        let row = order_row(&inserted)?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(CoinError::Unauthorized);
        }
        tx.commit().await?;
        Ok(Created::Inserted(row))
    }

    async fn ensure_intent_with_session(
        &self,
        row: &OrderRow,
        session: Option<&BrowserSession>,
    ) -> Result<Intent, Error> {
        self.payments
            .ensure_intent_with_session(
                row.intent,
                row.payer,
                Amount {
                    minor_units: row.order.price.minor_units,
                    currency: row.order.price.currency.clone(),
                },
                session,
                async |id, amount| match &self.provider {
                    CoinProvider::Stripe(provider) => {
                        provider
                            .create_intent_with_session(id, amount, session)
                            .await
                    }
                    CoinProvider::Sandbox(provider) => provider.create_intent(id, amount).await,
                },
            )
            .await
    }

    /// Read the local checkout and validate eligibility before offering sandbox actions.
    pub(crate) async fn checkout_status(
        &self,
        payer: Uuid,
        order: Uuid,
    ) -> Result<CheckoutStatus, CoinError> {
        self.enabled()?;
        let mut row = self.find_order(payer, order).await?;
        if row.order.code == crate::refund_policy::QUEUED_CODE {
            let exhausted: bool = sqlx::query_scalar(concat!(
                "SELECT EXISTS (SELECT FROM coin_purchase_orders o WHERE o.id=$1 AND ",
                crate::refund_policy::refund_delivery_exhausted!("o"),
                ")"
            ))
            .bind(order)
            .fetch_one(&self.pool)
            .await?;
            if exhausted {
                crate::refund_policy::EXHAUSTED_CODE.clone_into(&mut row.order.code);
            }
        }
        let bound = self.checkout_binding(&row).await?;
        let payment_open = bound
            && row.order.state == OrderState::AwaitingPayment
            && crate::order_expiry::payment_admission_time(&self.pool, order)
                .await?
                .is_some();
        // A held or restricted payer can still read the status; only the
        // payment actions depend on current payment eligibility.
        let can_pay =
            payment_open && matches!(self.payment_eligibility(payer, order).await?, (None, _));
        let sandbox_actions = can_pay && self.sandbox_enabled();
        // A hosted checkout offers the retry only for a verified settlement
        // that a credit retry can still complete.
        let retry_credit = bound
            && row.order.state == OrderState::Processing
            && row.order.review_required
            && row.order.receipt_id.is_none()
            && (self.sandbox_enabled()
                || (self.coin_maturity
                    && Self::has_retryable_settlement(
                        &mut *self.pool.acquire().await?,
                        &row,
                        self.provider.name(),
                    )
                    .await?));
        Ok(CheckoutStatus {
            order: self.public_order(row),
            bound,
            sandbox_actions,
            can_pay,
            retry_credit,
        })
    }

    async fn checkout_binding(&self, row: &OrderRow) -> Result<bool, CoinError> {
        if row.environment != self.settings.environment
            || stripe_environment(&row.environment) == self.provider.sandbox()
        {
            return Ok(false);
        }
        // Unstarted orders may have no intent yet. An existing intent must
        // belong to the configured provider as well as the stored environment.
        let provider: Option<String> =
            sqlx::query_scalar("SELECT provider FROM payment_intents WHERE id=$1")
                .bind(row.intent)
                .fetch_optional(&self.pool)
                .await?;
        Ok(provider.is_none_or(|provider| provider == self.provider.name()))
    }

    pub(crate) fn environment(&self) -> &str {
        &self.settings.environment
    }

    pub(crate) fn issuance_available(&self) -> bool {
        self.issuance_enabled().is_ok()
    }

    pub(crate) fn sandbox_enabled(&self) -> bool {
        self.provider.sandbox()
    }

    pub(crate) async fn start_stripe_checkout(
        &self,
        payer: Uuid,
        order: Uuid,
        session: &BrowserSession,
    ) -> Result<CoinOrder, CoinError> {
        if self.sandbox_enabled() {
            return Err(CoinError::Forbidden);
        }
        Ok(self.checkout_row(payer, order, Some(session)).await?.order)
    }

    /// The hosted page can start checkout. A verified event settles payment.
    pub async fn checkout(&self, payer: Uuid, order: Uuid) -> Result<CoinOrder, CoinError> {
        Ok(self.public_order(self.checkout_row(payer, order, None).await?))
    }

    async fn checkout_row(
        &self,
        payer: Uuid,
        order: Uuid,
        session: Option<&BrowserSession>,
    ) -> Result<OrderRow, CoinError> {
        self.enabled()?;
        let mut row = self.find_order(payer, order).await?;
        if row.order.state == OrderState::AwaitingPayment {
            if !self.checkout_binding(&row).await? {
                return Err(CoinError::Unavailable);
            }
            self.issuance_enabled()?;
            self.payable(payer, order, "checkout", session).await?;
            if let Err(error) = self.ensure_intent_with_session(&row, session).await {
                if matches!(error, Error::IllegalTransition) {
                    self.require_payment_window(payer, order, "checkout", session)
                        .await?;
                }
                return Err(CoinError::from_payment_session(error));
            }
            if let CoinProvider::Stripe(provider) = &self.provider {
                row = self.find_order(payer, order).await?;
                if row.order.state == OrderState::AwaitingPayment {
                    row.order.checkout_url = Some(
                        provider
                            .checkout_url(order)
                            .await
                            .map_err(|_| CoinError::Unavailable)?,
                    );
                }
            }
        }
        Ok(row)
    }

    /// Sandbox decision by the payer: signs a `TestProvider` event and applies it
    /// through the verified webhook path, which alone transitions and credits.
    pub async fn sandbox_complete(
        &self,
        payer: Uuid,
        order: Uuid,
        paid: bool,
    ) -> Result<CoinOrder, CoinError> {
        self.sandbox_complete_with_session(payer, order, paid, None)
            .await
    }

    pub(crate) async fn sandbox_complete_with_session(
        &self,
        payer: Uuid,
        order: Uuid,
        paid: bool,
        session: Option<&BrowserSession>,
    ) -> Result<CoinOrder, CoinError> {
        self.enabled()?;
        let row = self.find_order(payer, order).await?;
        if !self.sandbox_enabled() || !self.checkout_binding(&row).await? {
            return Err(CoinError::Forbidden);
        }
        if row.order.state != OrderState::AwaitingPayment {
            return Ok(row.order);
        }
        let has_policy = self
            .payable(payer, order, "sandbox_payment", session)
            .await?;
        let intent = self
            .ensure_intent_with_session(&row, session)
            .await
            .map_err(CoinError::from_payment_session)?;
        let event = PaymentEvent {
            event_id: format!(
                "coin-checkout:{}:{}",
                intent.id,
                if paid { "paid" } else { "failed" }
            ),
            intent_id: intent.id,
            provider_reference: intent.provider_reference,
            amount: intent.amount,
            state: if paid {
                IntentState::Succeeded
            } else {
                IntentState::Failed
            },
        };
        let body = serde_json::to_vec(&event).map_err(|_| CoinError::Unavailable)?;
        let signature = self
            .provider
            .sign(&body)
            .map_err(|_| CoinError::Unavailable)?;
        let outcome = self
            .webhook_with_sandbox_decision(
                &body,
                &signature,
                Some(SandboxDecision {
                    record_capture: paid && has_policy,
                }),
                session,
            )
            .await;
        let row = self.find_order(payer, order).await?;
        if matches!(outcome, Err(Error::SessionExpired)) {
            return Err(CoinError::Unauthorized);
        }
        if let Err(error) = outcome
            && row.order.state == OrderState::AwaitingPayment
        {
            if matches!(error, Error::IllegalTransition) {
                self.require_payment_window(payer, order, "sandbox_payment", session)
                    .await?;
            }
            return Err(CoinError::Unavailable);
        }
        Ok(row.order)
    }

    pub(crate) async fn reconcile_checkout(
        &self,
        payer: Uuid,
        order: Uuid,
        session: &BrowserSession,
    ) -> Result<(), CoinError> {
        self.enabled()?;
        let row = self.find_order(payer, order).await?;
        self.reconcile_with_session(payer, row.order.request_id, Some(session))
            .await?;
        Ok(())
    }

    /// Verified provider events only. In one transaction: lock intent and order,
    /// record the event once, transition both; `paid` writes the receipt and the
    /// single coin credit keyed by the intent ID, `refunded` and
    /// `chargeback` reverse that credit once. A refused delivery whose payload
    /// differs from its event ID's record or from the order's binding is audited.
    pub async fn webhook(&self, body: &[u8], signature: &[u8]) -> Result<WebhookOutcome, Error> {
        self.webhook_with_sandbox_decision(body, signature, None, None)
            .await
    }

    async fn webhook_with_sandbox_decision(
        &self,
        body: &[u8],
        signature: &[u8],
        sandbox_decision: Option<SandboxDecision>,
        session: Option<&BrowserSession>,
    ) -> Result<WebhookOutcome, Error> {
        let event = self.verified(body, signature)?;
        let mut tx = self.pool.begin().await?;
        let outcome = self.apply_in(&mut tx, &event, sandbox_decision).await;
        if matches!(outcome, Ok(_) | Err(Error::InvalidInput)) {
            if let Some(session) = session
                && !session.live_in(&mut tx).await?
            {
                return Err(Error::SessionExpired);
            }
            tx.commit().await?;
        }
        outcome
    }

    /// `webhook` inside the caller's transaction, which the caller commits.
    /// The event's effect is applied under a savepoint: on a definite refusal
    /// (`InvalidInput`, `IllegalTransition`, `NotFound`) it is rolled back and
    /// the transaction stays usable, an `InvalidInput` refusal with its audit
    /// row written in it. On any other error the caller must roll back.
    pub async fn webhook_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        body: &[u8],
        signature: &[u8],
    ) -> Result<WebhookOutcome, Error> {
        let event = self.verified(body, signature)?;
        self.apply_in(tx, &event, None).await
    }

    fn verified(&self, body: &[u8], signature: &[u8]) -> Result<CoinEvent, Error> {
        if !self.settings.enabled {
            return Err(Error::Disabled);
        }
        if body.len() > 65536 {
            return Err(Error::InvalidInput);
        }
        self.provider.verify_webhook_signature(body, signature)?;
        CoinEvent::decode(body).ok_or(Error::InvalidInput)
    }

    pub(super) async fn apply_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        event: &CoinEvent,
        sandbox_decision: Option<SandboxDecision>,
    ) -> Result<WebhookOutcome, Error> {
        sqlx::query("SAVEPOINT coin_purchase_event")
            .execute(&mut **tx)
            .await?;
        let outcome = self.apply(tx, event, sandbox_decision).await;
        let end = if outcome.is_ok() {
            "RELEASE SAVEPOINT coin_purchase_event"
        } else {
            "ROLLBACK TO SAVEPOINT coin_purchase_event"
        };
        sqlx::query(end).execute(&mut **tx).await?;
        if let Err(Error::InvalidInput) = outcome {
            self.refused_event(tx, event).await?;
        }
        outcome
    }

    /// Retains a refused event for audit after its effect rolled back.
    async fn refused_event(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        event: &CoinEvent,
    ) -> Result<(), Error> {
        let recorded: Option<(Uuid, String)> = sqlx::query_as(
            "SELECT intent_id,state FROM payment_events WHERE provider=$1 AND provider_event_id=$2",
        )
        .bind(self.provider.name())
        .bind(&event.event_id)
        .fetch_optional(&mut **tx)
        .await?;
        let action = if recorded.is_some() {
            "coin_purchase.event_replay_refused"
        } else {
            "coin_purchase.event_refused"
        };
        let before = recorded.map_or(
            Value::Null,
            |(intent, state)| json!({"intent_id": intent, "state": state}),
        );
        audit(
            tx,
            None,
            action,
            &event.event_id,
            event.intent_id,
            before,
            json!({
                "event_id": event.event_id,
                "intent_id": event.intent_id,
                "provider_reference": event.provider_reference,
                "minor_units": event.amount.minor_units,
                "currency": event.amount.currency,
                "state": event.state.as_str(),
            }),
        )
        .await?;
        Ok(())
    }

    async fn lock_order(tx: &mut PgConnection, intent: Uuid) -> Result<Option<PgRow>, sqlx::Error> {
        sqlx::query(concat!(
            "SELECT ",
            order_columns!(),
            " FROM coin_purchase_orders WHERE payment_intent_id=$1 FOR UPDATE"
        ))
        .bind(intent)
        .fetch_optional(tx)
        .await
    }

    async fn apply(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        event: &CoinEvent,
        sandbox_decision: Option<SandboxDecision>,
    ) -> Result<WebhookOutcome, Error> {
        let provider = self.provider.name();
        let prepared_account =
            crate::storage::prepare_intent_account(tx, event.intent_id, provider).await?;
        let intent = sqlx::query("SELECT account_id,amount,currency,state,provider_reference FROM payment_intents WHERE id=$1 AND provider=$2 FOR UPDATE")
            .bind(event.intent_id).bind(provider).fetch_optional(&mut **tx).await?.ok_or(Error::NotFound)?;
        if intent.try_get::<Uuid, _>("account_id")? != prepared_account {
            return Err(Error::InvalidInput);
        }
        let order = Self::lock_order(tx, event.intent_id)
            .await?
            .ok_or(Error::NotFound)?;
        let order = order_row(&order).map_err(|_| Error::InvalidInput)?;
        let inserted = sqlx::query("INSERT INTO payment_events (id, provider, provider_event_id, intent_id, state) VALUES ($1,$2,$3,$4,$5) ON CONFLICT (provider,provider_event_id) DO NOTHING")
            .bind(oteryn_core::new_id()).bind(provider).bind(&event.event_id).bind(event.intent_id).bind(event.state.as_str())
            .execute(&mut **tx).await?.rows_affected();
        // Every delivery, a replay included, must match the bound intent and order
        // exactly; a replayed event ID with any other payload is refused, changes
        // nothing and is audited by the caller.
        let amount: i64 = intent.try_get("amount")?;
        let currency: String = intent.try_get("currency")?;
        if order.environment != self.environment()
            || amount != event.amount.minor_units
            || currency != event.amount.currency
            || intent.try_get::<String, _>("provider_reference")? != event.provider_reference
            || intent.try_get::<Uuid, _>("account_id")? != order.payer
            || order.order.price.minor_units != amount
            || order.order.price.currency != currency
        {
            return Err(Error::InvalidInput);
        }
        if inserted == 0 {
            let same: bool = sqlx::query_scalar("SELECT intent_id=$3 AND state=$4 FROM payment_events WHERE provider=$1 AND provider_event_id=$2")
                .bind(provider).bind(&event.event_id).bind(event.intent_id).bind(event.state.as_str())
                .fetch_one(&mut **tx).await?;
            if !same {
                return Err(Error::InvalidInput);
            }
        }
        let current: String = intent.try_get("state")?;
        if self.provider.merchant().is_some()
            && event.state == EventState::Succeeded
            && current == "succeeded"
            && order.order.state == OrderState::Processing
            && order.order.review_required
            && order.order.receipt_id.is_none()
            && self.resume_missing_capture(tx, &order, event).await?
        {
            return Ok(WebhookOutcome::Applied);
        }
        if inserted == 0 {
            return Ok(WebhookOutcome::Replay);
        }
        if (order.sandbox_expired && event.state != EventState::Pending)
            || order.order.code == crate::order_expiry::CANCELLED_CODE
        {
            // The sandbox checkout was retired while unpaid. Keep the verified
            // event and its disposition even if settlement was already in flight.
            audit(
                tx,
                None,
                "coin_purchase.expired_event_fenced",
                &order.order.order_id.to_string(),
                event.intent_id,
                Value::Null,
                json!({"event_id": event.event_id, "state": event.state.as_str()}),
            )
            .await?;
            return Ok(WebhookOutcome::Applied);
        }
        // The order lock serializes every reversal of this order.
        let reversal: Option<(String, String)> =
            sqlx::query_as("SELECT kind,outcome FROM coin_purchase_reversals WHERE order_id=$1")
                .bind(order.order.order_id)
                .fetch_optional(&mut **tx)
                .await?;
        match event.state {
            EventState::Succeeded | EventState::Failed if reversal.is_some() => {
                // Fenced: a reversal (even one that arrived first) wins; the late
                // settlement is retained and changes nothing.
                audit(
                    tx,
                    None,
                    "coin_purchase.settlement_fenced",
                    &order.order.order_id.to_string(),
                    event.intent_id,
                    Value::Null,
                    json!({"event_id": event.event_id, "state": event.state.as_str()}),
                )
                .await?;
            }
            EventState::Succeeded | EventState::Failed => {
                // A payer decision is admitted only inside the payment window,
                // sampled under the order lock.
                let captured_at = if let Some(decision) = sandbox_decision {
                    let admitted_at = crate::order_expiry::payment_admission_time(
                        &mut **tx,
                        order.order.order_id,
                    )
                    .await?
                    .ok_or(Error::IllegalTransition)?;
                    decision.record_capture.then_some(admitted_at)
                } else {
                    None
                };
                if let Some(captured_at) = captured_at {
                    sqlx::query(
                        "UPDATE coin_purchase_orders SET sandbox_captured_at=$2
                                 WHERE id=$1 AND sandbox_captured_at IS NULL",
                    )
                    .bind(order.order.order_id)
                    .bind(captured_at)
                    .execute(&mut **tx)
                    .await?;
                }
                self.settle(tx, event, &order, &current).await?;
            }
            EventState::Refunded | EventState::Chargeback => {
                self.reverse(tx, event, &order, &current, reversal).await?;
            }
            EventState::Pending => return Err(Error::IllegalTransition),
        }
        Ok(WebhookOutcome::Applied)
    }

    /// Recheck a payment held for missing capture evidence once that evidence
    /// is available. The binding and wallet checks also apply on recovery.
    async fn resume_missing_capture(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        order: &OrderRow,
        event: &CoinEvent,
    ) -> Result<bool, Error> {
        let ready: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM stripe_capture_evidence WHERE order_id=$1)
                AND EXISTS (
                    SELECT FROM audit_log WHERE request_id=$2 AND action='coin_purchase.payment_held'
                      AND after->>'reason'='purchase_capture_or_policy_missing'
                      AND after->>'order_id'=$1::text
                )",
        )
        .bind(order.order.order_id)
        .bind(order.intent)
        .fetch_one(&mut **tx)
        .await?;
        if !ready
            || !Self::has_retryable_settlement(tx, order, self.provider.name())
                .await
                .map_err(host_error)?
            || self
                .try_credit(tx, order)
                .await
                .map_err(host_error)?
                .is_some()
        {
            return Ok(false);
        }
        let paid = Self::finish_order(tx, order, OrderState::Paid, false)
            .await
            .map_err(host_error)?;
        audit(
            tx,
            None,
            "coin_purchase.payment_reconciled",
            &order.order.order_id.to_string(),
            order.intent,
            json!({"state": order.order.state}),
            json!({"state": paid.state, "receipt_id": paid.receipt_id, "event_id": event.event_id}),
        )
        .await?;
        Ok(true)
    }

    /// `paid` or `failed`. A payer no longer eligible (restricted, closed,
    /// unverified, held) when the payment arrives gets no coins: the order is
    /// held for manual handling.
    async fn settle(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        event: &CoinEvent,
        order: &OrderRow,
        current: &str,
    ) -> Result<(), Error> {
        let (state, mut next) = match event.state {
            EventState::Succeeded => (IntentState::Succeeded, OrderState::Paid),
            EventState::Failed => (IntentState::Failed, OrderState::Failed),
            _ => return Err(Error::IllegalTransition),
        };
        IntentState::parse(current)?.transition(state)?;
        let mut review = false;
        if next == OrderState::Paid
            && let Some(reason) = self.try_credit(tx, order).await.map_err(host_error)?
        {
            next = OrderState::Processing;
            review = true;
            audit(
                tx,
                None,
                "coin_purchase.payment_held",
                &order.payer.to_string(),
                event.intent_id,
                Value::Null,
                json!({"order_id": order.order.order_id, "reason": reason}),
            )
            .await?;
        }
        if !order.order.state.may_become(next) {
            return Err(Error::IllegalTransition);
        }
        sqlx::query("UPDATE payment_intents SET state=$2, updated_at=now() WHERE id=$1")
            .bind(event.intent_id)
            .bind(event.state.as_str())
            .execute(&mut **tx)
            .await?;
        Self::finish_order(tx, order, next, review || order.order.review_required)
            .await
            .map_err(host_error)?;
        Ok(())
    }

    /// A reversal records its purchase hold under this wallet lock. Read the
    /// restrictions after the wait so they include any hold that just committed.
    async fn try_credit(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        order: &OrderRow,
    ) -> Result<Option<String>, CoinError> {
        if self.provider.sandbox() && crate::storage::approved_refund_in(tx, order.intent).await? {
            return Ok(Some("purchase_refund_approved".to_owned()));
        }
        sqlx::query("INSERT INTO wallet_accounts (account_id) VALUES ($1) ON CONFLICT DO NOTHING")
            .bind(order.payer)
            .execute(&mut **tx)
            .await?;
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
            .bind(order.payer)
            .fetch_one(&mut **tx)
            .await?;
        if let Some(reason) = self.restriction(tx, order.payer).await? {
            return Ok(Some(reason));
        }
        let (policy, purchased_at, capture_id): (Option<String>, Option<OffsetDateTime>, String) =
            sqlx::query_as(
                "SELECT q.maturity_policy::text,COALESCE(o.sandbox_captured_at,s.captured_at),i.provider_reference
                 FROM coin_purchase_orders o JOIN coin_purchase_quotes q ON q.id=o.quote_id
                 JOIN payment_intents i ON i.id=o.payment_intent_id
                 LEFT JOIN stripe_checkouts s ON s.order_id=o.id WHERE o.id=$1",
            )
            .bind(order.order.order_id)
            .fetch_one(&mut **tx)
            .await?;
        let stripe_merchant = self.provider.merchant();
        if policy.is_none() && !self.coin_maturity && stripe_merchant.is_none() {
            return self.credit_coins(tx, order, order.order.coins).await;
        }
        let Some(policy) = policy else {
            return Ok(Some("purchase_capture_or_policy_missing".to_owned()));
        };
        let policy: MaturityQuote =
            serde_json::from_str(&policy).map_err(|_| CoinError::Unavailable)?;
        let mut coins = order.order.coins;
        let (capture_id, purchased_at, method) = if let Some(merchant) = stripe_merchant {
            if !self.coin_maturity || policy.stripe_merchant.as_deref() != Some(merchant) {
                return Ok(Some("purchase_capture_or_policy_missing".to_owned()));
            }
            let evidence: Option<(String, OffsetDateTime, String, String, String, String)> =
                sqlx::query_as(
                    "SELECT c.capture_id,c.captured_at,c.method,c.market,c.authentication,c.payment_intent
                 FROM stripe_capture_evidence c JOIN stripe_checkouts s USING(order_id)
                 WHERE c.order_id=$1 AND c.environment=$2 AND c.merchant=$3
                   AND c.minor_units=$4 AND c.currency=$5 AND s.payment_intent=c.payment_intent",
                )
                .bind(order.order.order_id)
                .bind(&order.environment)
                .bind(merchant)
                .bind(order.order.price.minor_units)
                .bind(&order.order.price.currency)
                .fetch_optional(&mut **tx)
                .await?;
            let Some((id, timestamp, method, market, authentication, payment_intent)) = evidence
            else {
                return Ok(Some("purchase_capture_or_policy_missing".to_owned()));
            };
            if method == "unknown" || market == "unknown" {
                return Ok(Some("purchase_capture_method_unverified".to_owned()));
            }
            crate::stripe::lock_financial_evidence(tx, &payment_intent).await?;
            let disputed: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT FROM (
                        SELECT DISTINCT ON(dispute_id) dispute_id,status,capture_id
                        FROM stripe_dispute_revisions WHERE order_id=$1
                        ORDER BY dispute_id,provider_time DESC,
                                 (status IN ('won','lost','withdrawn','prevented')) DESC,event_id
                    ) latest
                    WHERE status IN ('open','inquiry') OR capture_id<>$2
                       OR (status='lost' AND NOT EXISTS (
                           SELECT FROM coin_capture_reversals r
                           WHERE r.order_id=$1 AND r.phase='lost' AND r.dispute_id=latest.dispute_id
                       ))
                 ) OR EXISTS (
                    SELECT FROM stripe_verified_events e JOIN stripe_checkouts s ON s.order_id=$1
                    WHERE e.environment=$3 AND e.merchant=$4 AND e.outcome IN ('pending','review','rejected','illegal_transition')
                      AND e.effect->>'payment_intent'=s.payment_intent
                      AND e.effect->'amount'->>'currency'=$5
                      AND (e.effect->'amount'->>'minor_units')::bigint > 0
                      AND ((e.effect->'action'->'Refund'->>'capture'=$2
                            AND (e.effect->'amount'->>'minor_units')::bigint <= $6
                            AND (e.effect->'action'->'Refund'->>'charge_amount')::bigint=$6)
                        OR (e.effect->'action'->'Dispute'->>'capture'=$2
                            AND (e.effect->'action'->'Dispute'->>'status'='lost'
                              OR (e.effect->'action'->'Dispute'->>'status' IN ('open','inquiry')
                                AND NOT EXISTS (
                                   SELECT FROM stripe_dispute_revisions d
                                   WHERE d.environment=e.environment AND d.merchant=e.merchant
                                     AND d.event_id=e.event_id
                                )))))
                 )",
            )
            .bind(order.order.order_id)
            .bind(&id)
            .bind(&order.environment)
            .bind(merchant)
            .bind(&order.order.price.currency)
            .bind(order.order.price.minor_units)
            .fetch_one(&mut **tx)
            .await?;
            if disputed {
                return Ok(Some("purchase_capture_disputed".to_owned()));
            }
            coins -= super::withheld_capture_coins(
                tx,
                order.order.order_id,
                order.order.price.minor_units,
                coins,
            )
            .await
            .map_err(|_| CoinError::Unavailable)?;
            if coins == 0 {
                return Ok(Some("purchase_capture_reversed".to_owned()));
            }
            (
                id,
                timestamp,
                format!(
                    "stripe:{method}:{}:{authentication}",
                    market.to_ascii_lowercase()
                ),
            )
        } else {
            let Some(timestamp) = purchased_at else {
                return Ok(Some("purchase_capture_or_policy_missing".to_owned()));
            };
            let method = if !stripe_environment(&order.environment) {
                SANDBOX_METHOD
            } else {
                STRIPE_METHOD
            };
            (capture_id, timestamp, method.to_owned())
        };
        let capture = PurchaseCapture {
            purchase_id: order.order.order_id,
            provider: self.provider.name(),
            capture_id: &capture_id,
            method_code: &method,
            purchased_at,
            sandbox: order.environment != "stripe:production",
        };
        let lot =
            match PurchaseLot::decide_in(tx, order.payer, capture, policy.policy(&method)).await {
                Ok(lot) => lot,
                Err(oteryn_wallet::Error::Refused(Refusal::PurchaseEvidenceRequired)) => {
                    return Ok(Some("purchase_capture_or_policy_invalid".to_owned()));
                }
                Err(_) => return Err(CoinError::Unavailable),
            };
        if let Some(reason) = self.credit_coins(tx, order, coins).await? {
            return Ok(Some(reason));
        }
        lot.record_in(tx, order.intent)
            .await
            .map_err(|_| CoinError::Unavailable)?;
        Ok(None)
    }

    async fn credit_coins(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        order: &OrderRow,
        coins: i64,
    ) -> Result<Option<String>, CoinError> {
        match self
            .host
            .credit_in(tx, order.intent, order.payer, coins)
            .await
        {
            Ok(()) => Ok(None),
            Err(CoinError::Conflict) => Ok(Some("balance_ceiling".to_owned())),
            Err(error) => Err(error),
        }
    }

    async fn finish_order(
        tx: &mut PgConnection,
        order: &OrderRow,
        next: OrderState,
        review: bool,
    ) -> Result<CoinOrder, CoinError> {
        let receipt = if next == OrderState::Paid {
            let receipt = oteryn_core::new_id();
            sqlx::query(crate::storage::issue_receipt(&mut *tx).await?)
                .bind(receipt)
                .bind(order.intent)
                .bind(order.payer)
                .bind(order.order.price.minor_units)
                .bind(&order.order.price.currency)
                .execute(&mut *tx)
                .await?;
            Some(receipt)
        } else {
            None
        };
        let code = if review { REVIEW_CODE } else { next.code() };
        let row = sqlx::query(concat!(
            "UPDATE coin_purchase_orders SET state=$2, revision=revision+1, checkout_url=NULL,
                receipt_id=$3, code=$4, review_required=$5, updated_at=now() WHERE id=$1 RETURNING ",
            order_columns!()
        ))
        .bind(order.order.order_id)
        .bind(next.as_str())
        .bind(receipt)
        .bind(code)
        .bind(review)
        .fetch_one(tx)
        .await?;
        Ok(order_row(&row)?.order)
    }

    /// `refunded` or `chargeback`: reverse the credited coins once.
    ///
    /// - Credited order: unwind cancellable holds, debit available coins up to
    ///   the original credit and hold the payer for any shortfall. A chargeback
    ///   after a refund advances the state without a new money effect.
    /// - Not yet credited: a full Stripe refund closes a held capture when
    ///   there is no local refund booking. Other reversals stay in review.
    ///   The reversal record fences later settlement in both cases.
    async fn reverse(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        event: &CoinEvent,
        order: &OrderRow,
        current: &str,
        reversal: Option<(String, String)>,
    ) -> Result<(), Error> {
        let (kind, target) = match event.state {
            EventState::Refunded => ("refund", OrderState::Refunded),
            EventState::Chargeback => ("chargeback", OrderState::Chargeback),
            _ => return Err(Error::IllegalTransition),
        };
        let key = oteryn_core::new_id();
        if order.order.receipt_id.is_none() {
            // Failed is terminal: nothing was paid, so nothing can be reversed.
            if order.order.state == OrderState::Failed {
                return Err(Error::IllegalTransition);
            }
            // A fresh event can only advance an existing fence from refund to chargeback.
            // Older fences may predate the corresponding payment intent state update.
            if let Some((first_kind, _)) = &reversal
                && (first_kind != "refund"
                    || event.state != EventState::Chargeback
                    || current == "chargeback")
            {
                return Err(Error::IllegalTransition);
            }
            let closes_held_capture = reversal.is_none()
                && event.state == EventState::Refunded
                && self.provider.merchant().is_some()
                && current == "succeeded"
                && order.order.state == OrderState::Processing
                && order.order.review_required
                && !sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT FROM stripe_pre_credit_refunds
                     WHERE order_id=$1 AND outcome IS DISTINCT FROM 'refused')",
                )
                .bind(order.order.order_id)
                .fetch_one(&mut **tx)
                .await?;
            let advanced = sqlx::query("UPDATE payment_intents SET state=$2, updated_at=now() WHERE id=$1 AND state NOT IN ($2,'chargeback')")
                .bind(event.intent_id).bind(event.state.as_str())
                .execute(&mut **tx).await?.rows_affected() > 0;
            if advanced
                && reversal.is_some()
                && event.state == EventState::Chargeback
                && order.order.state == OrderState::Refunded
            {
                // A chargeback also closes a held capture that a refund already closed.
                sqlx::query(
                    "UPDATE coin_purchase_orders SET state='chargeback', revision=revision+1,
                        code='COIN_ORDER_CHARGEBACK_BEFORE_CREDIT', updated_at=now()
                     WHERE id=$1 AND state='refunded'",
                )
                .bind(order.order.order_id)
                .execute(&mut **tx)
                .await?;
            }
            if reversal.is_none() {
                self.record_reversal(tx, key, event, order, kind, ("fenced", 0))
                    .await?;
                let (state, code) = if closes_held_capture {
                    (OrderState::Refunded, "COIN_ORDER_REFUNDED_BEFORE_CREDIT")
                } else {
                    (OrderState::Processing, REVERSAL_REVIEW_CODE)
                };
                sqlx::query(
                    "UPDATE coin_purchase_orders SET state=$2, revision=revision+1,
                        checkout_url=NULL, code=$3, review_required=$4, updated_at=now() WHERE id=$1",
                )
                .bind(order.order.order_id)
                .bind(state.as_str())
                .bind(code)
                .bind(!closes_held_capture)
                .execute(&mut **tx)
                .await?;
            }
            return Ok(());
        }
        // Intent: succeeded -> refunded | chargeback, refunded -> chargeback.
        let legal = matches!(
            (current, event.state),
            ("succeeded", EventState::Refunded | EventState::Chargeback)
                | ("refunded", EventState::Chargeback)
        );
        if !legal || !order.order.state.may_become(target) {
            return Err(Error::IllegalTransition);
        }
        sqlx::query("UPDATE payment_intents SET state=$2, updated_at=now() WHERE id=$1")
            .bind(event.intent_id)
            .bind(event.state.as_str())
            .execute(&mut **tx)
            .await?;
        let mut remaining = order.clone();
        if reversal.is_none() {
            remaining.order.coins -=
                crate::refund_policy::returned_coins_in(tx, order.order.order_id).await?;
        }
        let order = &remaining;
        let outcome = match reversal {
            // Refund then chargeback: the credit was reversed (or held) once.
            Some((_, outcome)) => outcome,
            None => {
                // The wallet account lock serializes this debit, and the debt
                // it may record, with every credit that would settle the debt.
                sqlx::query(
                    "SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE",
                )
                .bind(order.payer)
                .fetch_optional(&mut **tx)
                .await?;
                oteryn_wallet::unwind_purchase_reservations_in(
                    tx,
                    order.payer,
                    order.order.order_id,
                )
                .await
                .map_err(|_| Error::Unavailable)?;
                let ledger_credit: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT FROM wallet_entries WHERE operation_id=$1 AND account_id=$2)",
                )
                .bind(order.intent)
                .bind(order.payer)
                .fetch_one(&mut **tx)
                .await?;
                let available = if ledger_credit {
                    // The reversal can recover from a restricted payer.
                    oteryn_wallet::read_snapshot_in(tx, order.payer)
                        .await
                        .map_err(|_| Error::Unavailable)?
                        .0
                        .available
                } else {
                    // Hosts that store their own balance provide its snapshot.
                    self.host
                        .wallet_in(tx, order.payer)
                        .await
                        .map_err(host_error)?
                        .available
                };
                let debited = available.min(order.order.coins);
                let outcome = if debited == order.order.coins {
                    "debited"
                } else {
                    "held"
                };
                // Bind the adjustment key to its exact source purchase before
                // allocating lots. A refused debit rolls back this row too.
                self.record_reversal(tx, key, event, order, kind, (outcome, debited))
                    .await?;
                if debited > 0
                    && self
                        .host
                        .reverse_in(tx, key, order.payer, debited)
                        .await
                        .map_err(host_error)?
                        != Debit::Debited
                {
                    return Err(Error::Unavailable);
                }
                if outcome == "held" {
                    sqlx::query("INSERT INTO coin_purchase_holds (account_id,order_id,reason) VALUES ($1,$2,'reversal_insufficient_balance') ON CONFLICT (account_id) DO NOTHING")
                        .bind(order.payer).bind(order.order.order_id)
                        .execute(&mut **tx).await?;
                }
                outcome.to_owned()
            }
        };
        let review = outcome != "debited";
        let code = if review {
            REVERSAL_REVIEW_CODE
        } else {
            target.code()
        };
        sqlx::query("UPDATE coin_purchase_orders SET state=$2, revision=revision+1, code=$3, review_required=review_required OR $4, updated_at=now() WHERE id=$1")
            .bind(order.order.order_id).bind(target.as_str()).bind(code).bind(review)
            .execute(&mut **tx).await?;
        Ok(())
    }

    /// The immutable reversal row (its id is the wallet debit key) and its
    /// audit entry, in the reversal's transaction.
    async fn record_reversal(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        key: Uuid,
        event: &CoinEvent,
        order: &OrderRow,
        kind: &str,
        (outcome, debited): (&str, i64),
    ) -> Result<(), Error> {
        sqlx::query("INSERT INTO coin_purchase_reversals (id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)")
            .bind(key).bind(order.order.order_id).bind(order.payer).bind(kind)
            .bind(self.provider.name()).bind(&event.event_id).bind(order.order.coins)
            .bind(debited).bind(outcome)
            .execute(&mut **tx).await?;
        audit(
            tx,
            None,
            "coin_purchase.reversal_recorded",
            &order.order.order_id.to_string(),
            key,
            json!({"state": order.order.state.as_str()}),
            json!({
                "kind": kind,
                "outcome": outcome,
                "coins": order.order.coins,
                "debited": debited,
                "event_id": event.event_id,
                "payer_account_id": order.payer,
            }),
        )
        .await?;
        Ok(())
    }
}

/// One account's current coin purchase hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurchaseHold {
    pub hold_id: Uuid,
    pub order_id: Uuid,
    pub reason: String,
    /// Outstanding payer debt linked to the held order after repayments.
    pub debt_coins: i64,
}

/// Coins the account still owes on held reversals (`coins - debited` less
/// what later credits have repaid), 0 when none. Every wallet credit pays this
/// first, and outgoing transfers and market listings are refused while it is
/// positive (owner decision 2026-11-14).
pub async fn outstanding_debt(
    connection: &mut PgConnection,
    account: Uuid,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COALESCE(SUM(owed),0)::bigint FROM coin_outstanding_debts WHERE account_id=$1 AND owed>0",
    )
    .bind(account)
    .fetch_one(connection)
    .await
}

/// The account's coin purchase hold, if any.
pub async fn purchase_hold(
    connection: &mut PgConnection,
    account: Uuid,
) -> Result<Option<PurchaseHold>, sqlx::Error> {
    let row: Option<(Uuid, Uuid, String, i64)> = sqlx::query_as(
        "SELECT h.hold_id,h.order_id,h.reason,(SELECT COALESCE(sum(d.owed),0)::bigint FROM coin_outstanding_debts d
             LEFT JOIN coin_capture_reversals r ON r.id=d.reversal_id AND r.payer=d.account_id
             WHERE d.account_id=h.account_id AND d.owed>0 AND COALESCE(d.order_id,r.order_id)=h.order_id) \
         FROM coin_purchase_holds h WHERE h.account_id=$1",
    )
    .bind(account)
    .fetch_optional(connection)
    .await?;
    Ok(
        row.map(|(hold_id, order_id, reason, debt_coins)| PurchaseHold {
            hold_id,
            order_id,
            reason,
            debt_coins,
        }),
    )
}

/// Staff release of the account's coin purchase hold, in the caller's
/// transaction (which also writes the audit record). The hold row moves to
/// `coin_purchase_hold_releases` with the debt owed at that moment; the held
/// reversal stays as the debt, settled only by later credits, never cleared or
/// zeroed here.
/// `None` means there was no hold to release.
pub async fn release_purchase_hold_in(
    connection: &mut PgConnection,
    account: Uuid,
    staff: Uuid,
    hold: Uuid,
    reason: &str,
) -> Result<Option<PurchaseHold>, sqlx::Error> {
    // Wallet credits and capture reversals use this lock before changing the
    // debt. Read the snapshot in a new statement after acquiring it.
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *connection)
        .await?;
    let row: Option<(Uuid, Uuid, String, i64)> = sqlx::query_as(
        "WITH released AS (DELETE FROM coin_purchase_holds WHERE account_id=$1 AND hold_id=$5 RETURNING account_id,order_id,reason,created_at,hold_id) \
         INSERT INTO coin_purchase_hold_releases (id,account_id,order_id,reason,held_at,released_by,release_reason,debt_coins,hold_id) \
         SELECT $2,h.account_id,h.order_id,h.reason,h.created_at,$3,$4, \
         (SELECT COALESCE(sum(d.owed),0)::bigint FROM coin_outstanding_debts d
             LEFT JOIN coin_capture_reversals r ON r.id=d.reversal_id AND r.payer=d.account_id
             WHERE d.account_id=h.account_id AND d.owed>0 AND COALESCE(d.order_id,r.order_id)=h.order_id) \
          ,h.hold_id FROM released h RETURNING hold_id,order_id,reason,debt_coins",
    )
    .bind(account)
    .bind(Uuid::now_v7())
    .bind(staff)
    .bind(reason)
    .bind(hold)
    .fetch_optional(connection)
    .await?;
    Ok(
        row.map(|(hold_id, order_id, reason, debt_coins)| PurchaseHold {
            hold_id,
            order_id,
            reason,
            debt_coins,
        }),
    )
}

/// Match a native sandbox order, receipt and wallet credit before a staff
/// refund can be sent through its existing signed reversal route.
pub(crate) async fn sandbox_receipt_in(
    db: &mut PgConnection,
    intent: &crate::Intent,
) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM coin_purchase_orders o
             JOIN invoices i ON i.intent_id=o.payment_intent_id AND i.id=o.receipt_id
                AND i.account_id=o.payer_account_id AND i.amount=o.minor_units AND i.currency=o.currency
             JOIN wallet_operations w ON w.id=i.intent_id AND w.account_id=i.account_id
                AND w.kind='top_up' AND w.amount=o.coins AND w.reference_id=w.account_id
                AND w.reason='wallet-top-up:' || w.id::text
             JOIN wallet_entries e ON e.operation_id=w.id AND e.account_id=w.account_id
                AND e.available_delta=o.coins AND e.reserved_delta=0
             WHERE o.payment_intent_id=$1 AND o.payer_account_id=$2 AND o.minor_units=$3
                AND o.currency=$4 AND o.environment IN ('testing','preprod') AND o.state='paid'
         )",
    )
    .bind(intent.id).bind(intent.account_id).bind(intent.amount.minor_units).bind(&intent.amount.currency)
    .fetch_one(db).await?)
}

#[cfg(test)]
#[path = "coin_store_replay_tests.rs"]
mod replay_tests;

#[cfg(test)]
pub(super) mod cutover_tests {
    use super::*;
    use crate::{PaymentEvent, coin::parse_packages};
    use oteryn_wallet::{
        AccountState, AccountStateReader, AdjustmentAudit, AdjustmentKind, AuditHook, Ledger,
        TransferBlockCheck, TransferPermission, WalletFlags,
    };
    use sqlx::{Acquire, AssertSqlSafe, postgres::PgPoolOptions};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[derive(Clone)]
    pub(crate) struct Host(pub(crate) PgPool);

    impl Host {
        pub(crate) fn ledger(&self) -> Ledger<Self, Self, Self> {
            Ledger::new(
                self.0.clone(),
                WalletFlags { enabled: true },
                self.clone(),
                self.clone(),
                self.clone(),
            )
            .with_coin_maturity(true)
        }
    }

    impl AccountStateReader for Host {
        async fn state(&self, _: &mut PgConnection, _: Uuid) -> AccountState {
            AccountState::Active
        }
    }

    impl TransferBlockCheck for Host {
        async fn permission(&self, _: &mut PgConnection, _: Uuid) -> TransferPermission {
            TransferPermission::Allowed
        }
    }

    impl AuditHook for Host {
        async fn adjustment(&self, _: &mut PgConnection, _: &AdjustmentAudit) -> bool {
            true
        }
    }

    impl CoinHost for Host {
        fn payer<'a>(&'a self, bearer: &'a str) -> HostFuture<'a, Result<Uuid, CoinError>> {
            Box::pin(async move {
                bearer
                    .strip_prefix("fixture-")
                    .and_then(crate::coin::canonical_id)
                    .ok_or(CoinError::Unauthorized)
            })
        }

        fn ownership(&self, _: Uuid, _: Uuid) -> HostFuture<'_, Ownership> {
            Box::pin(async { Ownership::NotOwned })
        }

        fn restriction_in<'a>(
            &'a self,
            _: &'a mut PgConnection,
            _: Uuid,
        ) -> HostFuture<'a, Result<Option<String>, CoinError>> {
            Box::pin(async { Ok(None) })
        }

        fn credit_in<'a>(
            &'a self,
            tx: &'a mut Transaction<'static, Postgres>,
            key: Uuid,
            payer: Uuid,
            coins: i64,
        ) -> HostFuture<'a, Result<(), CoinError>> {
            Box::pin(async move {
                let mut attempt = tx.begin().await?;
                let result = self
                    .ledger()
                    .with_adjustment_kind(AdjustmentKind::TopUp)
                    .adjust_in(
                        &mut attempt,
                        key,
                        payer,
                        coins,
                        payer,
                        &format!("wallet-top-up:{key}"),
                    )
                    .await;
                match result {
                    Ok(_) => {
                        attempt.commit().await?;
                        Ok(())
                    }
                    Err(error) => {
                        attempt.rollback().await?;
                        Err(match error {
                            oteryn_wallet::Error::Refused(Refusal::Overflow) => CoinError::Conflict,
                            _ => CoinError::Unavailable,
                        })
                    }
                }
            })
        }

        fn reverse_in<'a>(
            &'a self,
            tx: &'a mut Transaction<'static, Postgres>,
            key: Uuid,
            payer: Uuid,
            coins: i64,
        ) -> HostFuture<'a, Result<Debit, CoinError>> {
            Box::pin(async move {
                let mut attempt = tx.begin().await?;
                match self
                    .ledger()
                    .adjust_in(
                        &mut attempt,
                        key,
                        payer,
                        -coins,
                        payer,
                        &format!("coin-purchase-reversal:{key}"),
                    )
                    .await
                {
                    Ok(_) => {
                        attempt.commit().await?;
                        Ok(Debit::Debited)
                    }
                    Err(oteryn_wallet::Error::Refused(Refusal::InsufficientFunds)) => {
                        attempt.rollback().await?;
                        Ok(Debit::Insufficient)
                    }
                    Err(_) => Err(CoinError::Unavailable),
                }
            })
        }

        fn wallet(&self, payer: Uuid) -> HostFuture<'_, Result<WalletSnapshot, CoinError>> {
            Box::pin(async move {
                let mut tx = self.0.begin().await?;
                self.wallet_in(&mut tx, payer).await
            })
        }
    }

    pub(super) struct Fixture {
        admin: PgPool,
        pub(super) pool: PgPool,
        schema: String,
        pub(super) payer: Uuid,
        pub(super) service: CoinPurchases,
    }

    impl Fixture {
        pub(super) async fn open() -> TestResult<Self> {
            let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
            let admin = PgPool::connect(&url).await?;
            let schema = format!("coin_cutover_{}", Uuid::now_v7().simple());
            sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
                .execute(&admin)
                .await?;
            let search_path = schema.clone();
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
            oteryn_db::migrate(&pool).await?;
            let payer = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
                         VALUES ($1,$2,now(),'unused','active','en')",
            )
            .bind(payer)
            .bind(format!("{payer}@example.invalid"))
            .execute(&pool)
            .await?;
            let service = CoinPurchases::new(
                pool.clone(),
                CoinSettings {
                    enabled: true,
                    packages: parse_packages(r#"[{"id":"01934f10-7c02-7001-805b-3b1122334402","title":"100 coins","coins":100,"price":{"minor_units":499,"currency":"EUR","exponent":2},"valid_for_seconds":120}]"#).ok_or("invalid package fixture")?,
                    origin: "https://portal.example".into(),
                    environment: "testing".into(),
                },
                TestProvider::new(&[9; 32])?,
                Arc::new(Host(pool.clone())),
            );
            Ok(Self {
                admin,
                pool,
                schema,
                payer,
                service,
            })
        }

        pub(super) async fn close(self) -> TestResult {
            self.pool.close().await;
            oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
            Ok(())
        }

        async fn request(&self) -> TestResult<CoinOrderRequest> {
            let package = self
                .service
                .catalogue(self.payer, None)
                .await?
                .packages
                .pop()
                .ok_or("missing package")?;
            Ok(CoinOrderRequest {
                request_id: Uuid::now_v7(),
                package_id: package.id,
                quote_id: package.quote_id,
                character_id: None,
            })
        }
    }

    async fn checkout_session(pool: &PgPool, payer: Uuid) -> TestResult<(String, String)> {
        let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        let csrf = "1".repeat(64);
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,
                 idle_expires_at,absolute_expires_at,authorization_generation)
             SELECT $1,$2,id,'fixture',now()+interval '30 minutes',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$3",
        )
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(&csrf)
        .bind(payer)
        .execute(pool)
        .await?;
        Ok((
            format!("{}={token}", oteryn_web::session::COOKIE_NAME),
            csrf,
        ))
    }

    #[tokio::test]
    async fn postgres_browser_quote_and_order_recheck_session_after_payer_lock() -> TestResult {
        use axum::http::{StatusCode, header};

        let db = Fixture::open().await?;
        let payer = db.payer;
        let order = db.request().await?;
        let service = crate::coin_store::CoinPurchases::new(
            db.pool.clone(),
            db.service.settings.clone(),
            TestProvider::new(&[9; 32])?,
            Arc::new(Host(db.pool.clone())),
        );
        let app = crate::coin_http::router(db.pool.clone(), Some(Arc::new(service)));
        for (action, fields, table, expected) in [
            (
                "quote",
                format!("package={}", order.package_id),
                "coin_purchase_quotes",
                1,
            ),
            (
                "order",
                format!(
                    "package={}&quote={}&request={}",
                    order.package_id, order.quote_id, order.request_id
                ),
                "coin_purchase_orders",
                0,
            ),
        ] {
            for revoke in [true, false] {
                let (cookie, csrf) = checkout_session(&db.pool, payer).await?;
                let mut blocker = db.pool.begin().await?;
                sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text,90105))")
                    .bind(payer)
                    .execute(&mut *blocker)
                    .await?;
                let response = crate::coin_http::post_during_lock_wait(
                    &db.pool,
                    blocker,
                    &app,
                    "/en/panel/payments/coin-checkout",
                    &cookie,
                    format!("action={action}&{fields}&_csrf={csrf}"),
                    revoke,
                )
                .await?;
                let count: i64 =
                    sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                        .fetch_one(&db.pool)
                        .await?;
                assert_eq!(
                    count,
                    expected + i64::from(!revoke),
                    "{action}, revoked={revoke}"
                );
                if revoke {
                    assert_eq!(response.status(), StatusCode::SEE_OTHER);
                    assert_eq!(response.headers()[header::LOCATION], "/en/login");
                }
            }
        }
        db.close().await
    }

    #[tokio::test]
    async fn postgres_browser_sandbox_settlement_retry_and_refund_recheck_session() -> TestResult {
        use axum::http::StatusCode;

        let mut db = Fixture::open().await?;
        db.service.coin_maturity = true;
        let payer = db.payer;
        let service = Arc::new(
            crate::coin_store::CoinPurchases::new(
                db.pool.clone(),
                db.service.settings.clone(),
                TestProvider::new(&[9; 32])?,
                Arc::new(Host(db.pool.clone())),
            )
            .with_test_maturity()
            .with_test_refunds("testing"),
        );
        let order = service.create_order(payer, &db.request().await?).await?;
        let row = db.service.find_order(payer, order.order_id).await?;
        let app = crate::coin_http::router_with_login(db.pool.clone(), Some(service.clone()), true);
        let ledger = Host(db.pool.clone()).ledger();
        ledger
            .adjust(
                Uuid::now_v7(),
                payer,
                oteryn_wallet::MAX_BALANCE,
                payer,
                "fixture",
            )
            .await?;
        let refund = Uuid::now_v7();
        let path = crate::coin::checkout_path(order.order_id);
        for (action, before, after) in [
            ("pay", OrderState::AwaitingPayment, OrderState::Processing),
            ("retry_credit", OrderState::Processing, OrderState::Paid),
            ("refund", OrderState::Paid, OrderState::Paid),
        ] {
            if action == "retry_credit" {
                ledger
                    .adjust(Uuid::now_v7(), payer, -200, payer, "fixture-spend")
                    .await?;
            }
            for revoke in [true, false] {
                let (cookie, csrf) = checkout_session(&db.pool, payer).await?;
                let mut blocker = db.pool.begin().await?;
                sqlx::query("SELECT id FROM payment_intents WHERE id=$1 FOR UPDATE")
                    .bind(row.intent)
                    .execute(&mut *blocker)
                    .await?;
                let response = crate::coin_http::post_during_lock_wait(
                    &db.pool,
                    blocker,
                    &app,
                    &path,
                    &cookie,
                    format!("action={action}&coins=40&refund_request={refund}&_csrf={csrf}"),
                    revoke,
                )
                .await?;
                assert_eq!(response.status(), StatusCode::SEE_OTHER, "{action}");
                if revoke {
                    assert_eq!(response.headers()["location"], "/en/login");
                }
                assert_eq!(
                    service.order(payer, order.request_id).await?.state,
                    if revoke { before } else { after },
                );
                let events: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM payment_events WHERE intent_id=$1")
                        .bind(row.intent)
                        .fetch_one(&db.pool)
                        .await?;
                assert_eq!(events, i64::from(action != "pay" || !revoke));
                let booked: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM audit_log WHERE request_id=$1)",
                )
                .bind(refund)
                .fetch_one(&db.pool)
                .await?;
                assert_eq!(booked, action == "refund" && !revoke);
            }
        }
        db.close().await
    }

    #[tokio::test]
    async fn postgres_round_three_sandbox_checkout_retries_held_credit_with_owner_and_csrf()
    -> TestResult {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode, header},
        };
        use tower::ServiceExt;

        let mut db = Fixture::open().await?;
        db.service.coin_maturity = false;
        let payer = db.payer;
        let request = db.request().await?;
        let order = db.service.create_order(payer, &request).await?;
        let ledger = Host(db.pool.clone()).ledger();
        ledger
            .adjust(
                Uuid::now_v7(),
                payer,
                oteryn_wallet::MAX_BALANCE,
                payer,
                "fixture",
            )
            .await?;
        let (owner, token) = checkout_session(&db.pool, payer).await?;
        let other: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
             VALUES(uuidv7(),'other@example.invalid',now(),'unused','active','pl') RETURNING id",
        )
        .fetch_one(&db.pool)
        .await?;
        let (stranger, stranger_token) = checkout_session(&db.pool, other).await?;
        let service = Arc::new(crate::coin_store::CoinPurchases::new(
            db.pool.clone(),
            db.service.settings.clone(),
            TestProvider::new(&[9; 32])?,
            Arc::new(Host(db.pool.clone())),
        ));
        let app = crate::coin_http::router_with_account(
            db.pool.clone(),
            Some(service.clone()),
            crate::account::panel_router(db.pool.clone(), None),
        );
        let payment_page = |cookie: &str| {
            Request::get("/en/panel/payments")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
        };
        let path = format!("{}?lang=pl", crate::coin::checkout_path(order.order_id));
        let post = |action: &str, cookie: &str, csrf: &str| {
            Request::post(&path)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("sec-fetch-site", "same-origin")
                .body(Body::from(format!("action={action}&_csrf={csrf}")))
        };
        let response = app.clone().oneshot(post("pay", &owner, &token)?).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            service.order(payer, request.request_id).await?.state,
            OrderState::Processing
        );

        let response = app
            .clone()
            .oneshot(
                Request::get(&path)
                    .header(header::COOKIE, &owner)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 8192).await?.to_vec())?;
        assert!(html.contains("value=\"retry_credit\""));
        assert!(html.contains("Dodanie monet zostało wstrzymane"));
        let history = app.clone().oneshot(payment_page(&owner)?).await?;
        assert_eq!(history.status(), StatusCode::OK);
        let text = String::from_utf8(to_bytes(history.into_body(), 16384).await?.to_vec())?;
        assert!(text.contains("Paid") && text.contains("Coins are on hold"));
        assert!(text.contains(&format!(
            "{}?lang=en",
            crate::coin::checkout_path(order.order_id)
        )));
        let other_page = app.clone().oneshot(payment_page(&stranger)?).await?;
        let text = String::from_utf8(to_bytes(other_page.into_body(), 16384).await?.to_vec())?;
        assert!(!text.contains("Coins are on hold"));
        assert!(html.contains("Ponów dodawanie monet"));

        ledger
            .adjust(Uuid::now_v7(), payer, -200, payer, "fixture-spend")
            .await?;
        for (action, cookie, csrf, status) in [
            (
                "retry_credit",
                owner.as_str(),
                "invalid",
                StatusCode::FORBIDDEN,
            ),
            (
                "retry_credit",
                stranger.as_str(),
                stranger_token.as_str(),
                StatusCode::NOT_FOUND,
            ),
            (
                "unknown",
                owner.as_str(),
                token.as_str(),
                StatusCode::BAD_REQUEST,
            ),
            (
                "retry_credit",
                owner.as_str(),
                token.as_str(),
                StatusCode::SEE_OTHER,
            ),
            (
                "retry_credit",
                owner.as_str(),
                token.as_str(),
                StatusCode::SEE_OTHER,
            ),
        ] {
            let response = app.clone().oneshot(post(action, cookie, csrf)?).await?;
            assert_eq!(response.status(), status);
        }
        assert_eq!(
            service.order(payer, request.request_id).await?.state,
            OrderState::Paid
        );
        assert_eq!(
            service.balance(payer).await?.total_coins,
            oteryn_wallet::MAX_BALANCE - 100
        );
        let history = app.clone().oneshot(payment_page(&owner)?).await?;
        let text = String::from_utf8(to_bytes(history.into_body(), 16384).await?.to_vec())?;
        assert!(text.contains("Coins added") && !text.contains("Coins are on hold"));
        db.close().await
    }

    #[tokio::test]
    async fn postgres_round_three_sandbox_rejects_restored_payment_and_reversal() -> TestResult {
        use crate::provider_webhook::{Delivery, Outcome, ProviderWebhook, WebhookSettings};
        use axum::http::HeaderMap;
        let mut db = Fixture::open().await?;
        db.service.coin_maturity = false;
        let payer = db.payer;
        let order = db.service.create_order(payer, &db.request().await?).await?;
        let another = db.service.create_order(payer, &db.request().await?).await?;
        let paid = db
            .service
            .sandbox_complete(payer, another.order_id, true)
            .await?;
        assert_eq!(paid.state, OrderState::Paid);
        let reference: String = sqlx::query_scalar(
            "SELECT i.provider_reference FROM payment_intents i JOIN coin_purchase_orders o
             ON o.payment_intent_id=i.id WHERE o.id=$1",
        )
        .bind(another.order_id)
        .fetch_one(&db.pool)
        .await?;
        let signer = TestProvider::new(&[9; 32])?;
        let mut preprod_settings = db.service.settings.clone();
        preprod_settings.environment = "preprod".into();
        let preprod = Arc::new(crate::coin_store::CoinPurchases::new(
            db.pool.clone(),
            preprod_settings,
            signer.clone(),
            Arc::new(Host(db.pool.clone())),
        ));
        assert!(matches!(
            preprod.checkout(payer, order.order_id).await,
            Err(CoinError::Unavailable)
        ));
        for paid in [true, false] {
            assert!(matches!(
                preprod.sandbox_complete(payer, order.order_id, paid).await,
                Err(CoinError::Forbidden)
            ));
        }
        let restored = preprod.order(payer, order.request_id).await?;
        assert_eq!(restored.state, OrderState::AwaitingPayment);
        assert!(restored.checkout_url.is_none());

        let secret = "webhook-fixture-secret-for-testing-only";
        let settings = || {
            WebhookSettings::from_lookup(|key| match key {
                "PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED" => Some("true".into()),
                "PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET" => Some(secret.into()),
                _ => None,
            })
            .ok_or("invalid webhook fixture")
        };
        let other_webhook = ProviderWebhook::new(
            db.pool.clone(),
            preprod.clone(),
            signer.clone(),
            settings()?,
        );
        let testing = Arc::new(crate::coin_store::CoinPurchases::new(
            db.pool.clone(),
            db.service.settings.clone(),
            signer.clone(),
            Arc::new(Host(db.pool.clone())),
        ));
        let correct_webhook =
            ProviderWebhook::new(db.pool.clone(), testing.clone(), signer, settings()?);
        for (webhook, id, expected) in [
            (&other_webhook, "restored-refund", Outcome::UnknownOrder),
            (
                &correct_webhook,
                "same-environment-refund",
                Outcome::Applied,
            ),
        ] {
            let body = serde_json::to_vec(&json!({
                "version": 1, "event_id": id, "type": "refund", "order_reference": reference,
                "amount": {"minor_units": 499, "currency": "EUR"}
            }))?;
            let timestamp = OffsetDateTime::now_utc().unix_timestamp();
            let mut headers = HeaderMap::new();
            headers.insert(
                crate::provider_webhook::TIMESTAMP_HEADER,
                timestamp.to_string().parse()?,
            );
            headers.insert(
                crate::provider_webhook::SIGNATURE_HEADER,
                crate::provider_webhook::sign(secret.as_bytes(), timestamp, &body)
                    .ok_or("signing fixture")?
                    .parse()?,
            );
            let result = webhook.deliver(&headers, &body).await;
            assert!(
                match result {
                    Delivery::Accepted { outcome, .. } | Delivery::Refused { outcome, .. } =>
                        outcome == expected,
                    _ => false,
                },
                "{result:?}"
            );
        }
        assert_eq!(
            testing.order(payer, another.request_id).await?.state,
            OrderState::Refunded
        );
        assert_eq!(testing.balance(payer).await?.total_coins, 0);
        db.close().await
    }

    #[tokio::test]
    async fn postgres_catalogue_and_order_shed_held_payer_claim() -> TestResult {
        if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
            eprintln!("SKIPPED coin payer claim test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(());
        }
        let fixture = Fixture::open().await?;
        let payer = fixture.payer;
        let request = fixture.request().await?;
        let mut blocker = fixture.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 90105))")
            .bind(payer)
            .execute(&mut *blocker)
            .await?;

        let (catalogue, order) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                fixture.service.catalogue(payer, None),
                fixture.service.insert_order(payer, &request, None)
            )
        })
        .await?;
        assert!(matches!(catalogue, Err(CoinError::Unavailable)));
        assert!(matches!(order, Err(CoinError::Unavailable)));
        let counts: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM coin_purchase_quotes WHERE consumed_at IS NULL),
                    (SELECT count(*) FROM coin_purchase_orders)",
        )
        .fetch_one(&fixture.pool)
        .await?;
        assert_eq!(counts, (1, 0));
        blocker.rollback().await?;
        fixture.service.create_order(payer, &request).await?;
        fixture.close().await
    }

    #[tokio::test]
    async fn postgres_round_three_sandbox_decisions_require_the_order_environment() -> TestResult {
        let fixture = Fixture::open().await?;
        let payer = fixture.payer;
        let preprod = CoinPurchases::new(
            fixture.pool.clone(),
            CoinSettings {
                environment: "preprod".into(),
                ..fixture.service.settings.clone()
            },
            TestProvider::new(&[9; 32])?,
            Arc::new(Host(fixture.pool.clone())),
        );

        for paid in [false, true] {
            let request = fixture.request().await?;
            let order = fixture.service.create_order(payer, &request).await?;
            assert!(matches!(
                preprod.sandbox_complete(payer, order.order_id, paid).await,
                Err(CoinError::Forbidden)
            ));
            assert_eq!(
                fixture
                    .service
                    .order(payer, request.request_id)
                    .await?
                    .state,
                OrderState::AwaitingPayment
            );
            let applied = fixture
                .service
                .sandbox_complete(payer, order.order_id, paid)
                .await?;
            assert_eq!(
                applied.state,
                if paid {
                    OrderState::Paid
                } else {
                    OrderState::Failed
                }
            );
        }
        fixture.close().await
    }

    #[tokio::test]
    async fn sandbox_credit_retries_respect_approved_refunds_with_issuance_off() -> TestResult {
        let mut fixture = Fixture::open().await?;
        fixture.service.coin_maturity = false;
        let payer = fixture.payer;
        let request = fixture.request().await?;
        let order = fixture.service.create_order(payer, &request).await?;
        fixture.service.checkout(payer, order.order_id).await?;
        // Start from a verified capture held for review and an approved
        // Commerce refund waiting for the existing provider worker.
        sqlx::query(
            "WITH held AS (
                 UPDATE coin_purchase_orders SET state='processing',review_required=true,
                     checkout_url=NULL,code=$2 WHERE id=$1 RETURNING payment_intent_id
             ), intent AS (
                 UPDATE payment_intents SET state='succeeded' WHERE id=(SELECT payment_intent_id FROM held)
                 RETURNING id,account_id,amount,currency
             ), verified AS (
                 INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state)
                 SELECT uuidv7(),'test','coin-checkout:' || id || ':paid',id,'succeeded' FROM intent
             ), approval AS (
                 INSERT INTO commerce_operations
                     (id,actor_id,target_id,command,reason_sha256,requires_approval,approved_by,result)
                 SELECT uuidv7(),uuidv7(),id,'{}',repeat('0',64),true,uuidv7(),jsonb_build_object('queued',true)
                 FROM intent RETURNING id,target_id
             )
             INSERT INTO commerce_refunds(operation_id,intent_id,account_id,amount,currency,provider)
             SELECT a.id,i.id,i.account_id,i.amount,i.currency,'test'
             FROM approval a JOIN intent i ON i.id=a.target_id",
        )
        .bind(order.order_id)
        .bind(REVIEW_CODE)
        .execute(&fixture.pool)
        .await?;

        assert!(matches!(
            fixture.service.reconcile(payer, request.request_id).await,
            Err(CoinError::Conflict)
        ));
        assert_eq!(
            fixture
                .service
                .order(payer, request.request_id)
                .await?
                .state,
            OrderState::Processing
        );
        assert_eq!(fixture.service.balance(payer).await?.available_coins, 0);
        fixture.close().await
    }

    #[tokio::test]
    async fn sandbox_checkout_get_does_not_create_missing_payment_intent() -> TestResult {
        use axum::{
            body::Body,
            http::{Request, StatusCode, header},
        };
        use sha2::{Digest, Sha256};
        use tower::ServiceExt;

        let fixture = Fixture::open().await?;
        let payer = fixture.payer;
        let request = fixture.request().await?;
        let Created::Inserted(row) = fixture.service.insert_order(payer, &request, None).await?
        else {
            return Err("expected a fresh order".into());
        };
        let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        let csrf = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        sqlx::query("INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,$2,id,'test',now()+interval '30 minutes',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$3")
            .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(&csrf).bind(payer).execute(&fixture.pool).await?;
        let cookie = format!("{}={token}", oteryn_web::session::COOKIE_NAME);
        let path = crate::coin::checkout_path(row.order.order_id);
        let has_intent = || {
            sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT FROM payment_intents WHERE id=$1)")
                .bind(row.intent)
                .fetch_one(&fixture.pool)
        };
        let origin = fixture.service.settings.origin.clone();
        let service = crate::coin_store::CoinPurchases::new(
            fixture.pool.clone(),
            fixture.service.settings.clone(),
            TestProvider::new(&[9; 32])?,
            Arc::new(Host(fixture.pool.clone())),
        );
        let app = crate::coin_http::router(fixture.pool.clone(), Some(Arc::new(service)));
        let read = |method: &str| {
            Request::builder()
                .method(method)
                .uri(&path)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
        };
        let post = |token: &str, action: &str| {
            Request::post(&path)
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, &origin)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .extension(oteryn_web::csrf::CsrfConfig {
                    trusted_origins: vec![origin.clone()],
                    ..Default::default()
                })
                .body(Body::from(format!("_csrf={token}&action={action}")))
        };
        for method in ["GET", "HEAD"] {
            let response = app.clone().oneshot(read(method)?).await?;
            assert_eq!(response.status(), StatusCode::OK, "{method}");
        }
        assert!(!has_intent().await?);

        sqlx::query(
            "INSERT INTO coin_purchase_holds(account_id,order_id,reason)
             VALUES($1,$2,'reversal_insufficient_balance')",
        )
        .bind(payer)
        .bind(row.order.order_id)
        .execute(&fixture.pool)
        .await?;
        for (method, expected) in [
            ("GET", StatusCode::OK),
            ("HEAD", StatusCode::OK),
            ("POST", StatusCode::CONFLICT),
        ] {
            let request = if method == "POST" {
                post(&csrf, "pay")?
            } else {
                read(method)?
            };
            let response = app.clone().oneshot(request).await?;
            assert_eq!(response.status(), expected, "{method}");
            assert!(!has_intent().await?);
        }
        sqlx::query("DELETE FROM coin_purchase_holds WHERE account_id=$1")
            .bind(payer)
            .execute(&fixture.pool)
            .await?;

        for (token, action, status) in [
            ("bad", "pay", StatusCode::FORBIDDEN),
            (csrf.as_str(), "unknown", StatusCode::BAD_REQUEST),
            (csrf.as_str(), "pay", StatusCode::SEE_OTHER),
        ] {
            let response = app.clone().oneshot(post(token, action)?).await?;
            assert_eq!(response.status(), status);
            assert_eq!(has_intent().await?, status == StatusCode::SEE_OTHER);
        }
        assert_eq!(fixture.service.balance(payer).await?.available_coins, 100);
        drop(app);
        fixture.close().await
    }

    #[tokio::test]
    async fn sandbox_checkout_hides_actions_until_hold_release() -> TestResult {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode, header},
        };
        use sha2::{Digest, Sha256};
        use tower::ServiceExt;

        let fixture = Fixture::open().await?;
        let payer = fixture.payer;
        let request = fixture.request().await?;
        let Created::Inserted(row) = fixture.service.insert_order(payer, &request, None).await?
        else {
            return Err("expected a fresh order".into());
        };
        let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        let csrf = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        sqlx::query("INSERT INTO web_sessions(id_hash,csrf_token,account_id,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,$2,id,'test',now()+interval '30 minutes',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$3")
            .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(&csrf).bind(payer).execute(&fixture.pool).await?;
        let cookie = format!("{}={token}", oteryn_web::session::COOKIE_NAME);
        let path = crate::coin::checkout_path(row.order.order_id);
        let has_intent = || {
            sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT FROM payment_intents WHERE id=$1)")
                .bind(row.intent)
                .fetch_one(&fixture.pool)
        };
        let origin = fixture.service.settings.origin.clone();
        let service = crate::coin_store::CoinPurchases::new(
            fixture.pool.clone(),
            fixture.service.settings.clone(),
            TestProvider::new(&[9; 32])?,
            Arc::new(Host(fixture.pool.clone())),
        );
        let app = crate::coin_http::router(fixture.pool.clone(), Some(Arc::new(service)));
        let get = async |lang: &str| -> TestResult<String> {
            let request = Request::get(format!("{path}?lang={lang}"))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?;
            let response = app.clone().oneshot(request).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html =
                String::from_utf8(to_bytes(response.into_body(), 16 * 1024).await?.to_vec())?;
            assert!(html.contains("data-payment-state"));
            Ok(html)
        };
        let post = |token: &str, action: &str| {
            Request::post(&path)
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, &origin)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .extension(oteryn_web::csrf::CsrfConfig {
                    trusted_origins: vec![origin.clone()],
                    ..Default::default()
                })
                .body(Body::from(format!("_csrf={token}&action={action}")))
        };
        let assert_actions = |html: &str, visible| {
            for action in ["pay", "fail"] {
                assert_eq!(
                    html.contains(&format!(r#"name="action" value="{action}""#)),
                    visible,
                    "sandbox {action} form visibility"
                );
            }
        };
        let refusal_count = || {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM audit_log WHERE action='coin_purchase.payment_refused'",
            )
            .fetch_one(&fixture.pool)
        };

        assert_actions(&get("en").await?, true);
        assert!(!has_intent().await?);
        let hold = sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO coin_purchase_holds(account_id,order_id,reason)
             VALUES($1,$2,'reversal_insufficient_balance') RETURNING hold_id",
        )
        .bind(payer)
        .bind(row.order.order_id)
        .fetch_one(&fixture.pool)
        .await?;

        // A held payer can still read the status; only the actions are hidden.
        for (lang, state) in [("en", "Awaiting payment"), ("pl", "Oczekuje na płatność")] {
            let html = get(lang).await?;
            assert!(html.contains(&format!("<dd data-payment-state>{state}</dd>")));
            assert!(html.contains(&row.order.order_id.to_string()));
            assert_actions(&html, false);
        }
        assert!(!has_intent().await?);
        assert_eq!(refusal_count().await?, 0);
        for action in ["pay", "fail"] {
            let response = app.clone().oneshot(post(&csrf, action)?).await?;
            assert_eq!(response.status(), StatusCode::CONFLICT);
        }
        assert_eq!(refusal_count().await?, 2);
        assert_eq!(
            fixture.service.order(payer, request.request_id).await?,
            row.order
        );
        assert!(!has_intent().await?);
        assert_eq!(fixture.service.balance(payer).await?.available_coins, 0);

        let mut tx = fixture.pool.begin().await?;
        assert!(
            release_purchase_hold_in(&mut tx, payer, Uuid::now_v7(), hold, "review completed")
                .await?
                .is_some()
        );
        tx.commit().await?;
        assert_actions(&get("pl").await?, true);
        assert!(!has_intent().await?);
        for (token, action, status) in [
            ("bad", "pay", StatusCode::FORBIDDEN),
            (csrf.as_str(), "unknown", StatusCode::BAD_REQUEST),
            (csrf.as_str(), "pay", StatusCode::SEE_OTHER),
        ] {
            assert_eq!(
                app.clone().oneshot(post(token, action)?).await?.status(),
                status
            );
            assert_eq!(has_intent().await?, status == StatusCode::SEE_OTHER);
        }
        assert_eq!(fixture.service.balance(payer).await?.available_coins, 100);
        drop(app);
        fixture.close().await
    }

    #[tokio::test]
    async fn balance_review_tracks_processing_and_active_holds() -> TestResult {
        let fixture = Fixture::open().await?;
        let payer = fixture.payer;
        let request = fixture.request().await?;
        let order = fixture.service.create_order(payer, &request).await?;
        assert!(!fixture.service.balance(payer).await?.review_required);
        sqlx::query("UPDATE coin_purchase_orders SET state='processing',review_required=true,revision=revision+1,checkout_url=NULL,code=$2 WHERE id=$1")
            .bind(order.order_id).bind(REVIEW_CODE).execute(&fixture.pool).await?;
        assert!(fixture.service.balance(payer).await?.review_required);
        sqlx::query(
            "WITH receipt AS (
                 INSERT INTO invoices(id,intent_id,account_id,amount,currency)
                 SELECT uuidv7(),payment_intent_id,payer_account_id,minor_units,currency
                 FROM coin_purchase_orders WHERE id=$1 RETURNING id
             )
             UPDATE coin_purchase_orders SET state='refunded',revision=revision+1,code='refunded',
                 receipt_id=(SELECT id FROM receipt) WHERE id=$1",
        )
        .bind(order.order_id)
        .execute(&fixture.pool)
        .await?;
        sqlx::query("INSERT INTO coin_purchase_holds(account_id,order_id,reason) VALUES($1,$2,'reversal_insufficient_balance')")
            .bind(payer).bind(order.order_id).execute(&fixture.pool).await?;
        let held = fixture.service.balance(payer).await?;
        assert!(held.review_required);
        let request_for_new_order = fixture.request().await?;
        assert!(matches!(
            fixture
                .service
                .create_order(payer, &request_for_new_order)
                .await,
            Err(CoinError::Conflict)
        ));
        let mut tx = fixture.pool.begin().await?;
        let hold = purchase_hold(&mut tx, payer).await?.ok_or("missing hold")?;
        release_purchase_hold_in(&mut tx, payer, payer, hold.hold_id, "review completed")
            .await?
            .ok_or("release missing")?;
        tx.commit().await?;
        let released = fixture.service.balance(payer).await?;
        assert!(!released.review_required);
        assert!(released.revision > held.revision);
        let legacy_revision: i64 =
            sqlx::query_scalar("SELECT revision+2 FROM coin_purchase_orders WHERE id=$1")
                .bind(order.order_id)
                .fetch_one(&fixture.pool)
                .await?;
        let wallet_revision = fixture.service.host.wallet(payer).await?.revision;
        assert_eq!(released.revision, wallet_revision + legacy_revision + 1);
        assert!(
            fixture
                .service
                .order(payer, request.request_id)
                .await?
                .review_required
        );
        assert!(
            fixture
                .service
                .create_order(payer, &request_for_new_order)
                .await
                .is_ok()
        );
        fixture.close().await
    }

    #[tokio::test]
    async fn balance_keeps_pending_coins_nontransferable_with_issuance_off() -> TestResult {
        let mut fixture = Fixture::open().await?;
        fixture.service.coin_maturity = false;
        let payer = fixture.payer;
        let credit = Uuid::now_v7();
        Host(fixture.pool.clone())
            .ledger()
            .adjust(credit, payer, 100, payer, "test funds")
            .await?;
        assert_eq!(
            fixture.service.balance(payer).await?.transferable_coins,
            100
        );
        sqlx::query(
            "INSERT INTO wallet_purchase_lots (
                purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,
                sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
             SELECT $1,$2,$1,'test','capture','test:sandbox',true,t,t+interval '30 days',30,
                    'test',120,60 FROM (SELECT clock_timestamp() AS t) clock",
        )
        .bind(credit)
        .bind(payer)
        .execute(&fixture.pool)
        .await?;
        let balance = fixture.service.balance(payer).await?;
        assert_eq!(
            (balance.available_coins, balance.transferable_coins),
            (100, 40)
        );
        assert!(matches!(
            fixture.service.balance(Uuid::nil()).await,
            Err(CoinError::Unavailable)
        ));
        sqlx::query("UPDATE wallet_purchase_lots SET remaining=101 WHERE purchase_id=$1")
            .bind(credit)
            .execute(&fixture.pool)
            .await?;
        assert!(matches!(
            fixture.service.balance(payer).await,
            Err(CoinError::Unavailable)
        ));
        fixture.close().await
    }

    fn sandbox_app(db: &Fixture, maturity: bool) -> TestResult<axum::Router> {
        let service = crate::coin_store::CoinPurchases::new(
            db.pool.clone(),
            db.service.settings.clone(),
            TestProvider::new(&[9; 32])?,
            Arc::new(Host(db.pool.clone())),
        );
        let service = if maturity {
            service.with_test_maturity()
        } else {
            service
        };
        Ok(crate::coin_http::router(
            db.pool.clone(),
            Some(Arc::new(service)),
        ))
    }

    #[tokio::test]
    async fn sandbox_history_pages_account_orders_in_both_locales() -> TestResult {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode, header},
        };
        use tower::ServiceExt;

        let mut db = Fixture::open().await?;
        db.service.coin_maturity = false;
        let oldest = db
            .service
            .create_order(db.payer, &db.request().await?)
            .await?;
        for _ in 0..MAX_RECENT_ORDERS {
            db.service
                .create_order(db.payer, &db.request().await?)
                .await?;
        }
        let character = db
            .service
            .create_order(db.payer, &db.request().await?)
            .await?;
        sqlx::query("UPDATE coin_purchase_orders SET character_id=uuidv7() WHERE id=$1")
            .bind(character.order_id)
            .execute(&db.pool)
            .await?;
        let session = checkout_session(&db.pool, db.payer).await?;
        let app = sandbox_app(&db, false)?;
        for (locale, label) in [("pl", "Następna strona"), ("en", "Next page")] {
            let page = format!("/{locale}/panel/payments/coin-checkout");
            let oldest_link = format!(
                "{}?lang={locale}",
                crate::coin::checkout_path(oldest.order_id)
            );
            let read = |path: &str| {
                Request::get(path)
                    .header(header::COOKIE, &session.0)
                    .body(Body::empty())
            };
            let response = app.clone().oneshot(read(&page)?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            assert!(html.contains(label));
            assert!(!html.contains(&oldest_link));
            assert!(!html.contains(&character.order_id.to_string()));
            let next = html
                .split_once("rel=\"next\" href=\"")
                .ok_or("missing next link")?
                .1
                .split_once('"')
                .ok_or("unterminated link")?
                .0;
            assert!(next.starts_with(&format!("{page}?after=")));
            let response = app.clone().oneshot(read(next)?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            assert!(html.contains(&oldest_link));
            assert!(!html.contains("rel=\"next\""));
            let response = app.clone().oneshot(read(&oldest_link)?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let response = app
                .clone()
                .oneshot(read(&format!("{page}?after=bad"))?)
                .await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let response = app
                .clone()
                .oneshot(read(&format!("{page}?after={}", character.order_id))?)
                .await?;
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            assert!(!html.contains(&oldest_link));
            assert_eq!(
                crate::coin_http::router(db.pool.clone(), None)
                    .oneshot(read(next)?)
                    .await?
                    .status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        db.close().await
    }

    #[tokio::test]
    async fn sandbox_cutover_replaces_a_full_budget_of_unpayable_orders() -> TestResult {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode, header},
        };
        use tower::ServiceExt;

        let mut db = Fixture::open().await?;
        db.service.coin_maturity = false;
        let legacy = db.request().await?;
        let order = db.service.create_order(db.payer, &legacy).await?;
        for _ in 1..MAX_OUTSTANDING_QUOTES {
            db.service
                .create_order(db.payer, &db.request().await?)
                .await?;
        }
        assert!(matches!(
            db.service.catalogue(db.payer, None).await,
            Err(CoinError::Unavailable)
        ));
        let session = checkout_session(&db.pool, db.payer).await?;
        let origin = &db.service.settings.origin;
        let qualified = sandbox_app(&db, true)?;
        for locale in ["pl", "en"] {
            let submit = |path, fields: String| {
                Request::post(path)
                    .header(header::COOKIE, &session.0)
                    .header(header::ORIGIN, origin)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .extension(oteryn_web::csrf::CsrfConfig {
                        trusted_origins: vec![origin.clone()],
                        ..Default::default()
                    })
                    .body(Body::from(fields))
            };
            let page = format!("/{locale}/panel/payments/coin-checkout");
            let path = format!(
                "{}?lang={locale}",
                crate::coin::checkout_path(order.order_id)
            );
            let fields = format!("action=quote&package={}", legacy.package_id);
            assert_eq!(
                qualified
                    .clone()
                    .oneshot(submit(&page, fields.clone())?)
                    .await?
                    .status(),
                StatusCode::FORBIDDEN
            );
            for action in ["pay", "fail"] {
                assert_eq!(
                    qualified
                        .clone()
                        .oneshot(submit(
                            &path,
                            format!("_csrf={}&action={action}", session.1)
                        )?)
                        .await?
                        .status(),
                    StatusCode::CONFLICT
                );
            }
            let response = qualified
                .clone()
                .oneshot(submit(&page, format!("_csrf={}&{fields}", session.1))?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            let value = |field: &str| -> TestResult<String> {
                let (_, after) = html
                    .split_once(&format!("name=\"{field}\" value=\""))
                    .ok_or("form field missing")?;
                Ok(after
                    .split_once('"')
                    .ok_or("unterminated value")?
                    .0
                    .to_owned())
            };
            let replacement = value("quote")?;
            let request = value("request")?;
            assert_ne!(replacement, legacy.quote_id.to_string());
            let response = qualified
                .clone()
                .oneshot(submit(
                    &page,
                    format!(
                        "_csrf={}&action=order&package={}&quote={replacement}&request={request}",
                        session.1, legacy.package_id,
                    ),
                )?)
                .await?;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            let persisted: (Uuid, String) = sqlx::query_as(
                "SELECT o.quote_id,o.state FROM coin_purchase_orders o JOIN coin_purchase_quotes q ON q.id=o.quote_id
                 WHERE o.request_id=$1 AND q.maturity_policy IS NOT NULL AND q.consumed_at IS NOT NULL",
            ).bind(Uuid::parse_str(&request)?).fetch_one(&db.pool).await?;
            assert_eq!(
                persisted,
                (Uuid::parse_str(&replacement)?, "awaiting_payment".into())
            );
        }
        let replay = db.service.create_order(db.payer, &legacy).await?;
        assert_eq!(replay.order_id, order.order_id);
        assert_eq!(replay.revision, order.revision);
        assert!(matches!(
            db.service.catalogue(db.payer, None).await,
            Err(CoinError::Unavailable)
        ));
        db.close().await
    }
    #[tokio::test]
    async fn cutover_requotes_at_the_limit_and_refuses_stale_checkout() -> TestResult {
        let mut db = Fixture::open().await?;
        db.service.coin_maturity = false;
        let existing = db.request().await?;
        let order = db.service.create_order(db.payer, &existing).await?;
        let legacy = db.request().await?;
        sqlx::query(
            "INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
             SELECT uuidv7(),payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at
             FROM coin_purchase_quotes CROSS JOIN generate_series(1,$2::bigint) WHERE id=$1",
        )
        .bind(legacy.quote_id).bind(MAX_OUTSTANDING_QUOTES - 2).execute(&db.pool).await?;
        db.service.coin_maturity = true;

        assert!(matches!(
            db.service.create_order(db.payer, &legacy).await,
            Err(CoinError::Conflict)
        ));
        let fresh = db.request().await?;
        assert_ne!(fresh.quote_id, legacy.quote_id);
        let has_policy: bool = sqlx::query_scalar(
            "SELECT maturity_policy IS NOT NULL FROM coin_purchase_quotes WHERE id=$1",
        )
        .bind(fresh.quote_id)
        .fetch_one(&db.pool)
        .await?;
        assert!(has_policy);
        assert!(matches!(
            db.service.checkout(db.payer, order.order_id).await,
            Err(CoinError::Conflict)
        ));
        assert!(matches!(
            db.service
                .sandbox_complete(db.payer, order.order_id, true)
                .await,
            Err(CoinError::Conflict)
        ));

        let fresh = db.service.create_order(db.payer, &fresh).await?;
        // A quote's snapshot also governs its payment during an issuance rollback.
        db.service.coin_maturity = false;
        let paid = db
            .service
            .sandbox_complete(db.payer, fresh.order_id, true)
            .await?;
        assert_eq!(paid.state, OrderState::Paid);
        let remaining: i64 =
            sqlx::query_scalar("SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1")
                .bind(paid.order_id)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(remaining, 100);
        db.close().await
    }

    #[tokio::test]
    async fn published_rename_keeps_escrow_until_rejection_then_repays_the_shortfall() -> TestResult
    {
        let mut db = Fixture::open().await?;
        db.service.coin_maturity = true;
        let request = db.request().await?;
        let order = db.service.create_order(db.payer, &request).await?;
        assert_eq!(
            db.service
                .sandbox_complete(db.payer, order.order_id, true)
                .await?
                .state,
            OrderState::Paid,
        );
        let ledger = Host(db.pool.clone()).ledger();
        let hold = Uuid::now_v7();
        let settlement = Uuid::now_v7();
        let mut tx = db.pool.begin().await?;
        ledger.reserve_in(&mut tx, hold, db.payer, 60).await?;
        // Character issuance commits the command and its reservation together.
        sqlx::query(
            "WITH command AS (
                 INSERT INTO character_commands
                     (id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
                 VALUES (uuidv7(),uuidv7(),'test-rename','RenameCharacter',$1,'{}','{}')
                 RETURNING id
             )
             INSERT INTO character_service_orders
                 (operation_id,account_id,character_id,request_id,action_json,product_id,
                  product_version,amount,reservation_id,settlement_id,financial_state,intent_digest)
             SELECT id,$1,uuidv7(),uuidv7(),'{}','rename',1,60,$2,$3,'RESERVED',decode(repeat('00',32),'hex')
             FROM command",
        )
        .bind(db.payer).bind(hold).bind(settlement).execute(&mut *tx).await?;
        tx.commit().await?;

        db.chargeback(&order).await?;
        let mut tx = db.pool.begin().await?;
        let before = ledger.balance_in(&mut tx, db.payer).await?;
        assert_eq!((before.available, before.reserved), (0, 60));
        assert_eq!(
            oteryn_wallet::outstanding_debt(&mut tx, db.payer).await?,
            60
        );
        let release = ledger
            .reconcile_reservation_in(&mut tx, settlement, db.payer, hold, false)
            .await?;
        assert_eq!((release.available_after, release.reserved_after), (0, 0));
        assert_eq!(oteryn_wallet::outstanding_debt(&mut tx, db.payer).await?, 0);
        tx.commit().await?;
        db.close().await
    }

    #[tokio::test]
    async fn purchase_reversal_preserves_published_world_transfer_until_receipt() -> TestResult {
        use oteryn_characters::{
            commands::services::{
                Intent, IntentEnvelope, OptionalAction, OptionalCapabilities,
                WORLD_TRANSFER_CAPABILITY,
            },
            services::{Services, Settings},
        };
        for (provider_state, refund) in [
            (IntentState::Refunded, true),
            (IntentState::Chargeback, false),
        ] {
            let mut db = Fixture::open().await?;
            db.service.coin_maturity = true;
            let order = db
                .service
                .create_order(db.payer, &db.request().await?)
                .await?;
            assert_eq!(
                db.service
                    .sandbox_complete(db.payer, order.order_id, true)
                    .await?
                    .state,
                OrderState::Paid
            );

            let ledger = Host(db.pool.clone()).ledger();
            ledger
                .adjust(
                    Uuid::now_v7(),
                    db.payer,
                    650,
                    db.payer,
                    "placement test funds",
                )
                .await?;
            let (operation, character, source, destination, hold, capture) = (
                Uuid::now_v7(),
                Uuid::now_v7(),
                Uuid::now_v7(),
                Uuid::now_v7(),
                Uuid::now_v7(),
                Uuid::now_v7(),
            );
            let mut tx = db.pool.begin().await?;
            ledger.reserve_in(&mut tx, hold, db.payer, 750).await?;
            let at: i64 =
                sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                    .fetch_one(&mut *tx)
                    .await?;
            let decision = Uuid::now_v7();
            let revision: i64 = sqlx::query_scalar(
                "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
                 VALUES($1,$2,'test-placement','TransferCharacterWorld',$3,jsonb_build_object('character_id',$4::uuid)::text,'')
                 RETURNING source_revision",
            ).bind(operation).bind(decision).bind(db.payer).bind(character).fetch_one(&mut *tx).await?;
            let at = u64::try_from(at)?;
            let raw = Intent {
                account_id: db.payer,
                character_id: character,
                expected_character_revision: 8,
                action: OptionalAction::WorldTransfer {
                    expected_from_world_id: source,
                    target_world_id: destination,
                },
            }
            .encode(
                OptionalCapabilities::from_configured(&[WORLD_TRANSFER_CAPABILITY]),
                IntentEnvelope {
                    issuer_decision_id: decision,
                    source_revision: u64::try_from(revision)?,
                    operation_id: operation,
                    issued_at_source: at,
                    expires_at_source: at + 300,
                },
            )?;
            sqlx::query("UPDATE character_commands SET intent_json=$2 WHERE id=$1")
                .bind(operation)
                .bind(raw)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO character_placement_requests(operation_id,account_id,request_id,character_id,
                  source_world_id,destination_world_id,expected_character_revision,policy_revision,expires_at)
                 VALUES($1,$2,uuidv7(),$3,$4,$5,8,1,$6)",
            ).bind(operation).bind(db.payer).bind(character).bind(source).bind(destination)
                .bind(i64::try_from(at + 300)?).execute(&mut *tx).await?;
            sqlx::query(
                "INSERT INTO character_placement_orders(operation_id,character_id,reservation_id,capture_id,release_id,compensate_id,amount)
                 VALUES($1,$2,$3,$4,uuidv7(),uuidv7(),750)",
            ).bind(operation).bind(character).bind(hold).bind(capture).execute(&mut *tx).await?;
            let allocated: i64 = sqlx::query_scalar(
                "SELECT coins FROM wallet_lot_allocations WHERE operation_id=$1 AND purchase_id=$2",
            )
            .bind(hold)
            .bind(order.order_id)
            .fetch_one(&mut *tx)
            .await?;
            assert_eq!(allocated, 100);
            tx.commit().await?;

            let stored = db.service.find_order(db.payer, order.order_id).await?;
            let intent = db.service.ensure_intent_with_session(&stored, None).await?;
            let body = serde_json::to_vec(&PaymentEvent {
                event_id: "published-placement-reversal".into(),
                intent_id: intent.id,
                provider_reference: intent.provider_reference,
                amount: intent.amount,
                state: provider_state,
            })?;
            let signature = db.service.provider.sign(&body)?;
            assert_eq!(
                db.service.webhook(&body, &signature).await?,
                WebhookOutcome::Applied
            );
            assert_eq!(
                db.service.webhook(&body, &signature).await?,
                WebhookOutcome::Replay
            );
            let (status, releases): (String, i64) = sqlx::query_as(
                "SELECT status,(SELECT count(*) FROM wallet_operations WHERE kind='release' AND reference_id=$1)
                 FROM wallet_reservations WHERE id=$1",
            ).bind(hold).fetch_one(&db.pool).await?;
            assert_eq!((status.as_str(), releases), ("active", 0));
            let mut tx = db.pool.begin().await?;
            assert_eq!(
                oteryn_wallet::outstanding_debt(&mut tx, db.payer).await?,
                100
            );
            tx.commit().await?;

            let services = Services::new(
                db.pool.clone(),
                Settings {
                    exchange_enabled: true,
                    wallet_enabled: true,
                    command_authority: "game".into(),
                    ..Settings::default()
                },
            );
            let payer = db.payer;
            let receipt = if refund {
                format!(
                    r#"{{"contract_version":2,"operation":"PublishCharacterCommandReceiptV2","source_authority":"game","command":"TransferCharacterWorld","operation_id":"{operation}","outcome":"REJECTED","result_code":"CHAR_CMD_CHARACTER_IN_SESSION","recovery_generation":"1","decided_at":"{at}"}}"#
                )
            } else {
                format!(
                    r#"{{"contract_version":2,"operation":"PublishCharacterCommandReceiptV2","source_authority":"game","command":"TransferCharacterWorld","operation_id":"{operation}","outcome":"COMMITTED","result_code":"CHAR_CMD_OK","character_id":"{character}","account_id":"{payer}","character_revision":"9","projection_epoch":"1","projection_revision":"2","from_world_id":"{source}","world_id":"{destination}","recovery_generation":"1","decided_at":"{at}"}}"#
                )
            };
            for _ in 0..2 {
                services.receive(receipt.as_bytes()).await?;
            }
            let (raw, state, disposition, effects): (String, String, String, i64) = sqlx::query_as(
                "SELECT c.receipt_json,o.state,w.status,
                   (SELECT count(*) FROM wallet_operations WHERE reference_id=w.id AND kind IN ('release','capture'))
                 FROM character_commands c JOIN character_placement_orders o ON o.operation_id=c.id
                 JOIN wallet_reservations w ON w.id=o.reservation_id
                 WHERE c.id=$1 AND c.state='TERMINAL'",
            ).bind(operation).fetch_one(&db.pool).await?;
            assert_eq!(raw, receipt);
            assert_eq!(
                (state.as_str(), disposition.as_str(), effects),
                if refund {
                    ("REFUSED", "released", 1)
                } else {
                    ("COMMITTED", "captured", 1)
                }
            );
            let mut tx = db.pool.begin().await?;
            assert_eq!(
                oteryn_wallet::outstanding_debt(&mut tx, payer).await?,
                if refund { 0 } else { 100 }
            );
            tx.commit().await?;
            db.close().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn order_expiry_cancels_at_twenty_four_hours_and_replays() -> TestResult {
        let db = Fixture::open().await?;
        let request = db.request().await?;
        let first = db.service.create_order(db.payer, &request).await?;
        let other_request = db.request().await?;
        let newer = db.service.create_order(db.payer, &other_request).await?;
        let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&db.pool)
            .await?;
        sqlx::query("UPDATE coin_purchase_orders SET created_at=CASE WHEN id=$1
                     THEN $3::timestamptz - interval '24 hours' ELSE $3::timestamptz - interval '24 hours' + interval '1 microsecond' END
                     WHERE id IN ($1,$2)")
            .bind(first.order_id).bind(newer.order_id).bind(now).execute(&db.pool).await?;
        let expiry =
            crate::order_expiry::OrderExpiry::configured(db.pool.clone(), |key| match key {
                "PORTAL_COIN_PURCHASES_ENABLED" => Some("true".into()),
                "OTERYN_ENV" => Some("testing".into()),
                "OTERYN_PUBLIC_ORIGIN" => Some("https://portal.example".into()),
                _ => None,
            })
            .ok_or("expiry fixture is disabled")?;

        assert_eq!(expiry.run_at(now).await?, 1);
        let cancelled = db.service.order(db.payer, request.request_id).await?;
        assert_eq!(cancelled.display_state(), "cancelled");
        assert_eq!(cancelled.code, crate::order_expiry::CANCELLED_CODE);
        assert_eq!(cancelled.checkout_url, None);
        assert_eq!(cancelled.revision, first.revision + 1);
        assert_eq!(
            db.service.order(db.payer, other_request.request_id).await?,
            newer
        );
        assert_eq!(expiry.run_at(now).await?, 0);
        assert_eq!(
            db.service.create_order(db.payer, &request).await?,
            cancelled
        );
        assert_eq!(
            db.service
                .sandbox_complete(db.payer, first.order_id, true)
                .await?,
            cancelled
        );
        let (state, audits): (String, i64) = sqlx::query_as(
            "SELECT i.state,(SELECT count(*) FROM audit_log WHERE action='coin_purchase.cancelled' AND target=$1::uuid::text)
             FROM payment_intents i JOIN coin_purchase_orders o ON o.payment_intent_id=i.id WHERE o.id=$1",
        ).bind(first.order_id).fetch_one(&db.pool).await?;
        assert_eq!((state.as_str(), audits), ("failed", 1));

        let row = db.service.find_order(db.payer, first.order_id).await?;
        let intent = db.service.ensure_intent_with_session(&row, None).await?;
        let late_payment = serde_json::to_vec(&PaymentEvent {
            event_id: "late-payment-after-expiry".into(),
            intent_id: intent.id,
            provider_reference: intent.provider_reference,
            amount: intent.amount,
            state: IntentState::Succeeded,
        })?;
        let signature = db.service.provider.sign(&late_payment)?;
        assert_eq!(
            db.service.webhook(&late_payment, &signature).await?,
            WebhookOutcome::Applied
        );
        assert_eq!(
            db.service.webhook(&late_payment, &signature).await?,
            WebhookOutcome::Replay
        );
        assert_eq!(
            db.service.order(db.payer, request.request_id).await?,
            cancelled
        );
        assert_eq!(db.service.balance(db.payer).await?.total_coins, 0);

        assert_eq!(
            expiry.run_at(now + time::Duration::microseconds(1)).await?,
            1
        );
        db.close().await
    }

    #[tokio::test]
    async fn postgres_refund_sandbox_recovery_settles_or_acknowledges_dead_jobs() -> TestResult {
        use crate::refund_policy::Dispatch;
        use oteryn_db::outbox::{self, Cleanup};

        for settled in [false, true] {
            let mut db = Fixture::open().await?;
            db.service.coin_maturity = true;
            let purchases = crate::coin_store::CoinPurchases::new(
                db.pool.clone(),
                db.service.settings.clone(),
                TestProvider::new(&[9; 32])?,
                Arc::new(Host(db.pool.clone())),
            )
            .with_test_maturity()
            .with_test_refunds("testing");
            let order = purchases
                .create_order(db.payer, &db.request().await?)
                .await?;
            purchases
                .sandbox_complete(db.payer, order.order_id, true)
                .await?;
            let key = Uuid::now_v7();
            assert!(
                purchases
                    .refund_order(db.payer, order.order_id, key, 101)
                    .await
                    .is_err()
            );
            let booking = purchases
                .refund_order(db.payer, order.order_id, key, 100)
                .await?;
            let dispatch = Dispatch::for_checkout(db.pool.clone(), "testing".into(), None);
            let job = outbox::claim(&db.pool, 1, 60).await?.remove(0);
            if settled {
                dispatch.deliver(&job).await?;
            }
            sqlx::query("UPDATE outbox SET state='dead',attempts=max_attempts,leased_until=NULL WHERE id=$1")
                .bind(job.id).execute(&db.pool).await?;
            let recovery = Dispatch::configured_recovery(db.pool.clone(), |key| match key {
                "OTERYN_ENV" => Some("testing".into()),
                "PORTAL_COIN_PURCHASES_ENABLED" => Some("true".into()),
                "OTERYN_PUBLIC_ORIGIN" => Some("https://portal.example".into()),
                _ => None,
            })
            .ok_or("sandbox refund recovery is not configured")?;
            recovery.clean().await?;
            recovery.clean().await?;
            let (job_state, order_state, receipts): (String, String, i64) = sqlx::query_as(
                "SELECT j.state,o.state,(SELECT count(*) FROM audit_log WHERE request_id=$3
                  AND action='coin_purchase.refund_dispatched')
                 FROM outbox j,coin_purchase_orders o WHERE j.id=$1 AND o.id=$2",
            )
            .bind(job.id)
            .bind(order.order_id)
            .bind(booking.request_id)
            .fetch_one(&db.pool)
            .await?;
            assert_eq!(
                (job_state.as_str(), order_state.as_str(), receipts),
                ("done", "refunded", 1)
            );
            db.close().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn postgres_sandbox_refund_acknowledges_settlement_from_final_lease() -> TestResult {
        use crate::refund_policy::Dispatch;
        use oteryn_db::outbox::{self, Cleanup};

        let mut db = Fixture::open().await?;
        db.service.coin_maturity = true;
        let purchases = crate::coin_store::CoinPurchases::new(
            db.pool.clone(),
            db.service.settings.clone(),
            TestProvider::new(&[9; 32])?,
            Arc::new(Host(db.pool.clone())),
        )
        .with_test_maturity()
        .with_test_refunds("testing");
        let order = purchases
            .create_order(db.payer, &db.request().await?)
            .await?;
        purchases
            .sandbox_complete(db.payer, order.order_id, true)
            .await?;
        let request = Uuid::now_v7();
        assert_eq!(
            purchases
                .refund_order(db.payer, order.order_id, request, 0)
                .await,
            Err(crate::refund_policy::Refusal::InvalidAmount)
        );
        purchases
            .refund_order(db.payer, order.order_id, request, 40)
            .await?;

        let job = outbox::claim(&db.pool, 1, 60).await?.remove(0);
        let dispatch = Dispatch::for_checkout(db.pool.clone(), "testing".into(), None);
        sqlx::query("UPDATE outbox SET max_attempts=attempts WHERE id=$1")
            .bind(job.id)
            .execute(&db.pool)
            .await?;
        dispatch.clean().await?;
        dispatch.deliver(&job).await?;
        dispatch.clean().await?;

        let status = async || -> Result<(String, i32, bool), sqlx::Error> {
            sqlx::query_as("SELECT state,attempts,leased_until IS NOT NULL FROM outbox WHERE id=$1")
                .bind(job.id)
                .fetch_one(&db.pool)
                .await
        };
        assert_eq!(status().await?, ("running".into(), job.attempts, true));
        sqlx::query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE id=$1")
            .bind(job.id)
            .execute(&db.pool)
            .await?;
        let other = Dispatch::for_checkout(db.pool.clone(), "preprod".into(), None);
        other.clean().await?;
        assert_eq!(status().await?, ("running".into(), job.attempts, true));

        dispatch.clean().await?;
        dispatch.clean().await?;
        assert_eq!(status().await?, ("done".into(), job.attempts, false));
        let dispositions: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE request_id=$1
             AND action='coin_purchase.refund_dispatched'",
        )
        .bind(request)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(dispositions, 1);
        db.close().await
    }

    #[tokio::test]
    async fn voluntary_refund_policy_counts_only_unspent_coins_from_the_purchase() -> TestResult {
        use crate::refund_policy::{Refusal as RefundRefusal, check_in};

        let mut db = Fixture::open().await?;
        db.service.coin_maturity = true;
        let (order, _, ledger) = db.paid_with_captured_service().await?;
        ledger
            .adjust(Uuid::now_v7(), db.payer, 500, db.payer, "unrelated coins")
            .await?;

        let mut tx = db.pool.begin().await?;
        check_in(&mut tx, db.payer, order.order_id, 40).await?;
        assert_eq!(
            check_in(&mut tx, db.payer, order.order_id, 41).await,
            Err(RefundRefusal::ExceedsUnspent { available: 40 })
        );
        assert_eq!(
            check_in(&mut tx, Uuid::now_v7(), order.order_id, 1).await,
            Err(RefundRefusal::UnavailablePurchase)
        );
        check_in(&mut tx, db.payer, order.order_id, 40).await?;
        tx.rollback().await?;
        db.close().await
    }

    #[tokio::test]
    async fn refund_after_full_reversal_restores_the_surplus_exactly_once() -> TestResult {
        let mut db = Fixture::open().await?;
        db.service.coin_maturity = true;
        let (order, capture, ledger) = db.paid_with_captured_service().await?;
        ledger
            .adjust(Uuid::now_v7(), db.payer, 60, db.payer, "earned test coins")
            .await?;
        db.chargeback(&order).await?;
        let refund = Uuid::now_v7();
        let mut tx = db.pool.begin().await?;
        let first = ledger
            .refund_in(&mut tx, refund, db.payer, capture, 60)
            .await?;
        let replay = ledger
            .refund_in(&mut tx, refund, db.payer, capture, 60)
            .await?;
        assert_eq!(first, replay);
        assert_eq!((first.available, first.pending), (60, 0));
        assert_eq!(oteryn_wallet::outstanding_debt(&mut tx, db.payer).await?, 0);
        tx.commit().await?;
        db.close().await
    }

    impl Fixture {
        async fn paid_with_captured_service(
            &self,
        ) -> TestResult<(CoinOrder, Uuid, Ledger<Host, Host, Host>)> {
            let request = self.request().await?;
            let order = self.service.create_order(self.payer, &request).await?;
            let paid = self
                .service
                .sandbox_complete(self.payer, order.order_id, true)
                .await?;
            assert_eq!(paid.state, OrderState::Paid);
            let ledger = Host(self.pool.clone()).ledger();
            let hold = Uuid::now_v7();
            let capture = Uuid::now_v7();
            let mut tx = self.pool.begin().await?;
            ledger.reserve_in(&mut tx, hold, self.payer, 60).await?;
            ledger
                .reconcile_reservation_in(&mut tx, capture, self.payer, hold, true)
                .await?;
            tx.commit().await?;
            Ok((order, capture, ledger))
        }

        async fn chargeback(&self, order: &CoinOrder) -> TestResult {
            let row = self.service.find_order(self.payer, order.order_id).await?;
            let intent = self.service.ensure_intent_with_session(&row, None).await?;
            let event = PaymentEvent {
                event_id: "cutover-chargeback".into(),
                intent_id: intent.id,
                provider_reference: intent.provider_reference,
                amount: intent.amount,
                state: IntentState::Chargeback,
            };
            let body = serde_json::to_vec(&event)?;
            let signature = self.service.provider.sign(&body)?;
            assert_eq!(
                self.service.webhook(&body, &signature).await?,
                WebhookOutcome::Applied
            );
            assert_eq!(
                self.service.webhook(&body, &signature).await?,
                WebhookOutcome::Replay
            );
            Ok(())
        }
    }

    #[tokio::test]
    async fn verified_reversal_recovers_available_coins_and_books_only_the_shortfall() -> TestResult
    {
        let mut db = Fixture::open().await?;
        db.service.coin_maturity = true;
        let (order, capture, ledger) = db.paid_with_captured_service().await?;
        db.chargeback(&order).await?;
        let debit: (i64, String) =
            sqlx::query_as("SELECT debited,outcome FROM coin_purchase_reversals WHERE order_id=$1")
                .bind(order.order_id)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(debit, (40, "held".into()));
        let mut tx = db.pool.begin().await?;
        assert_eq!(
            oteryn_wallet::outstanding_debt(&mut tx, db.payer).await?,
            60
        );
        assert_eq!(ledger.balance_in(&mut tx, db.payer).await?.available, 0);
        ledger
            .refund_in(&mut tx, Uuid::now_v7(), db.payer, capture, 60)
            .await?;
        assert_eq!(oteryn_wallet::outstanding_debt(&mut tx, db.payer).await?, 0);
        assert_eq!(ledger.balance_in(&mut tx, db.payer).await?.available, 0);
        tx.commit().await?;
        let debit_id: Uuid =
            sqlx::query_scalar("SELECT id FROM coin_purchase_reversals WHERE order_id=$1")
                .bind(order.order_id)
                .fetch_one(&db.pool)
                .await?;
        let names =
            oteryn_store::web::history_view::adjustments(&db.pool, db.payer, &[debit_id]).await?;
        assert_eq!(
            names.get(&debit_id).map(String::as_str),
            Some("payment_reversal")
        );
        let page = ledger
            .history(db.payer, oteryn_wallet::HistoryPage::default())
            .await?;
        assert!(
            page.iter()
                .any(|e| e.kind == "debt_settlement" && e.available_delta == -60)
        );
        db.close().await
    }
    #[tokio::test]
    async fn postgres_round_three_sandbox_link_follows_active_checkout_provider() -> TestResult {
        let fixture = Fixture::open().await?;
        let payer = fixture.payer;
        let request = fixture.request().await?;
        let sandbox = &fixture.service;
        let order = sandbox.create_order(payer, &request).await?;
        let url = order.checkout_url.ok_or("missing sandbox checkout link")?;
        assert_eq!(
            sandbox.checkout(payer, order.order_id).await?.checkout_url,
            Some(url.clone())
        );
        assert_eq!(
            sandbox.order(payer, request.request_id).await?.checkout_url,
            Some(url)
        );

        let mut settings = sandbox.settings.clone();
        settings.environment = "stripe:testing".into();
        let stripe = CoinPurchases::with_provider(
            fixture.pool.clone(),
            settings,
            CoinProvider::Stripe(crate::stripe::tests::provider_for_offer_fixture(
                fixture.pool.clone(),
            )),
            sandbox.host.clone(),
        )
        .with_test_maturity();
        let status = stripe.order(payer, request.request_id).await?;
        assert_eq!(status.order_id, order.order_id);
        assert_eq!(status.checkout_url, None);
        assert_eq!(stripe.create_order(payer, &request).await?, status);
        assert!(matches!(
            stripe.checkout(payer, order.order_id).await,
            Err(CoinError::Unavailable)
        ));
        let other_payer = Uuid::now_v7();
        assert!(matches!(
            stripe.order(other_payer, request.request_id).await,
            Err(CoinError::NotFound)
        ));
        assert!(matches!(
            stripe.checkout(other_payer, order.order_id).await,
            Err(CoinError::NotFound)
        ));
        fixture.close().await
    }

    #[tokio::test]
    async fn postgres_round_two_stripe_requires_maturity_before_issuing_offers() -> TestResult {
        let fixture = Fixture::open().await?;
        let provider = crate::stripe::tests::provider_for_offer_fixture(fixture.pool.clone());
        let mut settings = fixture.service.settings.clone();
        settings.environment = "stripe:testing".into();
        settings.packages[0].price.currency = "PLN".into();
        let payer = fixture.payer;
        let mut stripe = CoinPurchases::with_provider(
            fixture.pool.clone(),
            settings,
            CoinProvider::Stripe(provider),
            fixture.service.host.clone(),
        );
        stripe.coin_maturity = true;
        let catalogue = stripe.catalogue(payer, None).await?;
        let package = catalogue.packages.first().ok_or("missing Stripe package")?;
        let request = CoinOrderRequest {
            request_id: Uuid::now_v7(),
            package_id: package.id,
            quote_id: package.quote_id,
            character_id: None,
        };
        let existing = stripe.create_order(payer, &request).await?;
        let next = stripe.catalogue(payer, None).await?;
        let quote = next
            .packages
            .first()
            .ok_or("missing next Stripe quote")?
            .quote_id;
        let fresh = CoinOrderRequest {
            request_id: Uuid::now_v7(),
            quote_id: quote,
            ..request
        };
        stripe.coin_maturity = false;
        assert!(matches!(
            stripe.catalogue(payer, None).await,
            Err(CoinError::Unavailable)
        ));
        assert!(matches!(
            stripe.create_order(payer, &fresh).await,
            Err(CoinError::Unavailable)
        ));
        assert!(matches!(
            stripe.order(Uuid::now_v7(), request.request_id).await,
            Err(CoinError::NotFound)
        ));
        assert_eq!(
            stripe.order(payer, request.request_id).await?.order_id,
            existing.order_id
        );
        assert_eq!(
            stripe.create_order(payer, &request).await?.order_id,
            existing.order_id
        );
        assert!(
            stripe
                .order(payer, request.request_id)
                .await?
                .checkout_url
                .is_none()
        );
        assert!(
            stripe
                .create_order(payer, &request)
                .await?
                .checkout_url
                .is_none()
        );
        let unconsumed: bool =
            sqlx::query_scalar("SELECT consumed_at IS NULL FROM coin_purchase_quotes WHERE id=$1")
                .bind(quote)
                .fetch_one(&fixture.pool)
                .await?;
        assert!(unconsumed);
        stripe.coin_maturity = true;
        stripe.create_order(payer, &fresh).await?;
        fixture.close().await
    }
}
