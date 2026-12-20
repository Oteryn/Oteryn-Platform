//! Composition of native coin purchases (OTERYN_COIN_PURCHASE_V1):
//! `game:account-services` OAuth tokens name the payer, the LCFA projection
//! checks character ownership (as `GET /api/v1/game-auth/native-characters`
//! does) and the wallet ledger credits the one coin balance through the top-up
//! adjustment; a refund or chargeback debits it back through a keyed reversal
//! adjustment that never goes below zero. Off unless
//! `PORTAL_COIN_PURCHASES_ENABLED=true` with `OTERYN_ENV` testing or preprod;
//! the sandbox HMAC key is generated per process. Stripe has its own opt-in.
use axum::Router;
use oteryn_characters::{lcfa, overview};
use oteryn_gameauth::oauth;
use oteryn_payments::{
    TestProvider,
    coin::CoinSettings,
    coin_http,
    coin_store::{
        CoinError, CoinHost, CoinPurchases, Debit, HostFuture, Ownership, WalletSnapshot,
    },
    provider_webhook,
    stripe::StripeProvider,
};
use oteryn_wallet::{self as wallet, AdjustmentKind, Ledger, Refusal, WalletFlags};
use serde_json::json;
use sqlx::{Acquire, PgConnection, PgPool, Postgres, Transaction};
use std::sync::Arc;
use uuid::Uuid;

use crate::wallet_topup::Policy;

/// Whether this portal instance serves hosted checkout. A sign-in finishing on
/// an instance without it does not return to a saved checkout page.
#[derive(Clone, Copy, Default)]
pub(crate) struct CheckoutAvailability(pub bool);

impl<S: Sync> axum::extract::FromRequestParts<S> for CheckoutAvailability {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(parts.extensions.get::<Self>().copied().unwrap_or_default())
    }
}

pub fn configured_router(pool: PgPool) -> (Router, CheckoutAvailability) {
    let host = Host {
        pool: pool.clone(),
        oauth: oauth::Config::from_env(),
        projection: FencedProjection::new(pool.clone(), overview::configured_projection()),
    };
    configured_router_with(pool, |key| std::env::var(key).ok(), Arc::new(host))
}

fn configured_router_with(
    pool: PgPool,
    lookup: impl Fn(&str) -> Option<String>,
    host: Arc<dyn CoinHost>,
) -> (Router, CheckoutAvailability) {
    let settings = CoinSettings::from_lookup(&lookup);
    let sandbox_enabled = settings.enabled;
    let sandbox = if sandbox_enabled {
        sandbox_provider().map(|provider| {
            let coins = Arc::new(CoinPurchases::new(
                pool.clone(),
                settings,
                provider.clone(),
                host.clone(),
            ));
            (coins, provider)
        })
    } else {
        None
    };
    // Sale selection and settlement have independent configuration.
    let stripe = StripeProvider::configured_coin_purchases(pool.clone(), &lookup)
        .or_else(|| StripeProvider::configured_settlement(pool.clone(), &lookup))
        .map(|(settings, provider)| {
            let coins = Arc::new(CoinPurchases::with_stripe(
                pool.clone(),
                settings,
                provider.clone(),
                host,
            ));
            (coins, provider)
        });
    let purchases = if sandbox_enabled {
        sandbox.as_ref().map(|(coins, _)| coins.clone())
    } else {
        stripe.as_ref().map(|(coins, _)| coins.clone())
    };
    let availability = CheckoutAvailability(purchases.is_some());
    let webhook =
        provider_webhook::configured_router_with_stripe(pool.clone(), sandbox, stripe, lookup);
    (
        checkout_routes(pool, purchases).merge(webhook),
        availability,
    )
}

fn checkout_routes(pool: PgPool, service: Option<Arc<CoinPurchases>>) -> Router {
    let history = oteryn_payments::account::configured_router(pool.clone());
    coin_http::router_with_account(pool, service, history)
}

/// A fresh random signing key; only this process can sign sandbox events.
fn sandbox_provider() -> Option<TestProvider> {
    let mut key = [0_u8; 32];
    rustls::crypto::aws_lc_rs::default_provider()
        .secure_random
        .fill(&mut key)
        .ok()?;
    TestProvider::new(&key).ok()
}

