use super::{Binding, Capture, Charge, capture_method};
use crate::stripe::webhook::{Service, stripe_id};
use crate::{
    Error,
    coin_store::audit_order,
    refund_policy::{
        CAPTURE_RECONCILED, DELIVERY_ATTEMPTS, JOB_KIND, Refund, verify_booked_debit_in,
    },
};
use oteryn_db::outbox::OffsetDateTime;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct Booking {
    job_id: Uuid,
    payload: Value,
    order_id: Uuid,
}

// The local Session and PaymentIntent are durable identifiers from the original
// checkout. Retrieve the exact Session, including both links to the capture,
// with the same credentials whose account Stripe authenticates.
#[derive(Deserialize)]
struct PaidSession {
    id: String,
    livemode: bool,
    mode: String,
    status: String,
    payment_status: String,
    client_reference_id: String,
    amount_total: i64,
    currency: String,
    payment_intent: PaidIntent,
}

#[derive(Deserialize)]
struct PaidIntent {
    id: String,
    livemode: bool,
    status: String,
    amount_received: i64,
    currency: String,
    latest_charge: CapturedCharge,
}

#[derive(Deserialize)]
struct CapturedCharge {
    #[serde(flatten)]
    charge: Charge,
    livemode: bool,
    created: i64,
}

