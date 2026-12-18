//! Read-only provider verification and transactional settlement for the operator CLI.
use super::*;

const ACTION: &str = "coin_purchase.expired_refund_closed_unpaid";
pub(crate) const UNPAID_CODE: &str = "COIN_ORDER_REFUND_UNPAID";

#[derive(sqlx::FromRow)]
struct Candidate {
    payer: Uuid,
    payload: Value,
    state: String,
}

/// A merchant-bound readback for one expired job. The contents are private so
/// a caller cannot supply a provider result from command-line input.
#[derive(Debug)]
pub struct ExpiredRefund {
    refund: Refund,
    payer: Uuid,
    job: Uuid,
    capture: RefundReadback,
    refunded: Option<i64>,
    checked_at: std::time::Instant,
}

impl ExpiredRefund {
    pub fn payer(&self) -> Uuid {
        self.payer
    }
}

pub fn validate_evidence_reference(reference: &str) -> Result<(), Error> {
    if (8..=128).contains(&reference.len())
        && reference
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        Ok(())
    } else {
        Err(Error::InvalidInput)
    }
}

impl Dispatch {
    /// Console settlement requires payments and voluntary refunds to be enabled,
    /// independently of the settlement-only configuration used by the worker.
    pub fn configured_operator(
        pool: PgPool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        if lookup("OTERYN_PAYMENTS_ENABLED").as_deref() != Some("true")
            || lookup("OTERYN_REFUNDS_ENABLED").as_deref() != Some("true")
            || CoinSettings::from_lookup(&lookup).enabled
        {
            return None;
        }
        Self::configured_stripe(pool, lookup)
    }

    /// Call after authorizing a reconciliation operator. The Stripe reads run
    /// without mutation locks. Settlement rechecks the binding and local evidence.
    pub async fn verify_expired_unpaid(&self, job: Uuid) -> Result<ExpiredRefund, Error> {
        let stripe = self.stripe.as_ref().ok_or(Error::Disabled)?;
        let merchant = stripe.merchant().ok_or(Error::Disabled)?;
        let mut db = self.pool.acquire().await?;
        let candidate = expired_job(&mut db, job, &self.environment, merchant, false).await?;
        let refund = Refund::from_payload(&candidate.payload.to_string())?;
        let capture = self.bound_capture(&mut db, stripe, &refund).await?;
        drop(db);
        let checked_at = std::time::Instant::now();
        let refunded = if candidate.state == "dead" {
            Some(stripe.read_unpaid_refund(&capture, &refund).await?)
        } else {
            // A committed operator replay is verified locally even if Stripe
            // is unreachable or the capture has had new activity since then.
            None
        };
        Ok(ExpiredRefund {
            refund,
            payer: candidate.payer,
            job,
            capture,
            refunded,
            checked_at,
        })
    }

