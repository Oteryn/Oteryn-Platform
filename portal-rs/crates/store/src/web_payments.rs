//! Binary composition for the T31 adapter. Kept outside the store crate module
//! graph because payments already uses store for account premium projections.
use std::{future::Future, pin::Pin, sync::Arc};

use oteryn_payments::{AccountReader, AccountState, Amount, PaymentFlags, Payments, TestProvider};
use oteryn_store::web::{Error, Package, TopUps};
use oteryn_web::session::BrowserSession;
use sqlx::{PgPool, Row};
use uuid::Uuid;

pub(crate) struct Accounts(pub(crate) PgPool);
impl AccountReader for Accounts {
    async fn state_in(
        &self,
        connection: &mut sqlx::PgConnection,
        id: Uuid,
    ) -> Result<AccountState, oteryn_payments::Error> {
        Ok(if oteryn_wallet::value_eligible_in(connection, id).await? {
            AccountState::Active
        } else {
            AccountState::Restricted
        })
    }
    async fn refund_state_in(
        &self,
        connection: &mut sqlx::PgConnection,
        id: Uuid,
    ) -> Result<AccountState, oteryn_payments::Error> {
        // Retain the browser refund identity rules independently of restrictions
        // on acquiring new value. Delivered checkouts are fenced by Payments.
        let active: Option<bool> = sqlx::query_scalar("SELECT status='active' AND email_verified_at IS NOT NULL FROM accounts WHERE id=$1 FOR SHARE")
            .bind(id).fetch_optional(connection).await?;
        Ok(match active {
            Some(true) => AccountState::Active,
            Some(false) => AccountState::Restricted,
            None => AccountState::Unknown,
        })
    }

    async fn state(&self, id: Uuid) -> Result<AccountState, oteryn_payments::Error> {
        let mut tx = self.0.begin().await?;
        sqlx::query(
            "SELECT set_config('lock_timeout','1s',true),set_config('statement_timeout','2500ms',true)",
        )
        .execute(&mut *tx)
        .await?;
        let allowed = oteryn_wallet::value_eligible_in(&mut tx, id).await?;
        tx.commit().await?;
        Ok(if allowed {
            AccountState::Active
        } else {
            AccountState::Restricted
        })
    }
}

struct PaymentTopUps {
    pool: PgPool,
    payments: Payments<TestProvider, Accounts>,
    packages: Vec<Package>,
    signer: TestProvider,
}

impl PaymentTopUps {
    async fn reserve_legacy_intent(
        &self,
        account: Uuid,
        operation: Uuid,
        package_key: &str,
        session: Option<&BrowserSession>,
    ) -> Result<Option<Uuid>, Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Unavailable)?;
        oteryn_db::mutation_budget(&mut tx)
            .await
            .map_err(|_| Error::Unavailable)?;
        // The old flow committed the claim before creating the intent. The
        // local TestProvider holds no remote state, so an unattributed intent
        // with matching terms is the evidence that can make recovery ambiguous.
        let reserved = sqlx::query_scalar(
            "UPDATE store_web_topups AS claim
             SET intended_payment_intent_id = $4, updated_at = now()
             WHERE claim.operation_id = $1 AND claim.account_id = $2 AND claim.package_key = $3
               AND claim.payment_intent_id IS NULL AND claim.intended_payment_intent_id IS NULL
               AND NOT EXISTS (
                   SELECT 1 FROM payment_intents AS intent
                   WHERE intent.account_id = claim.account_id AND intent.provider = 'test'
                     AND intent.amount = claim.minor_units AND intent.currency = claim.currency
                     AND intent.created_at >= claim.created_at
                     AND NOT EXISTS (
                         SELECT 1 FROM store_web_topups AS bound
                         WHERE bound.payment_intent_id = intent.id
                            OR bound.intended_payment_intent_id = intent.id
                     )
                     AND NOT EXISTS (
                         SELECT 1 FROM coin_purchase_orders AS bound
                         WHERE bound.payment_intent_id = intent.id
                     )
               )
             RETURNING intended_payment_intent_id",
        )
        .bind(operation)
        .bind(account)
        .bind(package_key)
        .bind(Uuid::now_v7())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Unavailable)?;
        // An exact retry may have won the reservation while this UPDATE waited.
        let reserved = match reserved {
            Some(id) => Some(id),
            None => sqlx::query_scalar(
                "SELECT intended_payment_intent_id FROM store_web_topups
                     WHERE operation_id = $1 AND account_id = $2 AND package_key = $3
                       AND intended_payment_intent_id IS NOT NULL",
            )
            .bind(operation)
            .bind(account)
            .bind(package_key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| Error::Unavailable)?,
        };
        commit_top_up(tx, session).await?;
        Ok(reserved)
    }
}

