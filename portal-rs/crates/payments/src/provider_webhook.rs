//! Generic signed provider webhook for refunds and chargebacks
//! (`docs/contracts/OTERYN_PAYMENT_PROVIDER_WEBHOOK_V1.md`). A verified event
//! is recorded once by its event ID and drives the existing coin purchase
//! reversal through `CoinPurchases::webhook_in`, in the transaction that
//! records the event. Stripe deliveries use their own authenticated adapter
//! at the same route when Stripe settlement is configured.
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::coin::{CoinEvent, EventState};
use crate::coin_store::CoinPurchases;
use crate::stripe::{
    StripeProvider,
    webhook::{self, SIGNATURE_HEADER as STRIPE_SIGNATURE_HEADER},
};
use crate::{Amount, Error, PaymentProvider, TestProvider};

pub const PATH: &str = "/api/v1/payments/provider-webhook";
pub const TIMESTAMP_HEADER: &str = "oteryn-webhook-timestamp";
pub const SIGNATURE_HEADER: &str = "oteryn-webhook-signature";
pub const VERSION: u64 = 1;
/// Strict limit on the raw body, checked before and while reading it.
pub const MAX_BODY_BYTES: usize = 16384;
/// A timestamp further than this from the portal clock is refused.
pub const TOLERANCE_SECONDS: i64 = 300;
const HANDLER_DEADLINE: Duration = Duration::from_secs(5);
const MIN_SECRET_BYTES: usize = 32;
const MAX_SECRET_BYTES: usize = 1024;

/// Signing secrets: the current one and, during rotation, the previous one.
/// Any missing or malformed value leaves the webhook off.
#[derive(Clone)]
pub struct WebhookSettings {
    secrets: Vec<Vec<u8>>,
}
impl std::fmt::Debug for WebhookSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookSettings").finish_non_exhaustive()
    }
}
impl WebhookSettings {
    /// `PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED=true` (default off),
    /// `PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET` and the optional
    /// `PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET_PREVIOUS`, each 32..=1024 bytes.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        if lookup("PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED").as_deref() != Some("true") {
            return None;
        }
        let valid = |secret: &String| (MIN_SECRET_BYTES..=MAX_SECRET_BYTES).contains(&secret.len());
        let current = lookup("PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET").filter(valid)?;
        let mut secrets = vec![current.into_bytes()];
        if let Some(previous) = lookup("PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET_PREVIOUS") {
            if !valid(&previous) {
                return None;
            }
            secrets.push(previous.into_bytes());
        }
        Some(Self { secrets })
    }
}

/// The service behind the route. `signer` must be the provider the
/// `CoinPurchases` service was built with: reversals reach it only through its
/// verified webhook.
pub struct ProviderWebhook {
    pool: PgPool,
    coins: Arc<CoinPurchases>,
    signer: TestProvider,
    settings: WebhookSettings,
}
impl std::fmt::Debug for ProviderWebhook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderWebhook").finish_non_exhaustive()
    }
}

/// Stored outcome of one event ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Applied,
    Ignored,
    UnknownOrder,
    Rejected,
    IllegalTransition,
}
impl Outcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Ignored => "ignored",
            Self::UnknownOrder => "unknown_order",
            Self::Rejected => "rejected",
            Self::IllegalTransition => "illegal_transition",
        }
    }
    pub(crate) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "applied" => Self::Applied,
            "ignored" => Self::Ignored,
            "unknown_order" => Self::UnknownOrder,
            "rejected" => Self::Rejected,
            "illegal_transition" => Self::IllegalTransition,
            _ => return None,
        })
    }
    /// The stable refusal code of a first delivery, `None` for a 200.
    fn code(self) -> Option<&'static str> {
        match self {
            Self::Applied | Self::Ignored => None,
            Self::UnknownOrder => Some("PROVIDER_WEBHOOK_UNKNOWN_ORDER"),
            Self::Rejected => Some("PROVIDER_WEBHOOK_EVENT_REJECTED"),
            Self::IllegalTransition => Some("PROVIDER_WEBHOOK_ILLEGAL_TRANSITION"),
        }
    }
}

