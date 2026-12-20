//! Operator reconciliation for legacy Commerce and sandbox exact-lot refunds.
//! Revive the original outbox job so the domain worker keeps its existing key.
use super::*;
use sqlx::PgConnection;

/// Rows revived per run; a larger backlog needs another run.
pub const RECONCILE_BATCH: i64 = 100;

/// An unsettled refund whose outbox job is dead, as found before any change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadRefund {
    pub operation: Uuid,
    pub job: Uuid,
    pub state: String,
    pub attempt: Option<Uuid>,
}

/// Finds unsettled Commerce or sandbox exact-lot refunds with a dead job and,
/// unless `dry_run`, returns that same job (same key and payload) to `pending` with
/// its attempts reset, writing one `commerce.refund.reconciled` audit row per
/// revival in the same transaction. A refund refused by the provider, or whose intent the payment ledger
/// already shows refunded (also before a chargeback), is left untouched. A `refunding` row is skipped while its
/// claim is live under the delivery path's own staleness rule. The actor must
/// be an active staff account holding payment reconciliation.
pub async fn reconcile_dead_refunds(
    pool: &PgPool,
    actor: Uuid,
    dry_run: bool,
) -> Result<Vec<DeadRefund>, Error> {
    reconcile_dead_refunds_with_lookup(pool, actor, dry_run, |key| std::env::var(key).ok()).await
}

