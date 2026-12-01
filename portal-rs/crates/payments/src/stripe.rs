//! Stripe Checkout for the native coin purchase service.
mod inbox;
pub(crate) use inbox::RefundReadback;
pub(crate) use inbox::lock_financial_evidence;
mod reconciliation;
mod recovery;
mod settlement;
mod transport;
pub use reconciliation::Reconciliation;
pub use recovery::Recovery;
pub(crate) mod webhook;

use std::{io::Read, sync::Arc};

use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    Amount, Error, PaymentEvent, PaymentProvider,
    coin::{CoinSettings, checkout_path, parse_packages, valid_origin},
    core::identifier,
};
use transport::{HttpTransport, Transport};

pub(crate) const NAME: &str = "stripe";
pub(crate) const METHOD: &str = "stripe:checkout";

#[derive(Clone)]
pub struct StripeProvider {
    pool: PgPool,
    environment: String,
    origin: String,
    live: bool,
    merchant: Option<String>,
    key: String,
    webhook_secret: String,
    transport: Arc<dyn Transport>,
}

impl std::fmt::Debug for StripeProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StripeProvider").finish_non_exhaustive()
    }
}

fn read_secret(path: &str) -> Option<String> {
    let mut raw = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(1025)
        .read_to_string(&mut raw)
        .ok()?;
    let value = raw.trim_end_matches(['\r', '\n']);
    (raw.len() <= 1024
        && value.len() >= 24
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_'))
    .then(|| value.to_owned())
}

#[derive(Deserialize)]
struct Session {
    id: String,
    url: String,
    livemode: bool,
    client_reference_id: Option<String>,
    amount_total: Option<i64>,
    currency: Option<String>,
}

impl StripeProvider {
    /// The caller gives the configured sandbox precedence. Stripe requires an
    /// explicit flag, both secret files, an HTTPS origin and a PLN catalogue.
    pub fn configured(
        pool: PgPool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<(CoinSettings, Self)> {
        if lookup("OTERYN_STRIPE_ENABLED").as_deref() != Some("true") {
            return None;
        }
        let merchant = lookup("OTERYN_STRIPE_MERCHANT_ACCOUNT")
            .filter(|value| webhook::stripe_id(value, "acct_"))?;
        let environment = lookup("OTERYN_ENV")?;
        let live = match environment.as_str() {
            "production" => true,
            "testing" | "preprod" => false,
            _ => return None,
        };
        let key = read_secret(&lookup("OTERYN_STRIPE_SECRET_KEY_FILE")?)?;
        let expected = if live {
            ["sk_live_", "rk_live_"]
        } else {
            ["sk_test_", "rk_test_"]
        };
        if !expected.iter().any(|prefix| key.starts_with(prefix)) {
            return None;
        }
        let webhook_secret = read_secret(&lookup("OTERYN_STRIPE_WEBHOOK_SECRET_FILE")?)?;
        if !webhook_secret.starts_with("whsec_") {
            return None;
        }
        let origin = lookup("OTERYN_PUBLIC_ORIGIN")
            .filter(|origin| origin.starts_with("https://") && valid_origin(origin))?;
        let packages = parse_packages(&lookup("PORTAL_COIN_PACKAGES")?)?;
        if packages.is_empty()
            || packages
                .iter()
                .any(|p| p.price.currency != "PLN" || p.price.exponent != 2)
        {
            return None;
        }
        let environment = format!("stripe:{environment}");
        Some((
            CoinSettings {
                enabled: true,
                packages,
                origin: origin.clone(),
                environment: environment.clone(),
            },
            Self {
                pool,
                origin,
                environment,
                live,
                merchant: Some(merchant),
                key,
                webhook_secret,
                transport: Arc::new(HttpTransport::new().ok()?),
            },
        ))
    }

    pub(crate) fn merchant(&self) -> Option<&str> {
        self.merchant.as_deref()
    }

    async fn create_session(
        &self,
        operation: Uuid,
        purchase: Uuid,
        amount: &Amount,
        coins: i64,
    ) -> Result<Session, Error> {
        self.send_session(operation, self.checkout_body(purchase, amount, coins))
            .await
    }

    fn checkout_body(&self, purchase: Uuid, amount: &Amount, coins: i64) -> String {
        let path = checkout_path(purchase);
        let purchase = purchase.to_string();
        form_urlencoded::Serializer::new(String::new())
            .append_pair("mode", "payment")
            .append_pair("payment_method_types[0]", "card")
            .append_pair("payment_method_types[1]", "blik")
            .append_pair("payment_method_types[2]", "p24")
            .append_pair(
                "success_url",
                &format!("{}{path}?stripe_return=success", self.origin),
            )
            .append_pair(
                "cancel_url",
                &format!("{}{path}?stripe_return=cancel", self.origin),
            )
            .append_pair("client_reference_id", &purchase)
            .append_pair("metadata[purchase_id]", &purchase)
            .append_pair("payment_intent_data[metadata][purchase_id]", &purchase)
            .append_pair("line_items[0][quantity]", "1")
            .append_pair(
                "line_items[0][price_data][currency]",
                &amount.currency.to_ascii_lowercase(),
            )
            .append_pair(
                "line_items[0][price_data][unit_amount]",
                &amount.minor_units.to_string(),
            )
            .append_pair(
                "line_items[0][price_data][product_data][name]",
                &format!("{coins} Oteryn coins"),
            )
            .finish()
    }

    async fn send_session(&self, operation: Uuid, body: String) -> Result<Session, Error> {
        let session: Session = self
            .post("checkout/sessions", &operation.to_string(), body)
            .await?;
        if session.livemode != self.live
            || !session.id.starts_with("cs_")
            || identifier(&session.id).is_err()
            || session.url.len() > 2048
            || !session.url.starts_with("https://checkout.stripe.com/")
            || !session.url.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(Error::Unavailable);
        }
        Ok(session)
    }

    async fn post<T: serde::de::DeserializeOwned>(
        &self,
        resource: &str,
        operation: &str,
        body: String,
    ) -> Result<T, Error> {
        self.request("POST", resource, Some(operation), body).await
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, resource: &str) -> Result<T, Error> {
        self.request("GET", resource, None, String::new()).await
    }

    async fn request<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        resource: &str,
        operation: Option<&str>,
        body: String,
    ) -> Result<T, Error> {
        self.request_with_status(method, resource, operation, body)
            .await
            .map_err(|error| match error {
                Error::NotFound => Error::Unavailable,
                other => other,
            })
    }

    async fn request_with_status<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        resource: &str,
        operation: Option<&str>,
        body: String,
    ) -> Result<T, Error> {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(format!("https://api.stripe.com/v1/{resource}"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .map_err(|_| Error::InvalidInput)?;
        let mut authorization = format!("Bearer {}", self.key)
            .parse::<axum::http::HeaderValue>()
            .map_err(|_| Error::InvalidInput)?;
        authorization.set_sensitive(true);
        request.headers_mut().insert("authorization", authorization);
        if let Some(operation) = operation {
            let value = operation.parse().map_err(|_| Error::InvalidInput)?;
            request.headers_mut().insert("idempotency-key", value);
        }
        let result = sqlx::__rt::timeout(transport::DEADLINE, self.transport.send(request))
            .await
            .map_err(|_| Error::Unavailable)??;
        serde_json::from_slice(&result).map_err(|_| Error::Unavailable)
    }

    /// A completed Checkout can still settle asynchronously. An expired,
    /// unpaid session is the only provider response that authorizes cancellation.
    pub(crate) async fn expire_session(&self, session: &str) -> Result<bool, Error> {
        if !webhook::stripe_id(session, "cs_") {
            return Err(Error::InvalidInput);
        }
        if let Some(merchant) = &self.merchant {
            self.verify_merchant(merchant).await?;
        }
        #[derive(Deserialize)]
        struct Expiry {
            id: String,
            livemode: bool,
            status: String,
            payment_status: String,
        }
        let resource = format!("checkout/sessions/{session}");
        let expiry: Expiry = match self
            .post(
                &format!("{resource}/expire"),
                &format!("expire:{session}"),
                String::new(),
            )
            .await
        {
            Ok(expiry) => expiry,
            // Stripe rejects expire on a session that has already closed.
            // Retrieve its authoritative state after a rejection or timeout.
            Err(_) => self.get(&resource).await?,
        };
        match (
            expiry.id == session && expiry.livemode == self.live,
            expiry.status.as_str(),
            expiry.payment_status.as_str(),
        ) {
            (true, "expired", "unpaid") => Ok(true),
            (true, "complete", _) => Ok(false),
            _ => Err(Error::Unavailable),
        }
    }

    pub(crate) async fn checkout_url(&self, order: Uuid) -> Result<String, Error> {
        sqlx::query_scalar(
            "SELECT s.checkout_url FROM stripe_checkouts s WHERE order_id=$1 AND checkout_url IS NOT NULL
             AND ($2::text IS NULL OR EXISTS (
                 SELECT 1 FROM stripe_checkout_requests r WHERE r.order_id=s.order_id AND
                     r.environment=$3 AND r.merchant=$2 AND r.status='bound'
             ))",
        ).bind(order).bind(&self.merchant).bind(&self.environment)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(Error::Unavailable)
    }
}

impl PaymentProvider for StripeProvider {
    fn name(&self) -> &'static str {
        NAME
    }

    async fn create_intent(&self, operation: Uuid, amount: &Amount) -> Result<String, Error> {
        amount.validate()?;
        if let Some(merchant) = &self.merchant {
            return self.ensure_checkout(merchant, operation, amount).await;
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let (purchase, coins, retryable): (Uuid, i64, bool) = sqlx::query_as(
            "UPDATE coin_purchase_orders
             SET stripe_checkout_started_at=COALESCE(stripe_checkout_started_at,clock_timestamp())
             WHERE payment_intent_id=$1 AND environment=$2 AND state='awaiting_payment'
               AND minor_units=$3 AND currency=$4 AND exponent=2
             RETURNING id, coins, stripe_checkout_started_at > clock_timestamp()-interval '23 hours'",
        )
        .bind(operation)
        .bind(&self.environment)
        .bind(amount.minor_units)
        .bind(&amount.currency)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound)?;
        sqlx::query("INSERT INTO stripe_checkouts(order_id) VALUES($1) ON CONFLICT DO NOTHING")
            .bind(purchase)
            .execute(&mut *tx)
            .await?;
        let existing: Option<String> =
            sqlx::query_scalar("SELECT session_id FROM stripe_checkouts WHERE order_id=$1")
                .bind(purchase)
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        if let Some(reference) = existing {
            return Ok(reference);
        }
        // Stripe can remove idempotency keys after 24 hours. An old unknown
        // attempt needs reconciliation before any further create call.
        if !retryable {
            return Err(Error::Unavailable);
        }
        let session = self
            .create_session(operation, purchase, amount, coins)
            .await?;
        sqlx::query_scalar(
            "UPDATE stripe_checkouts SET session_id=$2,checkout_url=$3
             WHERE order_id=$1 AND (session_id IS NULL OR session_id=$2)
             RETURNING session_id",
        )
        .bind(purchase)
        .bind(session.id)
        .bind(session.url)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Unavailable)
    }

    fn verify_webhook_signature(&self, body: &[u8], signature: &[u8]) -> Result<(), Error> {
        webhook::verify(
            self.webhook_secret.as_bytes(),
            body,
            signature,
            webhook::now()?,
        )
    }

    fn parse_event(&self, body: &[u8]) -> Result<PaymentEvent, Error> {
        webhook::parse(body, self.live)?.payment_event()
    }

    async fn refund(&self, intent_id: Uuid, amount: &Amount) -> Result<String, Error> {
        match self.refund_outcome(intent_id, amount, None).await? {
            RefundOutcome::Paid(reference) => Ok(reference),
            RefundOutcome::Refused(_) | RefundOutcome::Superseded(_) => {
                Err(Error::IllegalTransition)
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum RefundOutcome {
    Paid(String),
    Refused(String),
    Superseded(String),
}

impl StripeProvider {
    pub(crate) async fn refund_outcome(
        &self,
        intent_id: Uuid,
        amount: &Amount,
        request: Option<Uuid>,
    ) -> Result<RefundOutcome, Error> {
        amount.validate()?;
        let intent: String = sqlx::query_scalar(
            "SELECT s.payment_intent FROM stripe_checkouts s
             JOIN coin_purchase_orders o ON s.order_id=o.id
             JOIN payment_intents i ON i.id=o.payment_intent_id
             JOIN wallet_lot_allocations a ON a.purchase_id=o.id
             JOIN wallet_operations w ON w.id=a.operation_id AND w.reference_id=o.id
                AND w.account_id=o.payer_account_id AND w.reason='coin-purchase-refund'
             WHERE i.id=$1 AND i.provider='stripe' AND i.currency=$3
               AND floor(i.amount::numeric * (-w.amount) / o.coins)=$2
               AND o.environment=$4 AND s.captured_at IS NOT NULL
               AND ($5::text IS NULL OR EXISTS (
                   SELECT 1 FROM stripe_capture_evidence c WHERE c.order_id=o.id
                       AND c.environment=$4 AND c.merchant=$5 AND c.payment_intent=s.payment_intent
                       AND c.minor_units=i.amount AND c.currency=i.currency
               ))",
        )
        .bind(intent_id)
        .bind(amount.minor_units)
        .bind(&amount.currency)
        .bind(&self.environment)
        .bind(&self.merchant)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::NotFound)?;
        if let Some(merchant) = &self.merchant {
            self.verify_merchant(merchant).await?;
        }
        self.send_refund(intent_id, &intent, amount, request, true)
            .await?
            .outcome()
            .ok_or(Error::Unavailable)
    }

    async fn send_refund(
        &self,
        intent_id: Uuid,
        intent: &str,
        amount: &Amount,
        request: Option<Uuid>,
        refresh_pending: bool,
    ) -> Result<Refund, Error> {
        let body = {
            let mut fields = form_urlencoded::Serializer::new(String::new());
            fields
                .append_pair("payment_intent", intent)
                .append_pair("amount", &amount.minor_units.to_string());
            if let Some(request) = request {
                fields.append_pair("metadata[oteryn_refund]", &request.to_string());
            }
            fields.finish()
        };
        let refund: Refund = self
            .post("refunds", &format!("refund:{intent_id}"), body)
            .await?;
        if !webhook::stripe_id(&refund.id, "re_") {
            return Err(Error::Unavailable);
        }
        let id = refund.id.clone();
        let refund =
            if refresh_pending && matches!(refund.status.as_str(), "pending" | "requires_action") {
                self.get(&format!("refunds/{id}")).await?
            } else {
                refund
            };
        if refund.id != id
            || refund.amount != amount.minor_units
            || !refund.currency.eq_ignore_ascii_case(&amount.currency)
            || refund.payment_intent != intent
        {
            return Err(Error::Unavailable);
        }
        Ok(refund)
    }
}

#[cfg(test)]
mod tests;

#[derive(Deserialize)]
struct Refund {
    id: String,
    status: String,
    amount: i64,
    currency: String,
    payment_intent: String,
}

impl Refund {
    fn outcome(&self) -> Option<RefundOutcome> {
        match self.status.as_str() {
            "succeeded" => Some(RefundOutcome::Paid(self.id.clone())),
            "failed" | "canceled" => Some(RefundOutcome::Refused(self.id.clone())),
            _ => None,
        }
    }
}

impl StripeProvider {
    /// Verify the merchant once for the POST and its capture readback. The
    /// refund list also gives the current state of pending POST responses.
    pub(crate) async fn reconcile_purchase_refund(
        &self,
        capture: &RefundReadback,
        refund: &crate::refund_policy::Refund,
        tagged: bool,
        may_post: bool,
        previous: Option<&RefundOutcome>,
    ) -> Result<(i64, RefundOutcome), Error> {
        refund.amount.validate()?;
        let merchant = self.merchant().ok_or(Error::Disabled)?;
        self.verify_merchant(merchant).await?;
        let posted = if may_post {
            self.send_refund(
                refund.intent,
                &capture.payment_intent,
                &refund.amount,
                tagged.then_some(refund.request_id),
                false,
            )
            .await
            .ok()
        } else {
            None
        };
        self.read_refund(capture, refund, tagged, posted.as_ref(), previous)
            .await
    }

    /// Untagged refunds require a bound provider reference for attribution.
    async fn read_refund(
        &self,
        capture: &RefundReadback,
        refund: &crate::refund_policy::Refund,
        tagged: bool,
        posted: Option<&Refund>,
        previous: Option<&RefundOutcome>,
    ) -> Result<(i64, RefundOutcome), Error> {
        let posted_outcome = posted.and_then(Refund::outcome);
        let expected = posted_outcome.as_ref().or(previous);
        let expected_reference = match (posted, expected) {
            (Some(row), _) => Some(row.id.as_str()),
            (_, Some(RefundOutcome::Paid(reference) | RefundOutcome::Refused(reference))) => {
                Some(reference.as_str())
            }
            _ => None,
        };
        #[derive(Deserialize)]
        struct Entry {
            #[serde(flatten)]
            refund: Refund,
            charge: String,
            metadata: std::collections::BTreeMap<String, String>,
        }
        #[derive(Deserialize)]
        struct Page {
            data: Vec<Entry>,
            has_more: bool,
        }
        let request = refund.request_id.to_string();
        let mut own = None;
        let mut succeeded = 0_i64;
        let mut last_success = None;
        let mut cursor: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        let mut ambiguous = false;
        for _ in 0..10 {
            let resource = {
                let mut query = form_urlencoded::Serializer::new(String::new());
                query
                    .append_pair("charge", &capture.capture_id)
                    .append_pair("limit", "100");
                if let Some(id) = &cursor {
                    query.append_pair("starting_after", id);
                }
                format!("refunds?{}", query.finish())
            };
            let page: Page = self.get(&resource).await?;
            cursor = page.data.last().map(|entry| entry.refund.id.clone());
            for entry in page.data {
                let row = entry.refund;
                if !webhook::stripe_id(&row.id, "re_")
                    || !seen.insert(row.id.clone())
                    || entry.charge != capture.capture_id
                    || row.payment_intent != capture.payment_intent
                    || !row.currency.eq_ignore_ascii_case(&refund.amount.currency)
                    || !(1..=capture.principal).contains(&row.amount)
                {
                    return Err(Error::Unavailable);
                }
                let tag = entry.metadata.get("oteryn_refund");
                // An older inferred refusal can name a successful independent
                // refund. It must stay in the cumulative total only.
                let inferred_refusal = matches!(previous, Some(RefundOutcome::Refused(_)))
                    && row.status == "succeeded";
                if tag == Some(&request)
                    || (tag.is_none()
                        && !tagged
                        && !inferred_refusal
                        && expected_reference == Some(row.id.as_str()))
                {
                    if row.amount != refund.amount.minor_units
                        || own.is_some()
                        || posted.is_some_and(|posted| posted.id != row.id)
                    {
                        return Err(Error::Unavailable);
                    }
                    own = Some(row.outcome().ok_or(Error::Unavailable)?);
                } else if !tagged
                    && row.amount == refund.amount.minor_units
                    && !matches!(row.status.as_str(), "failed" | "canceled")
                {
                    ambiguous = true;
                }
                if row.status == "succeeded" {
                    succeeded = succeeded
                        .checked_add(row.amount)
                        .ok_or(Error::Unavailable)?;
                    last_success = Some(row.id);
                }
            }
            if succeeded > capture.principal {
                return Err(Error::Unavailable);
            }
            if !page.has_more {
                let full = succeeded == capture.principal;
                if match expected {
                    Some(RefundOutcome::Paid(reference)) => {
                        !matches!(&own, Some(RefundOutcome::Paid(actual)) if actual == reference)
                    }
                    Some(RefundOutcome::Refused(reference)) => match &own {
                        Some(RefundOutcome::Refused(actual)) => actual != reference,
                        // Older conflicts recorded the independent refund ID
                        // when Stripe never created a refund for the booking.
                        None => {
                            posted.is_some()
                                || ambiguous
                                || !seen.contains(reference)
                                || succeeded <= capture.principal - refund.amount.minor_units
                        }
                        _ => true,
                    },
                    _ => posted.is_some() && own.is_none(),
                } {
                    return Err(Error::Unavailable);
                }
                let outcome = match (own, ambiguous, last_success) {
                    (Some(RefundOutcome::Refused(reference)), _, _) if full => {
                        RefundOutcome::Superseded(reference)
                    }
                    (Some(outcome), _, _) => outcome,
                    (None, false, Some(reference)) if full => RefundOutcome::Superseded(reference),
                    (None, false, Some(reference))
                        if succeeded > capture.principal - refund.amount.minor_units =>
                    {
                        RefundOutcome::Refused(reference)
                    }
                    _ => return Err(Error::Unavailable),
                };
                return Ok((succeeded, outcome));
            }
            if cursor.is_none() {
                return Err(Error::Unavailable);
            }
        }
        Err(Error::Unavailable)
    }
}
