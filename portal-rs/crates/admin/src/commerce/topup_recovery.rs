//! Staff recovery for exhausted browser top-up delivery.
use super::{
    Command, Commerce, Effects, Error, Flags, audit,
    http::{Locale, failure},
    rbac, valid_id,
};
use axum::{
    Extension, Form,
    extract::{
        Path, State,
        rejection::{FormRejection, PathRejection},
    },
    http::HeaderMap,
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::sync::Arc;
use uuid::Uuid;

const RETRY_ATTEMPTS: i32 = 3;
// outbox.max_attempts has a schema limit of 100. Retain the attempt number
// because the worker also uses it as the lease generation.
const MAX_ATTEMPTS: i32 = 100;
const PAGE_SIZE: usize = 50;

pub(super) fn enabled(flags: Flags) -> bool {
    flags.enabled && flags.payments && flags.wallet
}

#[derive(sqlx::FromRow)]
pub(super) struct Candidate {
    pub intent: Uuid,
    pub checkout: Uuid,
    pub job: Uuid,
    pub attempts: i32,
    max_attempts: i32,
    account: Uuid,
}

// Used both for discovery and for revalidation after the mutation locks. The
// exact JSON text matches the worker's typed payload, including integer units.
// A definitive provider refusal releases the same fence as approved_refund_in.
const CANDIDATES: &str = "
    SELECT p.id AS intent, t.operation_id AS checkout, j.id AS job, j.attempts,
           j.max_attempts, p.account_id AS account
    FROM payment_intents p
    JOIN store_web_topups t ON (
        t.payment_intent_id=p.id OR (t.payment_intent_id IS NULL AND t.intended_payment_intent_id=p.id)
    )
        AND (t.intended_payment_intent_id IS NULL OR t.intended_payment_intent_id=p.id)
        AND (t.account_id,t.minor_units,t.currency)=(p.account_id,p.amount,p.currency)
    LEFT JOIN outbox original ON original.kind='wallet.top_up' AND original.idempotency_key=p.id::text
    LEFT JOIN commerce_refunds r ON r.intent_id=p.id
    LEFT JOIN commerce_operations o ON o.id=r.operation_id
    LEFT JOIN outbox replacement ON replacement.kind='wallet.top_up'
        AND replacement.idempotency_key='refund-refused:' || o.id::text
    JOIN outbox j ON j.id=COALESCE(replacement.id,original.id)
    WHERE p.id>$1 AND p.account_id<>$2 AND ($3::uuid IS NULL OR p.id=$3)
      AND p.state='succeeded' AND j.state='dead' AND j.leased_until IS NULL
      AND j.attempts>=j.max_attempts AND j.attempts<$4
      AND (r.intent_id IS NULL OR (r.provider_reference IS NULL AND o.result->>'refund_outcome'='refused'))
      AND (replacement.id IS NULL OR (
          (r.account_id,r.amount,r.currency,r.provider,o.target_id)=(p.account_id,p.amount,p.currency,p.provider,p.id)
          AND (original.id IS NULL OR (original.state IN ('dead','done') AND original.leased_until IS NULL))
      ))
      AND j.payload::text=jsonb_build_object(
        'intent_id',p.id,'account_id',p.account_id,'amount',p.amount,'currency',p.currency)::text
      AND EXISTS (
        SELECT FROM invoices i WHERE i.intent_id=p.id
          AND (i.account_id,i.amount,i.currency)=(p.account_id,p.amount,p.currency)
      )
      AND NOT EXISTS (
        SELECT FROM store_web_topups other WHERE other.operation_id<>t.operation_id
          AND (other.payment_intent_id=p.id OR other.intended_payment_intent_id=p.id)
      )
      AND NOT EXISTS (SELECT FROM coin_purchase_orders c WHERE c.payment_intent_id=p.id)
      AND NOT EXISTS (SELECT FROM wallet_operations w WHERE w.id=p.id)
    ORDER BY p.id LIMIT $5";

pub(super) async fn list(
    pool: &PgPool,
    actor: Uuid,
    after: Option<Uuid>,
) -> Result<(Vec<Candidate>, Option<Uuid>), Error> {
    let mut rows: Vec<Candidate> = sqlx::query_as(CANDIDATES)
        .bind(after.unwrap_or(Uuid::nil()))
        .bind(actor)
        .bind(Option::<Uuid>::None)
        .bind(MAX_ATTEMPTS)
        .bind(PAGE_SIZE as i64 + 1)
        .fetch_all(pool)
        .await?;
    let next = if rows.len() > PAGE_SIZE {
        rows.truncate(PAGE_SIZE);
        rows.last().map(|row| row.intent)
    } else {
        None
    };
    Ok((rows, next))
}

async fn candidate(db: &mut PgConnection, actor: Uuid, intent: Uuid) -> Result<Candidate, Error> {
    sqlx::query_as(CANDIDATES)
        .bind(Uuid::nil())
        .bind(actor)
        .bind(intent)
        .bind(MAX_ATTEMPTS)
        .bind(1_i64)
        .fetch_optional(db)
        .await?
        .ok_or(Error::Conflict)
}

#[derive(Deserialize)]
pub(super) struct Retry {
    checkout: Uuid,
    job: Uuid,
    attempts: i32,
    note: String,
}

pub(super) async fn requeue<A: rbac::AccountStateReader, E: Effects>(
    State(service): State<Arc<Commerce<A, E>>>,
    Extension(context): Extension<rbac::CheckContext>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    input: Result<Form<Retry>, FormRejection>,
) -> Response {
    let locale = Locale::from_headers(&headers);
    let (Ok(Path(intent)), Ok(Form(input))) = (path, input) else {
        return failure(locale, Error::Invalid);
    };
    match requeue_in(&service, context, intent, input).await {
        Ok(()) => Redirect::to(super::payment_reconciliation::URL).into_response(),
        Err(error) => failure(locale, error),
    }
}

async fn requeue_in<A: rbac::AccountStateReader, E: Effects>(
    service: &Commerce<A, E>,
    context: rbac::CheckContext,
    intent: Uuid,
    input: Retry,
) -> Result<(), Error> {
    if !enabled(service.flags) {
        return Err(Error::Disabled);
    }
    let note = input.note.trim();
    if !valid_id(intent)
        || !valid_id(input.checkout)
        || !valid_id(input.job)
        || !(1..MAX_ATTEMPTS).contains(&input.attempts)
        || !(10..=500).contains(&note.chars().count())
        || note.contains('\0')
    {
        return Err(Error::Invalid);
    }
    service.authorize(context, &Command::Reconcile).await?;
    let mut tx = service.pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    let account: Uuid =
        sqlx::query_scalar("SELECT account_id FROM payment_intents WHERE id=$1 AND account_id<>$2")
            .bind(intent)
            .bind(context.account)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::Conflict)?;
    let (checkout, job) = (input.checkout, input.job);

    // The worker and refund approvals share the account -> intent -> checkout
    // order. Claiming the outbox commits before the worker acquires these locks.
    rbac::lock_accounts_resources_and_mutation_with::<Error, _>(
        &mut tx,
        &[context.account, account],
        move |db| {
            Box::pin(async move {
                sqlx::query(
                    "SELECT id FROM payment_intents WHERE id=$1 AND account_id=$2 FOR UPDATE",
                )
                .bind(intent)
                .bind(account)
                .fetch_optional(&mut *db)
                .await?
                .ok_or(Error::Conflict)?;
                // Completed outbox rows may be pruned before a replay.
                sqlx::query(
                    "SELECT operation_id FROM store_web_topups WHERE operation_id=$1 AND account_id=$2
                       AND (payment_intent_id=$3 OR intended_payment_intent_id=$3) FOR UPDATE",
                )
                .bind(checkout)
                .bind(account)
                .bind(intent)
                .execute(&mut *db)
                .await?;
                sqlx::query(
                    "SELECT id FROM outbox WHERE id=$1 AND kind='wallet.top_up' AND
                       (idempotency_key=$2::uuid::text OR idempotency_key=(
                           SELECT 'refund-refused:' || operation_id::text
                           FROM commerce_refunds WHERE intent_id=$2
                       )) FOR UPDATE",
                )
                .bind(job)
                .bind(intent)
                .execute(db)
                .await?;
                Ok(())
            })
        },
    )
    .await?;
    service
        .authorize_in(&mut tx, context, &Command::Reconcile)
        .await?;

    // The audit row is committed atomically with the requeue. The attempt
    // generation in the submitted form identifies the original budget grant.
    let note_hash = format!("{:x}", Sha256::digest(note));
    let replayed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM audit_log WHERE action='wallet.top_up.requeued'
         AND actor=$1 AND target=$2 AND before->'attempts'=to_jsonb($3::int)
         AND after @> jsonb_build_object('job',$4::uuid,'checkout',$5::uuid,'note_sha256',$6::text))",
    )
    .bind(context.account)
    .bind(intent.to_string())
    .bind(input.attempts)
    .bind(job)
    .bind(checkout)
    .bind(&note_hash)
    .fetch_one(&mut *tx)
    .await?;
    if replayed {
        service
            .authorize_in(&mut tx, context, &Command::Reconcile)
            .await?;
        tx.commit().await?;
        return Ok(());
    }

    let current = candidate(&mut tx, context.account, intent).await?;
    if current.account != account
        || current.checkout != input.checkout
        || current.job != input.job
        || current.attempts != input.attempts
    {
        return Err(Error::Conflict);
    }
    let max_attempts = (current.attempts + RETRY_ATTEMPTS).min(MAX_ATTEMPTS);
    let written = sqlx::query(
        "UPDATE outbox SET state='pending', max_attempts=$2, run_after=now(), updated_at=now()
         WHERE id=$1 AND state='dead' AND leased_until IS NULL AND attempts=$3 AND max_attempts=$4",
    )
    .bind(current.job)
    .bind(max_attempts)
    .bind(current.attempts)
    .bind(current.max_attempts)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if written != 1 {
        return Err(Error::Conflict);
    }
    audit::append(
        &mut tx,
        audit::Entry {
            context: audit::AuditContext {
                actor: Some(context.account),
                request_id: Uuid::now_v7(),
            },
            action: "wallet.top_up.requeued",
            target: &intent.to_string(),
            before: json!({"state":"dead","attempts":current.attempts,"max_attempts":current.max_attempts}),
            after: json!({
                "state":"pending","job":current.job,"checkout":current.checkout,
                "max_attempts":max_attempts,"note_sha256":note_hash,
            }),
        },
    )
    .await?;
    service
        .authorize_in(&mut tx, context, &Command::Reconcile)
        .await?;
    tx.commit().await?;
    Ok(())
}
