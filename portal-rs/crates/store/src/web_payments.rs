//! Binary composition for the T31 adapter. Kept outside the store crate module
//! graph because payments already uses store for account premium projections.
use std::{future::Future, pin::Pin, sync::Arc};

use oteryn_payments::{AccountReader, AccountState, Amount, PaymentFlags, Payments, TestProvider};
use oteryn_store::web::{Error, Package, TopUps};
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
    ) -> Result<Option<Uuid>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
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
        .await?;
        // An exact retry may have won the reservation while this UPDATE waited.
        let reserved = match reserved {
            Some(id) => Some(id),
            None => {
                sqlx::query_scalar(
                    "SELECT intended_payment_intent_id FROM store_web_topups
                     WHERE operation_id = $1 AND account_id = $2 AND package_key = $3
                       AND intended_payment_intent_id IS NOT NULL",
                )
                .bind(operation)
                .bind(account)
                .bind(package_key)
                .fetch_optional(&mut *tx)
                .await?
            }
        };
        tx.commit().await?;
        Ok(reserved)
    }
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
            let row = sqlx::query(
                "SELECT t.package_key,t.coins,t.minor_units,t.currency FROM store_web_topups t
                 WHERE t.account_id=$2 AND (t.payment_intent_id=$1 OR
                    ($3 AND t.payment_intent_id IS NULL AND t.intended_payment_intent_id=$1
                     AND EXISTS(SELECT 1 FROM payment_intents p WHERE p.id=$1 AND p.account_id=$2
                         AND p.state IN ('succeeded','refunded','chargeback')
                         AND p.amount=t.minor_units AND p.currency=t.currency)))
                 ORDER BY t.payment_intent_id NULLS LAST LIMIT 1",
            )
            .bind(id)
            .bind(account)
            .bind(action.is_none())
            .fetch_optional(&self.pool)
            .await
            .map_err(|_| Error::Unavailable)?;
            let Some(row) = row else {
                return Ok(None);
            };
            let mut intent = self
                .payments
                .intent(id)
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
                        .intent(id)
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
            // Read settlement, posting and delivery in one snapshot. A refund or
            // credit may have committed since we checked the checkout action.
            let (state, credited, exhausted): (String, bool, bool) = sqlx::query_as(
                "SELECT p.state,
                        EXISTS(SELECT 1 FROM wallet_operations w
                               WHERE w.id=p.id AND w.account_id=p.account_id AND w.kind='top_up'),
                        d.state IS NOT DISTINCT FROM 'dead'
                 FROM payment_intents p LEFT JOIN LATERAL browser_topup_delivery(p.id,p.account_id,p.amount,p.currency) d ON true
                 WHERE p.id=$1 AND p.account_id=$2",
            )
            .bind(id)
            .bind(account)
            .fetch_one(&self.pool)
            .await
            .map_err(|_| Error::Unavailable)?;
            let state: IntentState = serde_json::from_value(serde_json::Value::String(state))
                .map_err(|_| Error::Unavailable)?;
            Ok(Some(oteryn_store::web::Checkout {
                package: Package {
                    key: row.try_get("package_key").map_err(|_| Error::Unavailable)?,
                    coins,
                    minor_units: row.try_get("minor_units").map_err(|_| Error::Unavailable)?,
                    currency: row.try_get("currency").map_err(|_| Error::Unavailable)?,
                },
                pending: matches!(state, IntentState::Created | IntentState::Pending),
                // The legacy test checkout credits eligible coins. Held native
                // purchases use the separate coin-purchase provider flow.
                transferability: oteryn_store::web::CheckoutTransferability::Immediate,
                status: match state {
                    IntentState::Created | IntentState::Pending => "checkout-pending",
                    IntentState::Succeeded if credited => "checkout-credited",
                    IntentState::Succeeded if exhausted => "checkout-delivery-exhausted",
                    IntentState::Succeeded => "checkout-succeeded",
                    IntentState::Failed => "checkout-failed",
                    IntentState::Refunded | IntentState::Chargeback => "checkout-refunded",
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
                sqlx::query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,intended_payment_intent_id) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(operation_id) DO NOTHING")
                    .bind(operation).bind(account).bind(&p.key).bind(p.coins).bind(p.minor_units).bind(&p.currency).bind(Uuid::now_v7()).execute(&self.pool).await.map_err(|_| Error::Unavailable)?;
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
                    .reserve_legacy_intent(account, operation, &key)
                    .await
                    .map_err(|_| Error::Unavailable)?
                    .ok_or(Error::Unavailable)?,
            };
            let intent = self
                .payments
                .ensure_intent(
                    id,
                    account,
                    Amount {
                        minor_units: row.try_get("minor_units").map_err(|_| Error::Unavailable)?,
                        currency: row.try_get("currency").map_err(|_| Error::Unavailable)?,
                    },
                )
                .await
                .map_err(|_| Error::Unavailable)?;
            let updated = sqlx::query("UPDATE store_web_topups SET payment_intent_id=$2, updated_at=now() WHERE operation_id=$1 AND (payment_intent_id IS NULL OR payment_intent_id=$2)")
                .bind(operation).bind(intent.id).execute(&self.pool).await.map_err(|_| Error::Unavailable)?;
            if updated.rows_affected() != 1 {
                return Err(Error::Unavailable);
            }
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
pub(super) fn router(pool: PgPool) -> axum::Router {
    // T31 currently supplies a local test provider only. It is never selected in
    // production, and no payment or wallet effect is inferred from a return URL.
    let testing = std::env::var("OTERYN_ENV").as_deref() == Ok("testing");
    let enabled = std::env::var("OTERYN_SHOP_TEST_PAYMENTS_ENABLED").as_deref() == Ok("true");
    router_for(pool, testing, enabled)
}
fn router_for(pool: PgPool, testing: bool, enabled: bool) -> axum::Router {
    let topups = if testing && enabled {
        // Missing/removed/invalid packages disable new creation, while durable
        // operations can still resume using their persisted commercial terms.
        let raw = std::env::var("OTERYN_SHOP_TOP_UP_PACKAGES").ok();
        let packages = packages_for_creation(raw.as_deref());
        std::env::var("OTERYN_SHOP_TEST_PAYMENT_KEY")
            .ok()
            .and_then(|key| {
                let provider = TestProvider::new(key.as_bytes()).ok()?;
                Some(Arc::new(PaymentTopUps {
                    signer: provider.clone(),
                    payments: Payments::new(
                        pool.clone(),
                        provider,
                        Accounts(pool.clone()),
                        PaymentFlags {
                            enabled: std::env::var("OTERYN_PAYMENTS_ENABLED").as_deref()
                                == Ok("true"),
                        },
                    ),
                    pool: pool.clone(),
                    packages,
                }) as Arc<dyn TopUps>)
            })
    } else {
        None
    };
    let mut router = oteryn_store::web::configured_router_with_topups(pool.clone(), topups);
    // An explicit ephemeral test key enables signed local-provider ingress only
    // in testing. Production has no route, key or real-provider integration.
    if testing
        && enabled
        && let Ok(key) = std::env::var("OTERYN_SHOP_TEST_PAYMENT_KEY")
        && let Ok(provider) = TestProvider::new(key.as_bytes())
    {
        let payments = Arc::new(Payments::new(
            pool.clone(),
            provider,
            Accounts(pool),
            PaymentFlags {
                enabled: std::env::var("OTERYN_PAYMENTS_ENABLED").as_deref() == Ok("true"),
            },
        ));
        router = router.merge(
            axum::Router::new()
                .route(
                    "/__test/payments/webhook",
                    axum::routing::post(test_webhook),
                )
                .layer(axum::extract::DefaultBodyLimit::max(65536))
                .with_state(payments),
        );
    }
    router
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