/// Result of one delivery, mapped one to one onto the contract's responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// 200: first delivery applied or ignored.
    Accepted { event_id: String, outcome: Outcome },
    /// 200: the same event ID with the same body; nothing applied again.
    Replay { event_id: String, outcome: Outcome },
    /// 422 with a stable code: refused and stored with that outcome.
    Refused { event_id: String, outcome: Outcome },
    /// 409: the same event ID with another body; audited, nothing applied.
    Conflict,
    /// 400: verified but malformed body.
    Invalid,
    /// 401: missing, malformed or wrong signature, or a stale timestamp.
    Unauthenticated,
    /// 413: body over `MAX_BODY_BYTES`.
    TooLarge,
    /// 202: verified Stripe evidence is durable and awaits reconciliation.
    Queued { event_id: String },
    /// 503: off, or the outcome is unknown and the same event should be retried.
    Unavailable,
}

#[derive(Deserialize)]
struct Envelope {
    version: u64,
    event_id: String,
    #[serde(rename = "type")]
    kind: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reversal {
    #[serde(rename = "version")]
    _version: u64,
    #[serde(rename = "event_id")]
    _event_id: String,
    #[serde(rename = "type")]
    _kind: String,
    order_reference: String,
    amount: Amount,
}

/// Printable ASCII without spaces, 1..=128 bytes.
fn event_id_valid(value: &str) -> bool {
    (1..=128).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic())
}
/// Printable ASCII, 1..=128 bytes, including spaces. Never normalize a
/// provider reference: lookup and replay bind its original bytes.
fn order_reference_valid(value: &str) -> bool {
    (1..=128).contains(&value.len()) && value.bytes().all(|b| (b' '..=b'~').contains(&b))
}
fn type_valid(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.')
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    out
}
pub(crate) fn unhex(value: &str) -> Option<Vec<u8>> {
    let digit = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    value
        .as_bytes()
        .chunks(2)
        .map(|pair| match pair {
            [high, low] => Some(digit(*high)? << 4 | digit(*low)?),
            _ => None,
        })
        .collect()
}

/// The signature base string: the decimal timestamp, `.`, the exact body.
pub fn sign(secret: &[u8], timestamp: i64, body: &[u8]) -> Option<String> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).ok()?;
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    Some(format!("v1={}", hex(&mac.finalize().into_bytes())))
}

fn now() -> Option<i64> {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    i64::try_from(seconds).ok()
}

/// Exactly one value of `name`, as ASCII.
pub(crate) fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    value.to_str().ok()
}

impl ProviderWebhook {
    pub fn new(
        pool: PgPool,
        coins: Arc<CoinPurchases>,
        signer: TestProvider,
        settings: WebhookSettings,
    ) -> Self {
        Self {
            pool,
            coins,
            signer,
            settings,
        }
    }

