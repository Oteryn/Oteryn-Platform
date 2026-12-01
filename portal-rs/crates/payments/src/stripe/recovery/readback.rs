use serde::Deserialize;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::super::{StripeProvider, webhook::stripe_id};
use crate::{Error, coin::REVIEW_CODE, coin_store::audit_order, order_expiry::CANCELLED_CODE};

const PAGE_SIZE: usize = 50;

#[derive(sqlx::FromRow)]
struct Claim {
    order_id: Uuid,
    request_key: Uuid,
    created_at: OffsetDateTime,
    retry_at: OffsetDateTime,
    review_readback_after: Option<String>,
    minor_units: i64,
    currency: String,
}

#[derive(Deserialize)]
struct Sessions {
    object: String,
    url: String,
    data: Vec<Session>,
    has_more: bool,
}

#[derive(Deserialize)]
struct Session {
    id: String,
    object: String,
    livemode: bool,
    client_reference_id: Option<String>,
    amount_total: Option<i64>,
    currency: Option<String>,
    status: Option<String>,
    payment_status: Option<String>,
    #[serde(default)]
    metadata: std::collections::BTreeMap<String, String>,
}

impl StripeProvider {
    /// Inspect one page of Stripe's account-scoped Checkout Session list after
    /// all local creation retries have stopped. A truncated or failed read
    /// cannot establish absence. A matching session needs proof of unpaid expiry.
    pub(super) async fn review_checkout_readback(&self, merchant: &str) -> Result<(), Error> {
        let claim: Option<Claim> = sqlx::query_as(
            "WITH due AS (
                 SELECT r.order_id, previous.after->>'cursor' AS cursor
                 FROM stripe_checkout_requests r
                 JOIN stripe_checkouts s USING(order_id)
                 JOIN coin_purchase_orders o ON o.id=r.order_id
                 LEFT JOIN LATERAL (
                     SELECT a.after FROM audit_log a
                     WHERE a.request_id=r.request_key AND a.target=r.order_id::text
                       AND a.action='stripe.checkout_review_readback'
                     ORDER BY a.id DESC LIMIT 1
                 ) previous ON true
                 WHERE r.environment=$1 AND r.merchant=$2 AND r.status='review'
                   AND coalesce(previous.after->>'outcome','page')='page'
                   AND r.retry_at<=clock_timestamp()
                   AND r.created_at<=clock_timestamp()-interval '24 hours'
                   AND o.state='processing' AND s.session_id IS NULL
                   AND EXISTS (
                       SELECT FROM audit_log a WHERE a.target=r.order_id::text
                         AND a.action='stripe.payment_review' AND a.after->>'reason'='provider_key_expiring'
                   )
                 ORDER BY r.retry_at,r.order_id LIMIT 1 FOR UPDATE OF r SKIP LOCKED
             )
             UPDATE stripe_checkout_requests r SET retry_at=clock_timestamp()+interval '30 seconds'
             FROM due WHERE r.order_id=due.order_id
             RETURNING r.order_id,r.request_key,r.created_at,r.retry_at,
                       due.cursor AS review_readback_after,r.minor_units,r.currency",
        )
        .bind(&self.environment)
        .bind(merchant)
        .fetch_optional(&self.pool)
        .await?;
        let Some(claim) = claim else {
            return Ok(());
        };
        self.verify_merchant(merchant).await?;
        // Look back before the local request even with clock skew. The request
        // stops retrying at 23h and the first page is read at 24h or later.
        let since = (claim.created_at - Duration::days(1)).unix_timestamp();
        let mut resource = format!("checkout/sessions?limit={PAGE_SIZE}&created%5Bgte%5D={since}");
        if let Some(after) = &claim.review_readback_after {
            if !stripe_id(after, "cs_") {
                return Err(Error::InvalidInput);
            }
            resource.push_str(&format!("&starting_after={after}"));
        }
        let page: Sessions = self.get(&resource).await?;
        if page.object != "list"
            || page.url != "/v1/checkout/sessions"
            || page.data.len() > PAGE_SIZE
            || (page.has_more && page.data.is_empty())
            || page.data.iter().any(|session| {
                session.object != "checkout.session"
                    || session.livemode != self.live
                    || !stripe_id(&session.id, "cs_")
                    || Some(&session.id) == claim.review_readback_after.as_ref()
            })
        {
            return Err(Error::InvalidInput);
        }
        let order = claim.order_id.to_string();
        let mut matches = page.data.iter().filter(|session| {
            session.client_reference_id.as_deref() == Some(&order)
                || session.metadata.get("purchase_id") == Some(&order)
        });
        let found = matches.next();
        let mut expired = None;
        if let Some(session) = found
            && matches.next().is_none()
            && session.client_reference_id.as_deref() == Some(&order)
            && session.metadata.get("purchase_id") == Some(&order)
            && session.amount_total == Some(claim.minor_units)
            && session
                .currency
                .as_deref()
                .is_some_and(|currency| currency.eq_ignore_ascii_case(&claim.currency))
            && session.payment_status.as_deref() == Some("unpaid")
            && (session.status.as_deref() == Some("expired")
                || (session.status.as_deref() == Some("open")
                    && self.expire_session(&session.id).await?))
        {
            expired = Some(session.id.as_str());
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let current: bool = sqlx::query_scalar(
            "SELECT environment=$2 AND merchant=$3 AND status='review'
                    AND retry_at=$4
             FROM stripe_checkout_requests WHERE order_id=$1 FOR UPDATE",
        )
        .bind(claim.order_id)
        .bind(&self.environment)
        .bind(merchant)
        .bind(claim.retry_at)
        .fetch_one(&mut *tx)
        .await?;
        if !current {
            return Ok(());
        }
        let result = if let Some(session) = found
            && expired.is_none()
        {
            json!({"outcome":"session_found","session_id":session.id})
        } else if page.has_more && expired.is_none() {
            json!({"outcome":"page","cursor":page.data.last().map(|session| &session.id)})
        } else {
            // Retain review if signed evidence or a concurrent binding
            // contradicts the list. Cancellation and the evidence audit commit
            // together under the request lock used by settlement and recovery.
            let changed = sqlx::query(
                "UPDATE coin_purchase_orders o
                 SET state='failed', checkout_url=NULL, cancelled_at=clock_timestamp(),
                     code=$4, review_required=false, revision=revision+1, updated_at=now()
                 FROM stripe_checkouts s
                 WHERE o.id=$1 AND o.environment=$2 AND o.payment_intent_id=$3
                   AND o.state='processing' AND o.review_required AND o.code=$5
                   AND o.receipt_id IS NULL AND s.order_id=o.id AND s.session_id IS NULL
                   AND s.payment_intent IS NULL AND s.captured_at IS NULL
                   AND NOT EXISTS (SELECT FROM payment_intents i WHERE i.id=$3)
                   AND NOT EXISTS (
                       SELECT FROM stripe_verified_events e WHERE e.environment=$2 AND e.merchant=$6
                         AND e.effect->'action'->'Checkout'->>'order'=o.id::text
                         AND (e.kind<>'checkout.session.expired'
                              OR (e.effect->'action'->'Checkout'->>'session') IS DISTINCT FROM $7)
                   )",
            )
            .bind(claim.order_id)
            .bind(&self.environment)
            .bind(claim.request_key)
            .bind(CANCELLED_CODE)
            .bind(REVIEW_CODE)
            .bind(merchant)
            .bind(expired)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if changed == 1 {
                let reason = if expired.is_some() {
                    "stripe_checkout_expired"
                } else {
                    "stripe_checkout_absent"
                };
                audit_order(
                    &mut tx,
                    None,
                    "coin_purchase.cancelled",
                    &order,
                    claim.request_key,
                    Value::Null,
                    json!({"reason":reason,"environment":self.environment,
                        "merchant":merchant,"provider_created_gte":since,"session_id":expired}),
                )
                .await?;
                if let Some(session) = expired {
                    json!({"outcome":"session_expired","session_id":session})
                } else {
                    json!({"outcome":"absent"})
                }
            } else {
                json!({"outcome":"conflicting_local_evidence"})
            }
        };
        audit_order(
            &mut tx,
            None,
            "stripe.checkout_review_readback",
            &order,
            claim.request_key,
            json!({"environment":self.environment,"merchant":merchant,
                "provider_created_gte":since,"cursor":claim.review_readback_after}),
            result,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