#[derive(Debug, Clone)]
pub(crate) struct Host<P> {
    pub(crate) pool: PgPool,
    pub(crate) oauth: oauth::Config,
    pub(crate) projection: P,
}
impl<P> Host<P> {
    fn ledger(&self) -> Ledger<Policy, Policy, Policy> {
        Ledger::new(
            self.pool.clone(),
            WalletFlags { enabled: true },
            Policy,
            Policy,
            Policy,
        )
    }
}
impl<P: PurchaseProjection> CoinHost for Host<P> {
    fn payer<'a>(&'a self, bearer: &'a str) -> HostFuture<'a, Result<Uuid, CoinError>> {
        Box::pin(async move {
            match oauth::verify_account_services(&self.pool, &self.oauth, bearer).await {
                Ok(account) => Ok(account),
                Err(oauth::Error::Unavailable | oauth::Error::Disabled) => {
                    Err(CoinError::Unavailable)
                }
                Err(_) => Err(CoinError::Unauthorized),
            }
        })
    }
    fn ownership(&self, payer: Uuid, character: Uuid) -> HostFuture<'_, Ownership> {
        Box::pin(async move {
            let Ok(account) = lcfa::AccountId::parse(&payer.to_string()) else {
                return Ownership::Unavailable;
            };
            let now = time::OffsetDateTime::now_utc().unix_timestamp();
            match self.projection.reader().list_characters(account, now).await {
                Ok(view) => match view.state {
                    lcfa::ReadState::Ready
                        if view
                            .characters
                            .iter()
                            .any(|c| c.character_id.as_uuid() == character) =>
                    {
                        Ownership::Owned
                    }
                    lcfa::ReadState::Ready | lcfa::ReadState::Missing | lcfa::ReadState::Denied => {
                        Ownership::NotOwned
                    }
                    _ => Ownership::Unavailable,
                },
                Err(_) => Ownership::Unavailable,
            }
        })
    }
    fn ownership_in<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        payer: Uuid,
        character: Uuid,
    ) -> HostFuture<'a, Ownership> {
        self.projection.ownership_in(connection, payer, character)
    }
    fn restriction_in<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        payer: Uuid,
    ) -> HostFuture<'a, Result<Option<String>, CoinError>> {
        Box::pin(async move {
            // Serializes restriction/closure against order creation and delivery.
            // Every restriction state the identity domain has: account status,
            // unverified email, the email-change security lock, a pending account
            // termination (erasure), an effective restriction or suspension
            // sanction, a sanction of unknown category or status and an effective
            // typed ban (the Store buyer gate and game-access guard refuse the
            // same states). A missing account is restricted.
            // Lock first, then obtain a fresh READ COMMITTED statement snapshot.
            sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
                .bind(payer)
                .fetch_optional(&mut *connection)
                .await?;
            let reason: Option<Option<String>> = sqlx::query_scalar(
                "SELECT account_value_restriction(a.id) FROM accounts a WHERE a.id=$1 FOR SHARE OF a",
            )
            .bind(payer)
            .fetch_optional(connection)
            .await?;
            Ok(reason.unwrap_or_else(|| Some("account_missing".to_owned())))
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
            // Use the same account lock as every wallet mutation, retaining it
            // through adjust_in and the caller's commit.
            sqlx::query(
                "INSERT INTO wallet_accounts (account_id) VALUES ($1) ON CONFLICT DO NOTHING",
            )
            .bind(payer)
            .execute(&mut **tx)
            .await?;
            sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
                .bind(payer)
                .fetch_one(&mut **tx)
                .await?;
            // Payments may hold the order and commit after a refusal. Keep the
            // operation, gross credit and debt effects inside a savepoint so a
            // final-balance refusal cannot leak any of them into that commit.
            let mut attempt = (&mut **tx).begin().await?;
            let credited = self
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
            match credited {
                Ok(_) => {
                    attempt.commit().await?;
                    Ok(())
                }
                Err(error) => {
                    attempt.rollback().await?;
                    Err(match error {
                        wallet::Error::Refused(wallet::Refusal::Overflow) => CoinError::Conflict,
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
            if coins <= 0 {
                return Err(CoinError::Invalid);
            }
            // A savepoint: an insufficient balance rolls back only this attempt
            // (its operation claim must not survive), so the caller can hold
            // the order instead of failing the verified event.
            let mut attempt = (&mut **tx).begin().await?;
            let debited = Ledger::new(
                self.pool.clone(),
                WalletFlags { enabled: true },
                Reversal,
                Reversal,
                Reversal,
            )
            .adjust_in(
                &mut attempt,
                key,
                payer,
                -coins,
                payer,
                &format!("coin-purchase-reversal:{key}"),
            )
            .await;
            match debited {
                Ok(_) => {
                    attempt.commit().await?;
                    Ok(Debit::Debited)
                }
                Err(wallet::Error::Refused(Refusal::InsufficientFunds)) => {
                    attempt.rollback().await?;
                    Ok(Debit::Insufficient)
                }
                Err(_) => Err(CoinError::Unavailable),
            }
        })
    }
    fn wallet(&self, payer: Uuid) -> HostFuture<'_, Result<WalletSnapshot, CoinError>> {
        Box::pin(async move {
            let mut tx = self.pool.begin().await?;
            let (balance, revision) = self
                .ledger()
                .snapshot_in(&mut tx, payer)
                .await
                .map_err(|_| CoinError::Unavailable)?;
            tx.commit().await?;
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

// Keep the configured LCFA policy alongside its reader. The crate exposes a
// pool-backed read, so the purchase adapter rechecks the same evidence locally
// on the purchase connection while retaining the restore and feed locks through commit.
trait PurchaseProjection: Send + Sync {
    fn reader(&self) -> &lcfa::Projection;
    fn ownership_in<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        payer: Uuid,
        character: Uuid,
    ) -> HostFuture<'a, Ownership>;
}

#[derive(Debug, Clone)]
struct FencedProjection {
    reader: lcfa::Projection,
    settings: lcfa::Settings,
}

impl FencedProjection {
    fn new(pool: PgPool, settings: lcfa::Settings) -> Self {
        Self {
            reader: lcfa::Projection::new(
                pool.clone(),
                settings.clone(),
                Arc::new(overview::Accounts(pool)),
            ),
            settings,
        }
    }

    async fn locked_ownership(
        &self,
        connection: &mut PgConnection,
        payer: Uuid,
        character: Uuid,
    ) -> Result<Ownership, sqlx::Error> {
        // The quote or order transaction holds the Character Authority issuance fence.
        // Restore takes this row exclusively before reopening transfers. Defer
        // while a restore is active to avoid waiting with other locks held.
        sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE NOWAIT")
            .fetch_one(&mut *connection)
            .await?;
        // LCFA publication and epoch changes lock this row exclusively. Read
        // freshness and the snapshot in a new statement after any lock wait.
        sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR SHARE")
            .fetch_one(&mut *connection)
            .await?;
        let evidence: Option<(bool, Option<bool>, bool, bool)> = sqlx::query_as(
            "SELECT coalesce(f.highest_epoch=f.watermark_epoch AND f.source_authority=$3
                       AND f.complete_through<=t.seconds+$4
                       AND t.seconds-f.complete_through+$4<=$5, false),
                    NOT s.invalid AND s.projection_epoch=f.highest_epoch AND s.source_authority=$3,
                    EXISTS (SELECT FROM account_characters WHERE account_id=$1 AND character_id=$2)
                    AND (last_transfer.target_account_id IS NULL
                         OR (last_transfer.target_account_id=$1
                             AND ((s.projection_epoch::numeric,s.projection_revision::numeric)
                                  >= (last_transfer.epoch,last_transfer.revision)) IS TRUE)),
                    EXISTS (
                        SELECT FROM character_commands
                        WHERE command='TransferCharacterOwnership' AND state='PENDING'
                          AND binding_json::jsonb->>'character_id'=$2::uuid::text
                    )
             FROM account_character_feed f
             LEFT JOIN account_character_snapshots s ON s.account_id=$1
             LEFT JOIN LATERAL (
                 SELECT target_account_id,
                        (receipt_json::jsonb->>'projection_epoch')::numeric AS epoch,
                        (receipt_json::jsonb->>'to_projection_revision')::numeric AS revision
                 FROM character_commands
                 WHERE command='TransferCharacterOwnership' AND state='TERMINAL'
                   AND binding_json::jsonb->>'character_id'=$2::uuid::text
                   AND receipt_json::jsonb->>'outcome'='COMMITTED'
                 ORDER BY (receipt_json::jsonb->>'recovery_generation')::numeric DESC,
                          (receipt_json::jsonb->>'character_revision')::numeric DESC
                 LIMIT 1
             ) last_transfer ON true
             CROSS JOIN (SELECT floor(extract(epoch FROM clock_timestamp()))::bigint AS seconds) t
             WHERE f.id=1",
        )
        .bind(payer)
        .bind(character)
        .bind(&self.settings.source_authority)
        .bind(i64::from(self.settings.clock_uncertainty_seconds))
        .bind(i64::from(self.settings.freshness_seconds))
        .fetch_optional(connection)
        .await?;
        Ok(match evidence {
            Some((true, Some(true), true, false)) => Ownership::Owned,
            Some((true, Some(true), false, false) | (true, None, _, false)) => Ownership::NotOwned,
            _ => Ownership::Unavailable,
        })
    }
}

impl PurchaseProjection for FencedProjection {
    fn reader(&self) -> &lcfa::Projection {
        &self.reader
    }

    fn ownership_in<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        payer: Uuid,
        character: Uuid,
    ) -> HostFuture<'a, Ownership> {
        Box::pin(async move {
            self.locked_ownership(connection, payer, character)
                .await
                .unwrap_or(Ownership::Unavailable)
        })
    }
}

/// Legacy wallet-only fixtures have no configured projection fence.
#[cfg(test)]
impl PurchaseProjection for lcfa::Projection {
    fn reader(&self) -> &lcfa::Projection {
        self
    }

    fn ownership_in<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: Uuid,
        _: Uuid,
    ) -> HostFuture<'a, Ownership> {
        Box::pin(async { Ownership::Unavailable })
    }
}