    /// Timestamp within tolerance and one `v1=<64 hex>` signature matching a
    /// configured secret, compared in constant time.
    fn verify(&self, headers: &HeaderMap, body: &[u8]) -> bool {
        let Some(raw) = single(headers, TIMESTAMP_HEADER) else {
            return false;
        };
        if !(1..=12).contains(&raw.len()) || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let (Ok(timestamp), Some(now)) = (raw.parse::<i64>(), now()) else {
            return false;
        };
        if (now - timestamp).abs() > TOLERANCE_SECONDS {
            return false;
        }
        let Some(signature) = single(headers, SIGNATURE_HEADER)
            .and_then(|value| value.strip_prefix("v1="))
            .filter(|value| value.len() == 64)
            .and_then(unhex)
        else {
            return false;
        };
        let mut matched = false;
        for secret in &self.settings.secrets {
            if let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) {
                mac.update(raw.as_bytes());
                mac.update(b".");
                mac.update(body);
                matched |= mac.verify_slice(&signature).is_ok();
            }
        }
        matched
    }

    /// One delivery whose body was read within `MAX_BODY_BYTES`.
    pub async fn deliver(&self, headers: &HeaderMap, body: &[u8]) -> Delivery {
        if body.len() > MAX_BODY_BYTES {
            return Delivery::TooLarge;
        }
        if !self.verify(headers, body) {
            return Delivery::Unauthenticated;
        }
        self.deliver_verified(body).await
    }

    async fn deliver_verified(&self, body: &[u8]) -> Delivery {
        let Ok(envelope) = serde_json::from_slice::<Envelope>(body) else {
            return Delivery::Invalid;
        };
        if envelope.version != VERSION
            || !event_id_valid(&envelope.event_id)
            || !type_valid(&envelope.kind)
        {
            return Delivery::Invalid;
        }
        let reversal = match envelope.kind.as_str() {
            "refund" | "chargeback" => {
                let Ok(reversal) = serde_json::from_slice::<Reversal>(body) else {
                    return Delivery::Invalid;
                };
                if !order_reference_valid(&reversal.order_reference)
                    || reversal.amount.validate().is_err()
                {
                    return Delivery::Invalid;
                }
                Some(reversal)
            }
            _ => None,
        };
        let digest = Sha256::digest(body).to_vec();
        match self.record(&envelope, reversal.as_ref(), &digest).await {
            Ok(delivery) => delivery,
            Err(_) => Delivery::Unavailable,
        }
    }

    /// Serialize each event ID and bind it to the signed body. A verified
    /// wait commits with its funding fence and is retried with the same body.
    /// Unknown effects roll back and answer 503.
    async fn record(
        &self,
        envelope: &Envelope,
        reversal: Option<&Reversal>,
        digest: &[u8],
    ) -> Result<Delivery, Error> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('payment_provider_webhook:' || $1, 0))",
        )
        .bind(&envelope.event_id)
        .execute(&mut *tx)
        .await?;
        let existing: Option<(Vec<u8>, String)> = sqlx::query_as(
            "SELECT body_sha256,outcome FROM payment_provider_webhook_events WHERE event_id=$1",
        )
        .bind(&envelope.event_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((stored, outcome)) = existing {
            if stored == digest && outcome != "pending" {
                tx.commit().await?;
                let outcome = Outcome::parse(&outcome).ok_or(Error::InvalidInput)?;
                return Ok(Delivery::Replay {
                    event_id: envelope.event_id.clone(),
                    outcome,
                });
            }
            if stored != digest {
                sqlx::query(
                    "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                     VALUES(NULL,'payment_provider_webhook.event_replay_refused',
                            $1,$2::text::jsonb,$3::text::jsonb,$4)",
                )
                .bind(&envelope.event_id)
                .bind(json!({"body_sha256": hex(&stored), "outcome": outcome}).to_string())
                .bind(json!({"body_sha256": hex(digest), "type": envelope.kind}).to_string())
                .bind(oteryn_core::new_id())
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                return Ok(Delivery::Conflict);
            }
        }
        let outcome = match reversal {
            None => Some(Outcome::Ignored),
            Some(reversal) => self.reverse(&mut tx, envelope, reversal).await?,
        };
        sqlx::query("INSERT INTO payment_provider_webhook_events (event_id,body_sha256,event_type,order_reference,outcome) VALUES ($1,$2,$3,$4,$5)
                    ON CONFLICT (event_id) DO UPDATE SET outcome=EXCLUDED.outcome")
            .bind(&envelope.event_id)
            .bind(digest)
            .bind(&envelope.kind)
            .bind(reversal.map(|r| r.order_reference.as_str()))
            .bind(outcome.map_or("pending", Outcome::as_str))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        let Some(outcome) = outcome else {
            return Ok(Delivery::Unavailable);
        };
        let event_id = envelope.event_id.clone();
        Ok(match outcome {
            Outcome::Applied | Outcome::Ignored => Delivery::Accepted { event_id, outcome },
            _ => Delivery::Refused { event_id, outcome },
        })
    }

    /// Maps a refund or chargeback onto the coin order paid through this
    /// order reference. A verified wait is retryable and an unknown effect
    /// is returned as an error.
    async fn reverse(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        envelope: &Envelope,
        reversal: &Reversal,
    ) -> Result<Option<Outcome>, Error> {
        let intent: Option<Uuid> = sqlx::query_scalar("SELECT i.id FROM payment_intents i JOIN coin_purchase_orders o ON o.payment_intent_id=i.id WHERE i.provider=$1 AND i.provider_reference=$2 AND o.environment=$3")
            .bind(self.signer.name())
            .bind(&reversal.order_reference)
            .bind(self.coins.environment())
            .fetch_optional(&mut **tx)
            .await?;
        let Some(intent_id) = intent else {
            return Ok(Some(Outcome::UnknownOrder));
        };
        let event = CoinEvent {
            event_id: format!(
                "provider-webhook:{}",
                hex(&Sha256::digest(envelope.event_id.as_bytes()))
            ),
            intent_id,
            provider_reference: reversal.order_reference.clone(),
            amount: reversal.amount.clone(),
            state: if envelope.kind == "refund" {
                EventState::Refunded
            } else {
                EventState::Chargeback
            },
        };
        let body = serde_json::to_vec(&event).map_err(|_| Error::InvalidInput)?;
        let signature = self.signer.sign(&body)?;
        match self.coins.webhook_in(tx, &body, &signature).await {
            Ok(outcome) => Ok(outcome.map(|_| Outcome::Applied)),
            // The amount, currency or reference differs from the order.
            Err(Error::InvalidInput) => Ok(Some(Outcome::Rejected)),
            Err(Error::IllegalTransition) => Ok(Some(Outcome::IllegalTransition)),
            Err(Error::NotFound) => Ok(Some(Outcome::UnknownOrder)),
            // Disabled, wallet or database failure, a signer mismatch: unknown.
            Err(error) => Err(error),
        }
    }
}