async fn commit_top_up(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    session: Option<&BrowserSession>,
) -> Result<(), Error> {
    if let Some(session) = session
        && !session
            .live_in(&mut tx)
            .await
            .map_err(|_| Error::Unavailable)?
    {
        tx.rollback().await.map_err(|_| Error::Unavailable)?;
        return Err(Error::Denied);
    }
    tx.commit().await.map_err(|_| Error::Unavailable)
}

impl TopUps for PaymentTopUps {
    fn test_checkout(&self) -> bool {
        true
    }
    fn checkout(
        &self,
        account: Uuid,
        id: Uuid,
        action: Option<String>,
    ) -> oteryn_store::web::FutureResult<'_, Option<oteryn_store::web::Checkout>> {
        Box::pin(async move {
            let row = sqlx::query("SELECT package_key,coins,minor_units,currency FROM store_web_topups WHERE payment_intent_id=$1 AND account_id=$2")
                .bind(id).bind(account).fetch_optional(&self.pool).await.map_err(|_| Error::Unavailable)?;
            let Some(row) = row else {
                return Ok(None);
            };
            let mut intent = self
                .payments
                .checkout_status(id, account)
                .await
                .map_err(|_| Error::Unavailable)?;
            if intent.account_id != account {
                return Ok(None);
            }
            use oteryn_payments::{IntentState, PaymentEvent};
            let coins = row.try_get("coins").map_err(|_| Error::Unavailable)?;
            if let Some(action) = action {
                let state = match action.as_str() {
                    "pay" => IntentState::Succeeded,
                    "reject" | "cancel" => IntentState::Failed,
                    _ => return Err(Error::Invalid),
                };
                if matches!(intent.state, IntentState::Created | IntentState::Pending) {
                    // Pending intents may predate package validation.
                    if state == IntentState::Succeeded
                        && !(1..=oteryn_wallet::MAX_BALANCE).contains(&coins)
                    {
                        return Err(Error::Invalid);
                    }
                    // Stable event IDs deduplicate identical decisions; the payment
                    // row lock serializes competing terminal transitions.
                    let event = PaymentEvent {
                        event_id: format!(
                            "checkout:{id}:{}",
                            if state == IntentState::Succeeded {
                                "paid"
                            } else {
                                "failed"
                            }
                        ),
                        intent_id: id,
                        provider_reference: intent.provider_reference.clone(),
                        amount: intent.amount.clone(),
                        state,
                    };
                    let body = serde_json::to_vec(&event).map_err(|_| Error::Unavailable)?;
                    let signature = self.signer.sign(&body).map_err(|_| Error::Unavailable)?;
                    let outcome = self.payments.webhook(&body, &signature).await;
                    intent = self
                        .payments
                        .checkout_status(id, account)
                        .await
                        .map_err(|_| Error::Unavailable)?;
                    if outcome.is_err()
                        && matches!(intent.state, IntentState::Created | IntentState::Pending)
                    {
                        return Err(
                            if matches!(outcome, Err(oteryn_payments::Error::InvalidInput)) {
                                Error::Invalid
                            } else {
                                Error::Unavailable
                            },
                        );
                    }
                } else if state == IntentState::Succeeded
                    && intent.state == IntentState::Succeeded
                    && sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS(SELECT FROM outbox WHERE kind='wallet.top_up'
                         AND idempotency_key=$1 AND state='dead')",
                    )
                    .bind(id.to_string())
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|_| Error::Unavailable)?
                {
                    self.payments
                        .retry_browser_top_up(id, account)
                        .await
                        .map_err(|_| Error::Unavailable)?;
                }
                // A terminal decision may have won before this request or while
                // its signed event waited for the payment intent lock.
                let conflicts = match intent.state {
                    IntentState::Created | IntentState::Pending => false,
                    IntentState::Failed => state != IntentState::Failed,
                    IntentState::Succeeded | IntentState::Refunded | IntentState::Chargeback => {
                        state != IntentState::Succeeded
                    }
                };
                if conflicts {
                    return Err(Error::Conflict);
                }
            }
            let (credited, dead) = if intent.state == IntentState::Succeeded {
                sqlx::query_as::<_, (bool, bool)>("SELECT
                    EXISTS(SELECT FROM wallet_operations WHERE id=$1 AND account_id=$2 AND kind='top_up'),
                    EXISTS(SELECT FROM outbox WHERE kind='wallet.top_up' AND idempotency_key=$3 AND state='dead')")
                    .bind(id).bind(account).bind(id.to_string()).fetch_one(&self.pool).await.map_err(|_| Error::Unavailable)?
            } else {
                (false, false)
            };
            Ok(Some(oteryn_store::web::Checkout {
                package: Package {
                    key: row.try_get("package_key").map_err(|_| Error::Unavailable)?,
                    coins,
                    minor_units: row.try_get("minor_units").map_err(|_| Error::Unavailable)?,
                    currency: row.try_get("currency").map_err(|_| Error::Unavailable)?,
                },
                pending: matches!(intent.state, IntentState::Created | IntentState::Pending),
                retry_delivery: dead && !credited,
                // The legacy test checkout credits eligible coins. Held native
                // purchases use the separate coin-purchase provider flow.
                transferability: oteryn_store::web::CheckoutTransferability::Immediate,
                status: match intent.state {
                    IntentState::Created | IntentState::Pending => "checkout-pending",
                    IntentState::Succeeded if credited => "checkout-credited",
                    IntentState::Succeeded => "checkout-succeeded",
                    IntentState::Failed => "checkout-failed",
                    IntentState::Refunded => "checkout-refunded",
                    IntentState::Chargeback => "checkout-chargeback",
                }
                .into(),
            }))
        })
    }

    fn packages(&self) -> Vec<Package> {
        self.packages.clone()
    }
    fn create(
        &self,
        account: Uuid,
        operation: Uuid,
        key: String,
    ) -> Pin<Box<dyn Future<Output = Result<Uuid, Error>> + Send + '_>> {
        self.create_for_session(account, operation, key, None)
    }

    fn create_for_session<'a>(
        &'a self,
        account: Uuid,
        operation: Uuid,
        key: String,
        session: Option<&'a BrowserSession>,
    ) -> oteryn_store::web::FutureResult<'a, Uuid> {
        Box::pin(async move {
            if operation.get_version_num() != 7 || operation.get_variant() != uuid::Variant::RFC4122
            {
                return Err(Error::Invalid);
            }
            // Resolve durable browser operations before consulting mutable packages.
            let prior = sqlx::query(
                "SELECT account_id,package_key FROM store_web_topups WHERE operation_id=$1",
            )
            .bind(operation)
            .fetch_optional(&self.pool)
            .await
            .map_err(|_| Error::Unavailable)?;
            if prior.is_none() {
                let p = self
                    .packages
                    .iter()
                    .find(|p| p.key == key)
                    .ok_or(Error::Invalid)?;
                // Reserve the provider key atomically with the commercial terms.
                // Never delete uncertain claims: ensure_intent resumes this key.
                let mut tx = self.pool.begin().await.map_err(|_| Error::Unavailable)?;
                oteryn_db::mutation_budget(&mut tx)
                    .await
                    .map_err(|_| Error::Unavailable)?;
                sqlx::query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,intended_payment_intent_id) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(operation_id) DO NOTHING")
                    .bind(operation).bind(account).bind(&p.key).bind(p.coins).bind(p.minor_units).bind(&p.currency).bind(Uuid::now_v7()).execute(&mut *tx).await.map_err(|_| Error::Unavailable)?;
                commit_top_up(tx, session).await?;
            }
            let row = sqlx::query("SELECT account_id,package_key,minor_units,currency,payment_intent_id,intended_payment_intent_id FROM store_web_topups WHERE operation_id=$1")
                .bind(operation).fetch_one(&self.pool).await.map_err(|_| Error::Unavailable)?;
            if row
                .try_get::<Uuid, _>("account_id")
                .map_err(|_| Error::Unavailable)?
                != account
                || row
                    .try_get::<String, _>("package_key")
                    .map_err(|_| Error::Unavailable)?
                    != key
            {
                return Err(Error::Conflict);
            }
            if let Some(id) = row
                .try_get::<Option<Uuid>, _>("payment_intent_id")
                .map_err(|_| Error::Unavailable)?
            {
                return Ok(id);
            }
            let reserved = row
                .try_get::<Option<Uuid>, _>("intended_payment_intent_id")
                .map_err(|_| Error::Unavailable)?;
            let id = match reserved {
                Some(id) => id,
                None => self
                    .reserve_legacy_intent(account, operation, &key, session)
                    .await?
                    .ok_or(Error::Unavailable)?,
            };
            let intent = self
                .payments
                .ensure_intent_for_session(
                    id,
                    account,
                    Amount {
                        minor_units: row.try_get("minor_units").map_err(|_| Error::Unavailable)?,
                        currency: row.try_get("currency").map_err(|_| Error::Unavailable)?,
                    },
                    session,
                )
                .await
                .map_err(|error| match error {
                    oteryn_payments::Error::SessionExpired => Error::Denied,
                    _ => Error::Unavailable,
                })?;
            // New intents publish their link in the same transaction. Only a
            // recovered intent from the old flow needs the separate link write.
            let linked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM store_web_topups WHERE operation_id=$1 AND payment_intent_id=$2)")
                .bind(operation).bind(intent.id).fetch_one(&self.pool).await.map_err(|_| Error::Unavailable)?;
            if linked {
                return Ok(intent.id);
            }
            let mut tx = self.pool.begin().await.map_err(|_| Error::Unavailable)?;
            oteryn_db::mutation_budget(&mut tx)
                .await
                .map_err(|_| Error::Unavailable)?;
            let updated = sqlx::query("UPDATE store_web_topups SET payment_intent_id=$2, updated_at=now() WHERE operation_id=$1 AND (payment_intent_id IS NULL OR payment_intent_id=$2)")
                .bind(operation).bind(intent.id).execute(&mut *tx).await.map_err(|_| Error::Unavailable)?;
            if updated.rows_affected() != 1 {
                return Err(Error::Unavailable);
            }
            commit_top_up(tx, session).await?;
            Ok(intent.id)
        })
    }
}
fn valid_packages(packages: &[Package]) -> bool {
    !packages.is_empty()
        && packages.len() <= 20
        && packages.iter().enumerate().all(|(i, p)| {
            (1..=oteryn_wallet::MAX_BALANCE).contains(&p.coins)
                && p.minor_units > 0
                && (1..=64).contains(&p.key.len())
                && p.key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                && p.currency.len() == 3
                && p.currency.bytes().all(|b| b.is_ascii_uppercase())
                && !packages[..i].iter().any(|old| old.key == p.key)
        })
}
fn packages_for_creation(raw: Option<&str>) -> Vec<Package> {
    raw.and_then(|raw| serde_json::from_str::<Vec<Package>>(raw).ok())
        .filter(|packages| valid_packages(packages))
        .unwrap_or_default()
}
pub(super) fn router(pool: PgPool, store: oteryn_store::purchase::Settings) -> axum::Router {
    // T31 currently supplies a local test provider only. It is never selected in
    // production, and no payment or wallet effect is inferred from a return URL.
    let testing = std::env::var("OTERYN_ENV").as_deref() == Ok("testing");
    let enabled = std::env::var("OTERYN_SHOP_TEST_PAYMENTS_ENABLED").as_deref() == Ok("true");
    router_for(pool, testing, enabled, store)
}
fn router_for(
    pool: PgPool,
    testing: bool,
    enabled: bool,
    store: oteryn_store::purchase::Settings,
) -> axum::Router {
    router_for_lookup(pool, testing, enabled, store, |name| {
        std::env::var(name).ok()
    })
}

