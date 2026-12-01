use crate::{
    commerce::audit_change::CommerceAudit,
    staff_actions::{AuditChange, Error},
};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
pub(super) struct Checkout {
    pub(super) id: Uuid,
    pub(super) account_id: Uuid,
    pub(super) created_at: OffsetDateTime,
    pub(super) updated_at: String,
    pub(super) state: String,
    pub(super) code: String,
    pub(super) environment: String,
    pub(super) coins: i64,
    pub(super) reason: Option<String>,
    pub(super) review_version: String,
    pub(super) requires_review: bool,
    pub(super) reviewed_at: Option<String>,
    minor_units: i64,
    currency: String,
    exponent: i16,
}

impl Checkout {
    pub(super) fn price(&self) -> String {
        oteryn_payments::coin::Price {
            exponent: u8::try_from(self.exponent).unwrap_or_default(),
            minor_units: self.minor_units,
            currency: self.currency.clone(),
        }
        .display()
    }
}

// An order reserves the intent UUID before Stripe creates the ledger row. A
// failed Stripe bind can also leave an unrelated intent occupying that UUID.
const CHECKOUTS: &str = "
    SELECT o.id,o.payer_account_id AS account_id,o.created_at,o.state,o.code,
           o.environment,o.coins,o.minor_units,o.currency,o.exponent,flag.reason,
           to_char(o.updated_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS') AS updated_at,
           version.observed AS review_version,
           review.observed IS DISTINCT FROM version.observed AS requires_review,
           to_char(review.updated_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS') AS reviewed_at
    FROM coin_purchase_orders o
    LEFT JOIN stripe_checkout_requests checkout ON checkout.order_id=o.id
    LEFT JOIN LATERAL (
        SELECT id,after->>'reason' AS reason FROM audit_log
        WHERE action='stripe.payment_review' AND actor IS NULL AND target=o.id::text
          AND after->>'reason' IN ('purchase_requote_required','provider_key_expiring',
                                  'merchant_mismatch','session_binding_mismatch','conflicting_reference')
        ORDER BY created_at DESC,id DESC LIMIT 1
    ) flag ON true
    CROSS JOIN LATERAL (
        SELECT encode(sha256(convert_to(jsonb_build_array(
            o.id,o.payer_account_id,o.payment_intent_id,o.revision,o.state,o.code,o.environment,
            o.coins,o.minor_units,o.currency,o.exponent,extract(epoch FROM o.updated_at),
            checkout.status,flag.id,flag.reason
        )::text,'UTF8')),'hex') AS observed
    ) version
    LEFT JOIN LATERAL (
        SELECT updated_at,result->>'review_version' AS observed FROM commerce_operations
        WHERE target_id=o.id AND command->>'kind'='reconcile'
          AND result->>'resolution_code'='checkout_evidence_reviewed'
        ORDER BY updated_at DESC,id DESC LIMIT 1
    ) review ON true
    WHERE o.review_required
      AND (checkout.status='review' OR NOT EXISTS (
          SELECT 1 FROM payment_intents WHERE id=o.payment_intent_id
      ))
      AND ($1::uuid IS NULL OR o.id=$1) AND ($2::uuid IS NULL OR o.payer_account_id=$2)
      AND (NOT $3 OR review.observed IS DISTINCT FROM version.observed)
      AND ($4::uuid IS NULL OR (o.created_at,o.id)<(SELECT created_at,id FROM payment_intents WHERE id=$4))
      AND ($5::uuid IS NULL OR (o.created_at,o.id)<(SELECT created_at,id FROM coin_purchase_orders WHERE id=$5))
    ORDER BY o.created_at DESC,o.id DESC LIMIT 26";

pub(super) async fn load(
    conn: &mut PgConnection,
    id: Option<Uuid>,
    account: Option<Uuid>,
    queue: bool,
    before: Option<Uuid>,
    before_order: Option<Uuid>,
) -> Result<Vec<Checkout>, sqlx::Error> {
    sqlx::query_as(CHECKOUTS)
        .bind(id)
        .bind(account)
        .bind(queue)
        .bind(before)
        .bind(before_order)
        .fetch_all(conn)
        .await
}

/// Once the checkout binds, its payment detail takes over the review URL.
pub(super) async fn bound_payment(pool: &PgPool, order: Uuid, payer: Uuid) -> Option<Uuid> {
    sqlx::query_scalar(
        "SELECT i.id FROM coin_purchase_orders o
         JOIN payment_intents i ON i.id=o.payment_intent_id AND i.account_id=o.payer_account_id
         LEFT JOIN stripe_checkout_requests c ON c.order_id=o.id
         WHERE o.id=$1 AND o.payer_account_id=$2 AND c.status IS DISTINCT FROM 'review'",
    )
    .bind(order)
    .bind(payer)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
}

pub(super) async fn record(
    conn: &mut PgConnection,
    order: Uuid,
    payer: Uuid,
    actor: Uuid,
    request_id: Uuid,
    version: String,
    hash: String,
) -> Result<Option<AuditChange>, Error> {
    // The staff guard already holds the payer account lock. Lock the order and
    // project its current evidence again before accepting the acknowledgement.
    crate::rbac::mutation_budget(conn).await?;
    sqlx::query(
        "SELECT id FROM coin_purchase_orders WHERE id=$1 AND payer_account_id=$2 FOR UPDATE",
    )
    .bind(order)
    .bind(payer)
    .execute(&mut *conn)
    .await?;
    let observed = load(conn, Some(order), Some(payer), false, None, None)
        .await?
        .pop()
        .ok_or(Error::Conflict)?;
    if observed.review_version != version {
        return Err(Error::Conflict);
    }
    let result = json!({
        "resolution_code": "checkout_evidence_reviewed",
        "order": order,
        "review_version": version,
    });
    let inserted = sqlx::query(
        "INSERT INTO commerce_operations(id,actor_id,target_id,command,reason_sha256,requires_approval,result,created_at,updated_at)
         VALUES($1,$2,$3,'{\"kind\":\"reconcile\"}',$4,false,$5,statement_timestamp(),statement_timestamp())
         ON CONFLICT DO NOTHING",
    )
    .bind(request_id)
    .bind(actor)
    .bind(order)
    .bind(&hash)
    .bind(&result)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Err(Error::Conflict);
    }
    Ok(Some(
        CommerceAudit::CheckoutReview {
            id: request_id,
            order,
            version,
        }
        .into(),
    ))
}