impl Service {
    pub(in crate::stripe) async fn reconcile_booked_refund(
        &self,
        merchant: &str,
    ) -> Result<(), Error> {
        // Checkout and inbox recovery also run before the additive migration
        // is installed. The retry table and historical binding arrive together.
        let installed: bool =
            sqlx::query_scalar("SELECT to_regclass('stripe_refund_capture_retries') IS NOT NULL")
                .fetch_one(&self.provider.pool)
                .await?;
        if !installed {
            return Ok(());
        }
        let environment = &self.provider.environment;
        // Claim the readback independently of the delivery lease and POST
        // budget. An account unable to see a historical Session cannot delay
        // the original merchant's recovery.
        let booking = sqlx::query_as::<_, Booking>(
            "WITH candidate AS (
                SELECT j.id,j.payload,o.id AS order_id
                FROM outbox j
                JOIN coin_purchase_orders o ON o.id = CASE
                    WHEN pg_input_is_valid(j.idempotency_key, 'uuid') THEN j.idempotency_key::uuid END
                JOIN stripe_checkouts s ON s.order_id=o.id
                JOIN coin_purchase_quotes q ON q.id=o.quote_id
                JOIN wallet_incoming_capacity w ON w.id = CASE
                    WHEN pg_input_is_valid(j.payload->>'request_id', 'uuid')
                    THEN (j.payload->>'request_id')::uuid END
                LEFT JOIN stripe_checkout_requests r ON r.order_id=o.id
                LEFT JOIN stripe_refund_capture_retries retry ON retry.job_id=j.id AND retry.merchant=$3
                WHERE j.kind=$1 AND j.run_after<=now()
                  AND (j.state IN ('pending','dead') OR (j.state='running' AND j.leased_until<=now()))
                  AND o.environment=$2 AND o.receipt_id IS NOT NULL
                  AND w.account_id=o.payer_account_id AND s.captured_at IS NOT NULL
                  AND s.session_id IS NOT NULL AND s.payment_intent IS NOT NULL
                  AND j.payload->>'order'=o.id::text AND j.payload->>'intent'=o.payment_intent_id::text
                  AND (r.order_id IS NULL OR (r.environment=$2 AND r.merchant=$3 AND r.status='bound'))
                  AND COALESCE(q.maturity_policy->>'stripe_merchant',$3)=$3
                  AND NOT EXISTS (SELECT FROM stripe_capture_evidence c WHERE c.order_id=o.id)
                  AND COALESCE(retry.retry_at,'-infinity')<=now()
                ORDER BY COALESCE(retry.retry_at,j.run_after),j.id
                LIMIT 1 FOR UPDATE OF j SKIP LOCKED
             ), claimed AS (
                INSERT INTO stripe_refund_capture_retries(job_id,merchant,retry_at)
                SELECT id,$3,now()+interval '5 minutes' FROM candidate
                ON CONFLICT (job_id,merchant) DO UPDATE SET retry_at=EXCLUDED.retry_at
                WHERE stripe_refund_capture_retries.retry_at<=now()
                RETURNING job_id
             )
             SELECT job_id,payload,order_id FROM claimed JOIN candidate ON candidate.id=job_id",
        )
        .bind(JOB_KIND)
        .bind(environment)
        .bind(merchant)
        .fetch_optional(&self.provider.pool)
        .await?;
        let Some(booking) = booking else {
            return Ok(());
        };
        let refund: Refund =
            Refund::deserialize(&booking.payload).map_err(|_| Error::InvalidInput)?;
        let Some(binding) = self
            .booked_checkout(&self.provider.pool, booking.order_id, merchant)
            .await?
        else {
            return Ok(());
        };
        let capture = match self.read_booked_capture(merchant, &binding).await {
            Ok(capture) => capture,
            // Unavailable, mismatched or positively absent remote evidence is
            // retried without touching the job, the booking or its Wallet lot.
            Err(Error::InvalidInput | Error::Unavailable) => return Ok(()),
            Err(error) => return Err(error),
        };
        self.bind_booked_capture(merchant, booking, &refund, binding, capture)
            .await
    }

    async fn booked_checkout<'e>(
        &self,
        db: impl sqlx::PgExecutor<'e>,
        order: Uuid,
        merchant: &str,
    ) -> Result<Option<Binding>, sqlx::Error> {
        sqlx::query_as(
            "SELECT o.id AS order_id,o.payer_account_id AS payer,i.id AS intent,
                    s.session_id AS session,s.payment_intent,o.minor_units,o.currency,true AS delivered,
                    false AS terminal_before_credit
             FROM coin_purchase_orders o JOIN stripe_checkouts s ON s.order_id=o.id
             JOIN coin_purchase_quotes q ON q.id=o.quote_id
             JOIN payment_intents i ON i.id=o.payment_intent_id AND i.provider='stripe'
               AND i.provider_reference=s.session_id AND i.account_id=o.payer_account_id
               AND i.amount=o.minor_units AND i.currency=o.currency
             LEFT JOIN stripe_checkout_requests r ON r.order_id=o.id
             WHERE o.id=$1 AND o.environment=$2 AND o.receipt_id IS NOT NULL AND s.captured_at IS NOT NULL
               AND i.state IN ('succeeded','refunded','chargeback')
               AND COALESCE(q.maturity_policy->>'stripe_merchant',$3)=$3
               AND (r.order_id IS NULL OR (r.environment=$2 AND r.merchant=$3 AND r.status='bound'
                    AND r.request_key=i.id AND r.minor_units=o.minor_units AND r.currency=o.currency))
               AND NOT EXISTS (SELECT FROM stripe_capture_evidence c WHERE c.order_id=o.id)
             FOR UPDATE OF s",
        )
        .bind(order)
        .bind(&self.provider.environment)
        .bind(merchant)
        .fetch_optional(db)
        .await
    }

    async fn read_booked_capture(
        &self,
        merchant: &str,
        binding: &Binding,
    ) -> Result<Capture, Error> {
        let intent = binding
            .payment_intent
            .as_deref()
            .ok_or(Error::InvalidInput)?;
        if !stripe_id(&binding.session, "cs_") || !stripe_id(intent, "pi_") {
            return Err(Error::InvalidInput);
        }
        let resource = format!(
            "checkout/sessions/{}?expand%5B%5D=payment_intent.latest_charge",
            binding.session,
        );
        let (_, session): ((), PaidSession) = tokio::try_join!(
            self.provider.verify_merchant(merchant),
            self.provider.get(&resource),
        )?;
        let remote_intent = session.payment_intent;
        let captured = remote_intent.latest_charge;
        let charge = captured.charge;
        let live = self.provider.live;
        if session.id != binding.session
            || session.livemode != live
            || session.mode != "payment"
            || session.status != "complete"
            || session.payment_status != "paid"
            || session.client_reference_id != binding.order_id.to_string()
            || session.amount_total != binding.minor_units
            || !session.currency.eq_ignore_ascii_case(&binding.currency)
            || remote_intent.id != intent
            || remote_intent.livemode != live
            || remote_intent.status != "succeeded"
            || remote_intent.amount_received != binding.minor_units
            || !remote_intent
                .currency
                .eq_ignore_ascii_case(&binding.currency)
            || !stripe_id(&charge.id, "ch_")
            || charge.payment_intent != intent
            || captured.livemode != live
            || !charge.captured
            || charge.status != "succeeded"
            || charge.amount != binding.minor_units
            || charge.amount_captured != binding.minor_units
            || !charge.currency.eq_ignore_ascii_case(&binding.currency)
            || captured.created <= 0
        {
            return Err(Error::InvalidInput);
        }
        let (method, market, authentication) = capture_method(&charge.payment_method_details);
        Ok(Capture {
            id: charge.id,
            timestamp: captured.created,
            method,
            market,
            authentication,
        })
    }

    async fn bind_booked_capture(
        &self,
        merchant: &str,
        booking: Booking,
        refund: &Refund,
        observed: Binding,
        capture: Capture,
    ) -> Result<(), Error> {
        let mut tx = self.provider.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        // Signed events lock the checkout binding before applying payment
        // transitions. Take the same locks in that order, then recheck the job.
        sqlx::query("SELECT order_id FROM stripe_checkout_requests WHERE order_id=$1 FOR UPDATE")
            .bind(booking.order_id)
            .execute(&mut *tx)
            .await?;
        let environment = &self.provider.environment;
        if !verify_booked_debit_in(&mut tx, refund, environment).await? {
            return Ok(());
        }
        let Some(binding) = self
            .booked_checkout(&mut *tx, booking.order_id, merchant)
            .await?
        else {
            return Ok(());
        };
        let Some(intent) = binding.payment_intent.as_deref() else {
            return Ok(());
        };
        if binding.session != observed.session
            || binding.payment_intent != observed.payment_intent
            || binding.minor_units != observed.minor_units
            || binding.currency != observed.currency
        {
            return Ok(());
        }
        let job: Option<(String, i32, i32, bool)> = sqlx::query_as(
            "SELECT state,attempts,max_attempts,EXISTS (
                 SELECT FROM audit_log WHERE request_id=$5 AND target=$4
                   AND action='coin_purchase.refund_attempted'
             ) FROM outbox WHERE id=$1 AND payload=$2 AND kind=$3
               AND idempotency_key=$4
               AND (state IN ('pending','dead') OR (state='running' AND leased_until<=now()))
             FOR UPDATE",
        )
        .bind(booking.job_id)
        .bind(&booking.payload)
        .bind(JOB_KIND)
        .bind(refund.order.to_string())
        .bind(refund.request_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((state, attempts, max_attempts, attempted)) = job else {
            return Ok(());
        };
        let timestamp = OffsetDateTime::from_unix_timestamp(capture.timestamp)
            .map_err(|_| Error::InvalidInput)?;
        let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *tx)
            .await?;
        if timestamp > now {
            return Ok(());
        }

        sqlx::query(
            "INSERT INTO stripe_checkout_requests
                (order_id,environment,merchant,request_key,minor_units,currency,status,request_body,historical_capture_binding)
             VALUES($1,$2,$3,$4,$5,$6,'bound','',true) ON CONFLICT (order_id) DO NOTHING",
        )
        .bind(binding.order_id)
        .bind(environment)
        .bind(merchant)
        .bind(binding.intent)
        .bind(binding.minor_units)
        .bind(&binding.currency)
        .execute(&mut *tx)
        .await?;
        if !self
            .record_capture(&mut tx, merchant, &binding, intent, &capture)
            .await?
        {
            return Ok(());
        }

        // An attempt is recorded before any provider POST, including by the
        // versions that could book this debit. Only revive a dead job that
        // never reached that boundary. Keep the attempt number monotonic so
        // an expired owner's acknowledgement cannot match a future lease.
        // Also catch a final expired claim before the worker marks it dead.
        let exhausted = state == "dead" || attempts >= max_attempts;
        let revived = exhausted && !attempted && attempts < 100;
        if revived {
            sqlx::query(
                "UPDATE outbox SET state='pending',max_attempts=LEAST(100,attempts+$2),
                     leased_until=NULL,run_after=now(),last_error=NULL,updated_at=now()
                 WHERE id=$1",
            )
            .bind(booking.job_id)
            .bind(DELIVERY_ATTEMPTS)
            .execute(&mut *tx)
            .await?;
        }
        audit_order(
            &mut tx,
            None,
            CAPTURE_RECONCILED,
            &refund.order.to_string(),
            refund.request_id,
            json!({"job": booking.job_id, "state": state, "attempts": attempts}),
            json!({"environment": environment, "merchant": merchant, "session": binding.session,
                   "payment_intent": intent, "capture": capture.id, "revived": revived, "read_only": exhausted && attempted}),
        )
        .await?;
        sqlx::query("DELETE FROM stripe_refund_capture_retries WHERE job_id=$1")
            .bind(booking.job_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