fn router_for_lookup(
    pool: PgPool,
    testing: bool,
    enabled: bool,
    store: oteryn_store::purchase::Settings,
    get: impl Fn(&str) -> Option<String>,
) -> axum::Router {
    let on = |name| get(name).as_deref() == Some("true");
    let qualified =
        testing && enabled && on("OTERYN_WALLET_ENABLED") && on("OTERYN_PAYMENTS_ENABLED");
    let provider = qualified
        .then(|| {
            TestProvider::configured_browser(|key| match key {
                "OTERYN_ENV" => Some("testing".to_owned()),
                "OTERYN_SHOP_TEST_PAYMENTS_ENABLED" => Some("true".to_owned()),
                _ => get(key),
            })
        })
        .flatten();
    let Some(provider) = provider else {
        return oteryn_store::web::configured_router_with_topups(pool, None, store);
    };
    // Missing packages disable creation. Existing checkout operations
    // continue using their persisted commercial terms.
    let raw = get("OTERYN_SHOP_TOP_UP_PACKAGES");
    let topups = Arc::new(PaymentTopUps {
        signer: provider.clone(),
        payments: Payments::new(
            pool.clone(),
            provider.clone(),
            Accounts(pool.clone()),
            PaymentFlags { enabled: true },
        ),
        pool: pool.clone(),
        packages: packages_for_creation(raw.as_deref()),
    });
    let shop = oteryn_store::web::configured_router_with_topups(pool.clone(), Some(topups), store);
    if !on("OTERYN_SHOP_ENABLED") || !on("OTERYN_SHOP_TOP_UPS_ENABLED") {
        return shop;
    }
    let payments = Arc::new(Payments::new(
        pool.clone(),
        provider,
        Accounts(pool.clone()),
        PaymentFlags { enabled: true },
    ));
    shop.merge(
        axum::Router::new()
            .route(
                "/__test/payments/webhook",
                axum::routing::post(test_webhook),
            )
            .layer(axum::extract::DefaultBodyLimit::max(65536))
            .with_state(payments),
    )
}

async fn test_webhook(
    axum::extract::State(payments): axum::extract::State<Arc<Payments<TestProvider, Accounts>>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::http::StatusCode {
    use base64::Engine;
    let signature = headers
        .get("x-test-payment-signature")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok());
    let Some(signature) = signature else {
        return axum::http::StatusCode::BAD_REQUEST;
    };
    // A storage or account-read failure is retryable: 503 makes the sender
    // redeliver. Signature, input and state refusals stay 400.
    match payments.webhook(&body, &signature).await {
        Ok(_) => axum::http::StatusCode::NO_CONTENT,
        Err(oteryn_payments::Error::Unavailable | oteryn_payments::Error::Database(_)) => {
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        }
        Err(_) => axum::http::StatusCode::BAD_REQUEST,
    }
}

#[cfg(test)]
#[path = "web_payments_tests.rs"]
mod tests;
