//! Stripe Checkout for the native coin purchase service.
use oteryn_web::session::BrowserSession;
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
/// BLIK and PLN-settled Stripe charges require at least 2.00 PLN.
pub(crate) const MIN_PLN_MINOR_UNITS: i64 = 200;

#[derive(Clone)]
pub struct StripeProvider {
    pool: PgPool,
    environment: String,
    origin: String,
    live: bool,
    pub(crate) checkout_ready: bool,
    merchant: Option<String>,
    pub(super) dispute_reinstatement_enabled: bool,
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
    /// This configures new checkout issuance.
    pub fn configured_checkout(
        pool: PgPool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<(CoinSettings, Self)> {
        if !Self::selected(&lookup) {
            return None;
        }
        Self::configured(pool, lookup)
    }

    fn selected(lookup: impl Fn(&str) -> Option<String>) -> bool {
        lookup("OTERYN_PAYMENTS_ENABLED").as_deref() == Some("true")
            && !CoinSettings::from_lookup(lookup).enabled
    }

    pub fn configured(
        pool: PgPool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<(CoinSettings, Self)> {
        let packages = Self::sale_packages(&lookup)?;
        let (mut settings, provider) = Self::configured_settlement(pool, lookup)?;
        settings.packages = packages;
        Some((settings, provider))
    }

    fn sale_packages(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<Vec<crate::coin::PackageDef>> {
        let packages = parse_packages(&lookup("PORTAL_COIN_PACKAGES")?)?;
        if packages.is_empty()
            || packages.iter().any(|p| {
                p.price.currency != "PLN"
                    || p.price.exponent != 2
                    || p.price.minor_units < MIN_PLN_MINOR_UNITS
            })
        {
            return None;
        }
        Some(packages)
    }

    /// Authenticate ongoing Stripe obligations independently of the sale catalogue.
    pub fn configured_settlement(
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
        let environment = format!("stripe:{environment}");
        let checkout_ready = ["OTERYN_COIN_MATURITY_ENABLED", "OTERYN_PAYMENTS_ENABLED"]
            .into_iter()
            .all(|key| lookup(key).as_deref() == Some("true"));
        Some((
            CoinSettings {
                enabled: true,
                packages: Vec::new(),
                origin: origin.clone(),
                environment: environment.clone(),
            },
            Self {
                pool,
                origin,
                environment,
                live,
                checkout_ready,
                merchant: Some(merchant),
                dispute_reinstatement_enabled: lookup(
                    "OTERYN_STRIPE_DISPUTE_REINSTATEMENT_ENABLED",
                )
                .as_deref()
                    == Some("true"),
                key,
                webhook_secret,
                transport: Arc::new(HttpTransport::new().ok()?),
            },
        ))
    }

    /// Keep existing orders accessible with settlement credentials when sales
    /// are paused. Live issuance remains closed pending method-bound quotes.
    pub fn configured_coin_purchases(
        pool: PgPool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<(CoinSettings, Self)> {
        if !Self::selected(&lookup) {
            return None;
        }
        let (mut settings, provider) = Self::configured_settlement(pool, &lookup)?;
        if !provider.live {
            settings.packages = Self::sale_packages(lookup).unwrap_or_default();
        }
        Some((settings, provider))
    }

    pub(crate) fn merchant(&self) -> Option<&str> {
        self.merchant.as_deref()
    }

    /// Confirm that the configured key still belongs to the configured merchant.
    pub(crate) async fn verify_refund_merchant(&self) -> Result<(), Error> {
        if let Some(merchant) = &self.merchant {
            self.verify_merchant(merchant).await?;
        }
        Ok(())
    }

    /// Read only the verified inbox for this provider's configured merchant and mode.
    pub async fn verified_event(
        &self,
        event: &str,
    ) -> Result<Option<(String, String, Option<Uuid>)>, sqlx::Error> {
        sqlx::query_as(
            "SELECT e.kind,e.outcome,i.id
             FROM stripe_verified_events e
             LEFT JOIN stripe_checkouts s ON s.payment_intent=e.effect->>'payment_intent'
             LEFT JOIN stripe_checkout_requests r ON r.order_id=s.order_id
                  AND r.environment=e.environment AND r.merchant=e.merchant AND r.status='bound'
             LEFT JOIN coin_purchase_orders o ON o.id=r.order_id AND o.environment=e.environment
             LEFT JOIN payment_intents i ON i.id=o.payment_intent_id AND i.provider='stripe'
                  AND i.account_id=o.payer_account_id AND i.provider_reference=s.session_id
             WHERE e.environment=$1 AND e.merchant=$2 AND e.event_id=$3",
        )
        .bind(&self.environment)
        .bind(self.merchant())
        .bind(event)
        .fetch_optional(&self.pool)
        .await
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
                Error::NotFound | Error::ProviderResponseTooLarge => Error::Unavailable,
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

impl StripeProvider {
    pub(crate) async fn create_intent_with_session(
        &self,
        operation: Uuid,
        amount: &Amount,
        session: Option<&BrowserSession>,
    ) -> Result<String, Error> {
        amount.validate()?;
        if let Some(merchant) = &self.merchant {
            return self
                .ensure_checkout(merchant, operation, amount, session)
                .await;
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let (purchase, coins, started_at): (Uuid, i64, Option<time::OffsetDateTime>) =
            sqlx::query_as(
                "SELECT id, coins, stripe_checkout_started_at
                 FROM coin_purchase_orders
                 WHERE payment_intent_id=$1 AND environment=$2 AND state='awaiting_payment'
                   AND minor_units=$3 AND currency=$4 AND exponent=2 FOR UPDATE",
            )
            .bind(operation)
            .bind(&self.environment)
            .bind(amount.minor_units)
            .bind(&amount.currency)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::NotFound)?;
        // A first start must fall inside the order's payment window.
        let retryable = if let Some(started_at) = started_at {
            sqlx::query_scalar("SELECT $1::timestamptz > clock_timestamp()-interval '23 hours'")
                .bind(started_at)
                .fetch_one(&mut *tx)
                .await?
        } else {
            let started_at = crate::order_expiry::payment_admission_time(&mut *tx, purchase)
                .await?
                .ok_or(Error::IllegalTransition)?;
            sqlx::query(
                "UPDATE coin_purchase_orders SET stripe_checkout_started_at=$2 WHERE id=$1",
            )
            .bind(purchase)
            .bind(started_at)
            .execute(&mut *tx)
            .await?;
            true
        };
        sqlx::query("INSERT INTO stripe_checkouts(order_id) VALUES($1) ON CONFLICT DO NOTHING")
            .bind(purchase)
            .execute(&mut *tx)
            .await?;
        let existing: Option<String> =
            sqlx::query_scalar("SELECT session_id FROM stripe_checkouts WHERE order_id=$1")
                .bind(purchase)
                .fetch_one(&mut *tx)
                .await?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::SessionExpired);
        }
        tx.commit().await?;
        if let Some(reference) = existing {
            return Ok(reference);
        }
        // Stripe can remove idempotency keys after 24 hours. An old unknown
        // attempt needs reconciliation before any further create call.
        if !retryable {
            return Err(Error::Unavailable);
        }
        let checkout = self
            .create_session(operation, purchase, amount, coins)
            .await?;
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let reference = sqlx::query_scalar(
            "UPDATE stripe_checkouts SET session_id=$2,checkout_url=$3
             WHERE order_id=$1 AND (session_id IS NULL OR session_id=$2)
             RETURNING session_id",
        )
        .bind(purchase)
        .bind(checkout.id)
        .bind(checkout.url)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Unavailable)?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::SessionExpired);
        }
        tx.commit().await?;
        Ok(reference)
    }
}

impl PaymentProvider for StripeProvider {
    fn name(&self) -> &'static str {
        NAME
    }