pub(super) async fn reconcile_dead_refunds_with_lookup(
    pool: &PgPool,
    actor: Uuid,
    dry_run: bool,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Vec<DeadRefund>, Error> {
    if actor.is_nil() {
        return Err(Error::Denied);
    }
    let mut tx = pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    rbac::lock_accounts_and_mutation(&mut tx, &[actor]).await?;
    authorize_operator(&mut tx, actor).await?;
    // Dispatch, definitive refusal and verified settlement all resolve delivery.
    let mut found: Vec<(Uuid, Uuid, String, Option<Uuid>)> = sqlx::query_as(
        "SELECT r.operation_id,o.id,r.state,r.attempt_id
         FROM commerce_refunds r
         JOIN commerce_operations op ON op.id=r.operation_id
         JOIN payment_intents i ON i.id=r.intent_id
         JOIN outbox o ON o.kind='commerce.refund' AND o.idempotency_key=r.intent_id::text
                      AND o.payload->>'operation'=r.operation_id::text
         WHERE o.state='dead' AND r.provider_reference IS NULL
           AND op.result->>'refund_outcome' IS DISTINCT FROM 'refused'
           AND i.state<>'refunded' AND NOT (i.state='chargeback' AND EXISTS(
               SELECT 1 FROM payment_events WHERE intent_id=i.id AND state='refunded'
           ))
           AND NOT (r.state='refunding' AND r.claimed_at > now() - make_interval(secs => $1))
         ORDER BY r.operation_id LIMIT $2 FOR UPDATE OF r,o",
    )
    .bind(REFUND_CLAIM_STALE_AFTER.as_secs_f64())
    .bind(RECONCILE_BATCH)
    .fetch_all(&mut *tx)
    .await?;
    // Stripe has its own provider readback and idempotency window. Sandbox
    // delivery is deterministic and already validates the original booking.
    let settings = oteryn_payments::coin::CoinSettings::from_lookup(&lookup);
    if found.len() < RECONCILE_BATCH as usize
        && settings.enabled
        && lookup("OTERYN_REFUNDS_ENABLED").as_deref() == Some("true")
    {
        found.extend(
            sandbox_dead_refunds(
                &mut tx,
                &settings.environment,
                RECONCILE_BATCH - found.len() as i64,
            )
            .await?,
        );
    }
    let found: Vec<DeadRefund> = found
        .into_iter()
        .map(|(operation, job, state, attempt)| DeadRefund {
            operation,
            job,
            state,
            attempt,
        })
        .collect();
    if dry_run {
        tx.rollback().await?;
        return Ok(found);
    }
    for refund in &found {
        sqlx::query("UPDATE outbox SET state='pending',attempts=0,run_after=now(),leased_until=NULL,updated_at=now() WHERE id=$1 AND state='dead'")
            .bind(refund.job).execute(&mut *tx).await?;
        audit::append(
            &mut tx,
            audit::Entry {
                context: audit::AuditContext {
                    actor: Some(actor),
                    request_id: refund.operation,
                },
                action: "commerce.refund.reconciled",
                target: &refund.operation.to_string(),
                before: json!({"state":refund.state,"attempt_id":refund.attempt,"job":refund.job,"job_state":"dead"}),
                after: json!({"operation":refund.operation,"job":refund.job,"job_state":"pending"}),
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(found)
}

async fn sandbox_dead_refunds(
    db: &mut PgConnection,
    environment: &str,
    limit: i64,
) -> Result<Vec<(Uuid, Uuid, String, Option<Uuid>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT w.id,j.id,o.state,NULL::uuid
         FROM outbox j
         JOIN coin_purchase_orders o ON o.id::text=j.idempotency_key
         JOIN payment_intents i ON i.id=o.payment_intent_id AND i.account_id=o.payer_account_id
           AND i.amount=o.minor_units AND i.currency=o.currency
         JOIN wallet_lot_allocations a ON a.purchase_id=o.id
         JOIN wallet_operations w ON w.id=a.operation_id AND w.reference_id=o.id
           AND w.account_id=o.payer_account_id AND w.amount=-a.coins
           AND w.reason='coin-purchase-refund'
         JOIN wallet_incoming_capacity c ON c.id=w.id AND c.account_id=w.account_id
           AND c.amount=a.coins
         WHERE j.kind=$1 AND j.state='dead'
           AND i.provider='test' AND i.state='succeeded'
           AND o.environment=$3 AND o.state='paid' AND NOT o.review_required
           AND j.payload=jsonb_build_object(
             'request_id',w.id,'order',o.id,'intent',i.id,'coins',a.coins,'amount',
             jsonb_build_object('minor_units',floor(o.minor_units::numeric*a.coins/o.coins),
                                'currency',o.currency))
           AND NOT EXISTS (
             SELECT FROM audit_log l WHERE l.request_id=w.id AND l.action IN (
               'coin_purchase.refund_dispatched','coin_purchase.refund_refused',
               'coin_purchase.refund_superseded'))
         ORDER BY w.id LIMIT $2 FOR UPDATE OF j",
    )
    .bind(oteryn_payments::refund_policy::JOB_KIND)
    .bind(limit)
    .bind(environment)
    .fetch_all(db)
    .await
}

async fn authorize_operator(db: &mut sqlx::PgConnection, actor: Uuid) -> Result<(), Error> {
    let permissions = [
        rbac::Permission::Access.as_str(),
        rbac::Permission::ReconcilePayments.as_str(),
    ];
    let permitted: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND status='active') AND (SELECT count(DISTINCT rp.permission) FROM account_roles ar JOIN role_permissions rp ON rp.role_id=ar.role_id WHERE ar.account_id=$1 AND rp.permission=ANY($2))=cardinality($2)")
        .bind(actor).bind(&permissions[..]).fetch_one(db).await?;
    if !permitted {
        return Err(Error::Denied);
    }
    Ok(())
}

/// The operator has checked the original request with Stripe support. A fresh
/// provider readback and the unchanged expired booking must corroborate it.
pub async fn close_expired_coin_refund(
    pool: &PgPool,
    actor: Uuid,
    job: Uuid,
    evidence: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<(), Error> {
    use oteryn_payments::{Error as PaymentError, refund_policy};

    fn map_error(error: PaymentError) -> Error {
        match error {
            PaymentError::Disabled => Error::Disabled,
            PaymentError::AccountDenied => Error::Denied,
            PaymentError::InvalidInput => Error::Invalid,
            PaymentError::IllegalTransition => Error::Conflict,
            PaymentError::Database(error) => Error::Storage(error),
            _ => Error::Unavailable,
        }
    }

    refund_policy::validate_evidence_reference(evidence).map_err(map_error)?;
    let dispatch = refund_policy::Dispatch::configured_operator(pool.clone(), lookup)
        .ok_or(Error::Disabled)?;
    let mut db = pool.acquire().await?;
    authorize_operator(&mut db, actor).await?;
    drop(db);
    let proof = dispatch
        .verify_expired_unpaid(job)
        .await
        .map_err(map_error)?;

    let mut tx = pool.begin().await?;
    rbac::lock_accounts_and_mutation(&mut tx, &[actor, proof.payer()]).await?;
    authorize_operator(&mut tx, actor).await?;
    dispatch
        .close_expired_unpaid_in(&mut tx, proof, actor, evidence)
        .await
        .map_err(map_error)?;
    tx.commit().await?;
    Ok(())
}