/// Wallet policy of a purchase reversal only. A debit that returns paid coins
/// applies whatever the payer's restrictions (a banned or closing account still
/// owes them) and takes no account lock; a missing account is refused. The
/// audit hook accepts only the reversal shape and appends its balances.
#[derive(Debug, Clone, Copy)]
struct Reversal;
impl wallet::AccountStateReader for Reversal {
    async fn state(&self, conn: &mut PgConnection, account: Uuid) -> wallet::AccountState {
        match sqlx::query_scalar::<_, bool>("SELECT true FROM accounts WHERE id=$1")
            .bind(account)
            .fetch_optional(conn)
            .await
        {
            Ok(Some(true)) => wallet::AccountState::Active,
            _ => wallet::AccountState::Unknown,
        }
    }
}
impl wallet::TransferBlockCheck for Reversal {
    async fn permission(&self, _: &mut PgConnection, _: Uuid) -> wallet::TransferPermission {
        wallet::TransferPermission::Unknown
    }
}
impl wallet::AuditHook for Reversal {
    async fn adjustment(&self, conn: &mut PgConnection, event: &wallet::AdjustmentAudit) -> bool {
        if event.amount >= 0
            || event.actor_id != event.account_id
            || event.reason != format!("coin-purchase-reversal:{}", event.operation_id)
        {
            return false;
        }
        sqlx::query("INSERT INTO audit_log(actor,action,target,before,after,request_id) VALUES(NULL,'wallet.coin_purchase_reversal.debited',$1,$2,$3,$4)")
            .bind(event.account_id.to_string())
            .bind(json!({"available":event.before.available,"reserved":event.before.reserved}))
            .bind(json!({"available":event.after.available,"reserved":event.after.reserved,"coins":event.amount}))
            .bind(event.operation_id).execute(conn).await.is_ok()
    }
}