    async fn create_intent(&self, operation: Uuid, amount: &Amount) -> Result<String, Error> {
        self.create_intent_with_session(operation, amount, None)
            .await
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
        match self
            .refund_outcome(intent_id, amount, None, false, None)
            .await
            .map_err(|error| {
                if matches!(error, Error::StripeChargeDisputed) {
                    Error::Unavailable
                } else {
                    error
                }
            })? {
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

impl RefundOutcome {
    pub(crate) fn closed_dispute(&self) -> Option<&str> {
        match self {
            Self::Refused(reference) if webhook::stripe_id(reference, "dp_") => Some(reference),
            _ => None,
        }
    }
}

impl StripeProvider {
    pub(crate) async fn refund_outcome(
        &self,
        intent_id: Uuid,
        amount: &Amount,
        request: Option<Uuid>,
        tagged: bool,
        post_before: Option<std::time::Instant>,
    ) -> Result<RefundOutcome, Error> {
        amount.validate()?;
        let intent: String = sqlx::query_scalar(
            "SELECT s.payment_intent FROM stripe_checkouts s
             JOIN coin_purchase_orders o ON s.order_id=o.id
             JOIN payment_intents i ON i.id=o.payment_intent_id
             WHERE i.id=$1 AND i.provider='stripe' AND i.currency=$3
               AND (EXISTS (
                   SELECT FROM wallet_lot_allocations a
                   JOIN wallet_operations w ON w.id=a.operation_id AND w.reference_id=o.id
                      AND w.account_id=o.payer_account_id AND w.reason='coin-purchase-refund'
                   WHERE a.purchase_id=o.id AND w.amount=-a.coins
                     AND (($6::uuid IS NULL AND floor(i.amount::numeric * a.coins / o.coins)=$2)
                          OR (w.id=$6 AND EXISTS (
                              SELECT FROM audit_log a WHERE a.request_id=w.id AND a.target=o.id::text
                                AND a.action='coin_purchase.refund_queued'
                                AND (a.after->>'coins')::bigint=-w.amount
                                AND (a.after->'amount'->>'minor_units')::bigint=$2
                                AND a.after->'amount'->>'currency'=$3
                          )))
               ) OR ($5::text IS NOT NULL AND i.amount=$2 AND EXISTS (
                   SELECT FROM stripe_pre_credit_refunds p
                   WHERE p.order_id=o.id AND p.request_id=$6 AND p.outcome IS NULL
               )))
               AND o.environment=$4 AND s.captured_at IS NOT NULL
               AND ($5::text IS NULL OR EXISTS (
                   SELECT 1 FROM stripe_capture_evidence c WHERE c.order_id=o.id
                       AND c.environment=$4 AND c.merchant=$5 AND c.payment_intent=s.payment_intent
                       AND c.minor_units=i.amount AND c.currency=i.currency
                       AND i.provider_reference=s.session_id
               ))",
        )
        .bind(intent_id)
        .bind(amount.minor_units)
        .bind(&amount.currency)
        .bind(&self.environment)
        .bind(&self.merchant)
        .bind(request)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::NotFound)?;
        if let Some(merchant) = &self.merchant {
            self.verify_merchant(merchant).await?;
        }
        let body = {
            let mut fields = form_urlencoded::Serializer::new(String::new());
            fields
                .append_pair("payment_intent", &intent)
                .append_pair("amount", &amount.minor_units.to_string());
            if let Some(request) = request.filter(|_| tagged) {
                fields.append_pair("metadata[oteryn_refund]", &request.to_string());
            }
            fields.finish()
        };
        if post_before.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err(Error::Unavailable);
        }
        let refund: Refund = self
            .post("refunds", &format!("refund:{intent_id}"), body)
            .await?;
        if !webhook::stripe_id(&refund.id, "re_") {
            return Err(Error::Unavailable);
        }
        let id = refund.id.clone();
        let refund = if matches!(refund.status.as_str(), "pending" | "requires_action") {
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
        match refund.status.as_str() {
            "succeeded" => Ok(RefundOutcome::Paid(refund.id)),
            "failed" | "canceled" => Ok(RefundOutcome::Refused(refund.id)),
            _ => Err(Error::Unavailable),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;

#[derive(Deserialize)]
struct Refund {
    id: String,
    status: String,
    amount: i64,
    currency: String,
    payment_intent: String,
}

impl StripeProvider {
    /// Read the authenticated refund list for the captured charge. A payout
    /// ID proven by the authenticated POST attributes the refund even if its
    /// metadata changes. Without that proof, an untagged historical request
    /// is attributable only by its original idempotent POST, so a matching
    /// amount leaves that booking unresolved. A complete list with no
    /// attributable disposition returns `None`.
    pub(crate) async fn read_refund(
        &self,
        capture: &RefundReadback,
        refund: &crate::refund_policy::Refund,
        tagged: bool,
        no_payout_evidence: Option<&RefundOutcome>,
    ) -> Result<(i64, Option<RefundOutcome>), Error> {
        let mut db = self.pool.acquire().await?;
        let verified =
            crate::refund_policy::verified_payout_in(&mut db, refund.order, refund.request_id)
                .await?;
        drop(db);
        self.read_refund_list(
            capture,
            refund,
            (tagged, verified.as_deref()),
            no_payout_evidence,
            false,
        )
        .await
    }

    pub(crate) async fn read_unpaid_refund(
        &self,
        capture: &RefundReadback,
        refund: &crate::refund_policy::Refund,
    ) -> Result<i64, Error> {
        // Even a legacy untagged payout of the same amount is ambiguous. Any
        // nonterminal row can still settle, so require a complete terminal list.
        let (refunded, outcome) = self
            .read_refund_list(capture, refund, (false, None), None, true)
            .await?;
        if outcome.is_some() {
            return Err(Error::IllegalTransition);
        }
        Ok(refunded)
    }

    async fn read_refund_list(
        &self,
        capture: &RefundReadback,
        refund: &crate::refund_policy::Refund,
        (tagged, verified): (bool, Option<&str>),
        no_payout_evidence: Option<&RefundOutcome>,
        require_terminal: bool,
    ) -> Result<(i64, Option<RefundOutcome>), Error> {
        let merchant = self.merchant().ok_or(Error::Disabled)?;
        self.verify_merchant(merchant).await?;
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
        let mut all_terminal = true;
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
                all_terminal &= matches!(row.status.as_str(), "succeeded" | "failed" | "canceled");
                if require_terminal
                    && !matches!(row.status.as_str(), "succeeded" | "failed" | "canceled")
                {
                    return Err(Error::IllegalTransition);
                }
                let attributed = match verified {
                    Some(reference) => row.id == reference,
                    None => entry.metadata.get("oteryn_refund") == Some(&request),
                };
                if attributed {
                    if row.amount != refund.amount.minor_units || own.is_some() {
                        return Err(Error::Unavailable);
                    }
                    own = Some(match row.status.as_str() {
                        "succeeded" => RefundOutcome::Paid(row.id.clone()),
                        "failed" | "canceled" => RefundOutcome::Refused(row.id.clone()),
                        _ => return Err(Error::Unavailable),
                    });
                } else if ((!tagged || no_payout_evidence.is_some())
                    && row.amount == refund.amount.minor_units)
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
                if verified.is_some() && !matches!(&own, Some(RefundOutcome::Paid(_))) {
                    return Err(Error::Unavailable);
                }
                let full = succeeded == capture.principal;
                let outcome = match (own, ambiguous, last_success) {
                    (Some(RefundOutcome::Refused(reference)), _, _) if full => {
                        Some(RefundOutcome::Superseded(reference))
                    }
                    (Some(outcome), _, _) => Some(outcome),
                    // A verified full return with no matching tag supersedes a
                    // tagged booking, even when a won dispute permits refusal.
                    (None, _, Some(reference)) if full && (tagged || !ambiguous) => {
                        Some(RefundOutcome::Superseded(reference))
                    }
                    (None, false, Some(reference))
                        if succeeded > capture.principal - refund.amount.minor_units =>
                    {
                        Some(RefundOutcome::Refused(reference))
                    }
                    (None, false, _)
                        if all_terminal
                            && (succeeded == 0
                                || no_payout_evidence
                                    .and_then(RefundOutcome::closed_dispute)
                                    .is_some()) =>
                    {
                        no_payout_evidence.cloned()
                    }
                    (None, false, _) => None,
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