    /// The caller must keep the payer, operator and RBAC writer fence locked
    /// after reauthorizing the operator on this transaction.
    pub async fn close_expired_unpaid_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        proof: ExpiredRefund,
        actor: Uuid,
        evidence: &str,
    ) -> Result<(), Error> {
        validate_evidence_reference(evidence)?;
        if actor == proof.payer || actor.is_nil() {
            return Err(Error::AccountDenied);
        }
        let stripe = self.stripe.as_ref().ok_or(Error::Disabled)?;
        let merchant = stripe.merchant().ok_or(Error::Disabled)?;
        let refund = &proof.refund;
        let purchase =
            lock_delivery_in(tx, refund, &self.environment, Some(crate::stripe::NAME)).await?;
        let candidate = expired_job(tx, proof.job, &self.environment, merchant, true).await?;
        if candidate.payer != purchase.payer_account_id
            || candidate.payer != proof.payer
            || Refund::from_payload(&candidate.payload.to_string())? != *refund
            || self.bound_capture(tx, stripe, refund).await? != proof.capture
        {
            return Err(Error::IllegalTransition);
        }
        let disposition = json!({
            "job": proof.job, "evidence_reference": evidence, "merchant": merchant,
            "environment": self.environment, "capture": proof.capture.capture_id,
            "amount": refund.amount, "coins": refund.coins,
        });
        if candidate.state == "done" {
            let replay: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM audit_log WHERE request_id=$1 AND target=$2
                 AND action=$3 AND actor=$4 AND after=$5)",
            )
            .bind(refund.request_id)
            .bind(refund.order.to_string())
            .bind(ACTION)
            .bind(actor)
            .bind(&disposition)
            .fetch_one(&mut **tx)
            .await?;
            return if replay {
                Ok(())
            } else {
                Err(Error::IllegalTransition)
            };
        }
        if proof.checked_at.elapsed() > std::time::Duration::from_secs(10)
            || payout_in(tx, refund.order, refund.request_id)
                .await?
                .is_some()
        {
            return Err(Error::IllegalTransition);
        }
        let provider_total = proof.refunded.ok_or(Error::IllegalTransition)?;
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
            .bind(proof.payer)
            .execute(&mut **tx)
            .await?;
        crate::stripe::lock_financial_evidence(tx, &proof.capture.payment_intent).await?;
        let pending_loss: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM stripe_verified_events
             WHERE environment=$1 AND merchant=$2 AND outcome IN ('pending','review')
               AND effect->>'payment_intent'=$3 AND effect->'action'->'Refund'->>'capture'=$4)",
        )
        .bind(&self.environment)
        .bind(merchant)
        .bind(&proof.capture.payment_intent)
        .bind(&proof.capture.capture_id)
        .fetch_one(&mut **tx)
        .await?;
        let (local_total, _, _) =
            crate::coin_store::capture_principal_in(tx, refund.order, purchase.minor_units).await?;
        if pending_loss || local_total != provider_total {
            return Err(Error::IllegalTransition);
        }

        let outcome = RefundOutcome::Refused(format!("operator-evidence:{evidence}"));
        if refund.coins == 0 {
            settle_pre_credit_in(tx, &purchase, refund, outcome).await?;
        } else {
            settle_in(tx, &purchase, refund, outcome).await?;
        }
        sqlx::query("UPDATE coin_purchase_orders SET code=$2 WHERE id=$1 AND code=$3")
            .bind(refund.order)
            .bind(UNPAID_CODE)
            .bind(REFUSED_CODE)
            .execute(&mut **tx)
            .await?;
        audit_order(
            tx,
            Some(actor),
            ACTION,
            &refund.order.to_string(),
            refund.request_id,
            json!({"job_state":"dead","provider_refunded_minor_units":provider_total}),
            disposition,
        )
        .await?;
        sqlx::query("UPDATE outbox SET state='done',last_error=NULL,leased_until=NULL,updated_at=now() WHERE id=$1")
            .bind(proof.job).execute(&mut **tx).await?;
        Ok(())
    }
}

async fn expired_job(
    db: &mut PgConnection,
    job: Uuid,
    environment: &str,
    merchant: &str,
    lock: bool,
) -> Result<Candidate, Error> {
    let mut query = QueryBuilder::new(
        "SELECT o.payer_account_id AS payer,j.payload,j.state FROM outbox j
         JOIN coin_purchase_orders o ON o.id::text=j.idempotency_key
         JOIN stripe_capture_evidence c ON c.order_id=o.id
         WHERE j.id=",
    );
    query.push_bind(job)
        .push(" AND j.kind=").push_bind(JOB_KIND)
        .push(" AND o.environment=").push_bind(environment)
        .push(" AND c.environment=o.environment AND c.merchant=").push_bind(merchant)
        .push(" AND j.payload->>'order'=j.idempotency_key AND j.payload->>'intent'=o.payment_intent_id::text
                AND j.state IN ('dead','done') AND (j.leased_until IS NULL OR j.leased_until<=clock_timestamp())
                AND (SELECT max(a.created_at) FROM audit_log a WHERE a.target=o.id::text
                     AND a.request_id=CASE WHEN pg_input_is_valid(j.payload->>'request_id','uuid')
                                          THEN (j.payload->>'request_id')::uuid END
                     AND a.action='coin_purchase.refund_attempted')<=clock_timestamp()-interval '24 hours'");
    if lock {
        query.push(" FOR UPDATE OF j");
    }
    query
        .build_query_as()
        .fetch_optional(db)
        .await?
        .ok_or(Error::IllegalTransition)
}