fn respond(delivery: Delivery) -> Response {
    let status = match &delivery {
        Delivery::Accepted { event_id, outcome } | Delivery::Replay { event_id, outcome } => {
            let replay = matches!(delivery, Delivery::Replay { .. });
            return Json(json!({
                "version": VERSION,
                "event_id": event_id,
                "outcome": outcome,
                "replay": replay,
            }))
            .into_response();
        }
        Delivery::Refused { event_id, outcome } => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "version": VERSION,
                    "event_id": event_id,
                    "code": outcome.code(),
                })),
            )
                .into_response();
        }
        Delivery::Queued { event_id } => {
            return (
                StatusCode::ACCEPTED,
                Json(json!({
                    "version": VERSION, "event_id": event_id, "outcome": "pending"
                })),
            )
                .into_response();
        }
        Delivery::Conflict => StatusCode::CONFLICT,
        Delivery::Invalid => StatusCode::BAD_REQUEST,
        Delivery::Unauthenticated => StatusCode::UNAUTHORIZED,
        Delivery::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        Delivery::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
    };
    status.into_response()
}

#[derive(Clone, Default)]
struct Receivers {
    sandbox: Option<Arc<ProviderWebhook>>,
    stripe: Option<Arc<webhook::Service>>,
}

enum Receiver {
    Sandbox(Arc<ProviderWebhook>),
    Stripe(Arc<webhook::Service>),
}