#[cfg(test)]
#[path = "coin_purchases_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "coin_ceiling_tests.rs"]
mod ceiling_tests;

/// Native coin and Store intents use the same Platform OAuth and MFA authority.
#[derive(Clone)]
pub(crate) struct NativeIntentAuth {
    pool: PgPool,
    oauth: oauth::Config,
}

impl NativeIntentAuth {
    pub(crate) fn new(pool: PgPool, oauth: oauth::Config) -> Self {
        Self { pool, oauth }
    }
}

impl oteryn_wallet::native_intent::Authenticator for NativeIntentAuth {
    async fn session(&self, bearer: &str) -> Option<oteryn_wallet::native_intent::Session> {
        let (account, family) =
            oauth::verify_account_services_session(&self.pool, &self.oauth, bearer)
                .await
                .ok()?;
        Some(oteryn_wallet::native_intent::Session { account, family })
    }

    async fn verify_totp(
        &self,
        db: &mut sqlx::PgConnection,
        actor: uuid::Uuid,
        code: &str,
    ) -> Result<bool, sqlx::Error> {
        oteryn_identity::mfa::Mfa::configured(self.pool.clone())?
            .verify_totp_in_connection(db, actor, code)
            .await
    }
}

pub(crate) fn configured_intent_router(pool: PgPool) -> Router {
    let identities = oteryn_wallet::wire::identities(std::env::vars().collect());
    intent_router(
        pool,
        oteryn_wallet::native_intent::enabled() && identities.is_ok(),
        identities.unwrap_or_default(),
        oauth::Config::from_env(),
    )
}

pub(crate) fn intent_router(
    pool: PgPool,
    enabled: bool,
    identities: oteryn_internal_api::guard::IdentityMap,
    oauth: oauth::Config,
) -> Router {
    let auth = NativeIntentAuth::new(pool.clone(), oauth);
    oteryn_wallet::native_intent::coin_issuer(pool, enabled, identities, auth)
}