async fn receive(State(services): State<Receivers>, request: Request) -> Response {
    // Select a single verifier before reading the body. An invalid Stripe
    // signature cannot fall back to the sandbox verifier.
    let (service, limit) = match (services.stripe, services.sandbox) {
        (Some(stripe), None) => (Receiver::Stripe(stripe), webhook::MAX_BODY_BYTES),
        (Some(stripe), Some(_)) if request.headers().contains_key(STRIPE_SIGNATURE_HEADER) => {
            (Receiver::Stripe(stripe), webhook::MAX_BODY_BYTES)
        }
        (_, Some(sandbox)) => (Receiver::Sandbox(sandbox), MAX_BODY_BYTES),
        (None, None) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    if declared.is_some_and(|length| length > limit) {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let (parts, body) = request.into_parts();
    // Include body collection, pool acquisition and the decision in one deadline.
    let mut authenticated = false;
    let delivery = sqlx::__rt::timeout(HANDLER_DEADLINE, async {
        let body = to_bytes(body, limit).await.ok()?;
        authenticated = match &service {
            Receiver::Sandbox(service) => service.verify(&parts.headers, &body),
            Receiver::Stripe(service) => service.verify(&parts.headers, &body),
        };
        if !authenticated {
            return Some(Delivery::Unauthenticated);
        }
        Some(match service {
            Receiver::Sandbox(service) => service.deliver_verified(&body).await,
            Receiver::Stripe(service) => service.deliver_verified(&body).await,
        })
    })
    .await;
    let delivery = match delivery {
        Ok(Some(delivery)) => delivery,
        Ok(None) => return respond(Delivery::TooLarge),
        Err(_) => Delivery::Unavailable,
    };
    let mut response = respond(delivery);
    if authenticated && response.status().is_server_error() {
        response
            .extensions_mut()
            .insert(oteryn_web::observability::OperationFailure::PaymentWebhook);
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

fn receiver_router(services: Receivers) -> Router {
    Router::new()
        .route(PATH, post(receive))
        .with_state(services)
}

/// The route; without a service (the default) it answers 503.
pub fn router(service: Option<Arc<ProviderWebhook>>) -> Router {
    receiver_router(Receivers {
        sandbox: service,
        ..Receivers::default()
    })
}

pub fn stripe_router(coins: Arc<CoinPurchases>, provider: StripeProvider) -> Router {
    receiver_router(Receivers {
        stripe: Some(Arc::new(webhook::Service { coins, provider })),
        ..Receivers::default()
    })
}

/// Configure the sandbox webhook from the process environment.
pub fn configured_router(
    pool: PgPool,
    sandbox: Option<(Arc<CoinPurchases>, TestProvider)>,
) -> Router {
    configured_router_with_stripe(pool, sandbox, None, |key| std::env::var(key).ok())
}

/// Compose independently configured settlement services on the provider webhook path.
pub fn configured_router_with_stripe(
    pool: PgPool,
    sandbox: Option<(Arc<CoinPurchases>, TestProvider)>,
    stripe: Option<(Arc<CoinPurchases>, StripeProvider)>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Router {
    receiver_router(Receivers {
        sandbox: sandbox.and_then(|(coins, signer)| {
            let settings = WebhookSettings::from_lookup(lookup)?;
            Some(Arc::new(ProviderWebhook::new(
                pool, coins, signer, settings,
            )))
        }),
        stripe: stripe.map(|(coins, provider)| Arc::new(webhook::Service { coins, provider })),
    })
}

/// Staff lookup keys only. Provider references and signed bodies stay private.
#[derive(Debug, sqlx::FromRow)]
pub struct Exception {
    pub event_id: String,
    pub outcome: String,
    pub received: String,
}

pub async fn exceptions(
    pool: &sqlx::PgPool,
    since: Option<time::OffsetDateTime>,
    state: &str,
    before: Option<&str>,
) -> Result<Vec<Exception>, sqlx::Error> {
    sqlx::query_as(
        "SELECT event_id,outcome,to_char(received_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS') AS received
         FROM payment_provider_webhook_events
         WHERE outcome IN ('unknown_order','rejected','illegal_transition')
           AND ($1::timestamptz IS NULL OR received_at >= $1)
           AND ($2='' OR outcome=$2)
           AND ($3::text IS NULL OR (received_at,event_id)<(
                SELECT received_at,event_id FROM payment_provider_webhook_events WHERE event_id=$3))
         ORDER BY received_at DESC,event_id DESC LIMIT 26"
    ).bind(since).bind(state).bind(before).fetch_all(pool).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    #[tokio::test]
    async fn only_configured_webhook_unavailability_is_classified()
    -> Result<(), Box<dyn std::error::Error>> {
        use oteryn_web::observability::OperationFailure;

        let secret = [b'a'; 32];
        let pool = oteryn_db::lazy_pool("postgres://localhost/unused")?;
        pool.close().await;
        let signer = TestProvider::new(&secret)?;
        let coins = CoinPurchases::new(
            pool.clone(),
            crate::coin::CoinSettings {
                enabled: true,
                packages: Vec::new(),
                origin: "https://portal.example".into(),
                environment: "testing".into(),
            },
            signer.clone(),
            Arc::new(crate::property_tests::Host(pool.clone())),
        );
        let receiver = Arc::new(ProviderWebhook::new(
            pool,
            Arc::new(coins),
            signer,
            WebhookSettings {
                secrets: vec![secret.to_vec()],
            },
        ));
        let body = br#"{"version":1,"event_id":"fixture","type":"ignored"}"#;
        let at = now().ok_or("system clock unavailable")?;
        let signature = sign(&secret, at, body).ok_or("could not sign fixture")?;
        use http_body_util::BodyExt;
        let stalled = router(Some(receiver.clone()))
            .oneshot(Request::post(PATH).body(Body::new(
                Body::empty().with_trailers(std::future::pending()),
            ))?)
            .await?;
        assert_eq!(stalled.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(stalled.extensions().get::<OperationFailure>().is_none());

        for service in [None, Some(receiver)] {
            let configured = service.is_some();
            let response = router(service)
                .oneshot(
                    Request::post(PATH)
                        .header(TIMESTAMP_HEADER, at.to_string())
                        .header(SIGNATURE_HEADER, &signature)
                        .body(Body::from(&body[..]))?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                matches!(
                    response.extensions().get::<OperationFailure>(),
                    Some(OperationFailure::PaymentWebhook)
                ),
                configured,
            );
        }
        Ok(())
    }
}
