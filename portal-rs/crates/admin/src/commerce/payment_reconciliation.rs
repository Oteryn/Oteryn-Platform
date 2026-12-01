use super::{
    Command, Commerce, Effects, Error, audit,
    http::{Locale, failure},
    rbac, topup_recovery, valid_id,
};
use askama::Template;
use axum::{
    Extension, Form,
    extract::{
        Path, Query, State,
        rejection::{FormRejection, PathRejection, QueryRejection},
    },
    http::HeaderMap,
    response::{IntoResponse, Redirect, Response},
};
use oteryn_web::session::BrowserSession;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::types::Json;
use std::sync::Arc;
use uuid::Uuid;

pub(super) const URL: &str = "/admin/commerce/reconciliation";

#[derive(sqlx::FromRow)]
struct Discrepancy {
    id: Uuid,
    environment: String,
    merchant: String,
    kind: String,
    reference: String,
    reason: String,
    local_evidence: Option<Json<Evidence>>,
    provider_evidence: Option<Json<Evidence>>,
}

#[derive(Deserialize)]
struct Evidence {
    fact: Amount,
    order_id: Option<Uuid>,
    reversal_amount: Option<i64>,
    statement: Option<Statement>,
}

#[derive(Deserialize)]
struct Amount {
    amount: i64,
    currency: String,
    binding: Option<String>,
    status: Option<String>,
}

#[derive(Deserialize)]
struct Statement {
    count: usize,
    net: Option<i64>,
    digest: String,
}

#[derive(Template)]
#[template(
    path = "commerce/payment_reconciliation.html",
    config = "src/commerce/askama.toml"
)]
struct Page {
    locale: Locale,
    csrf: String,
    coverage_incomplete: bool,
    rows: Vec<Discrepancy>,
    next: Option<Uuid>,
    topups: Option<Vec<topup_recovery::Candidate>>,
    topups_next: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Filter {
    after: Option<Uuid>,
    topups_after: Option<Uuid>,
}

pub(super) async fn page<A: rbac::AccountStateReader, E: Effects>(
    State(service): State<Arc<Commerce<A, E>>>,
    Extension(context): Extension<rbac::CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    filter: Result<Query<Filter>, QueryRejection>,
) -> Response {
    let locale = Locale::from_headers(&headers);
    if let Err(error) = service.authorize(context, &Command::Reconcile).await {
        return failure(locale, error);
    }
    let Ok(Query(filter)) = filter else {
        return failure(locale, Error::Invalid);
    };
    let coverage_incomplete = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM payment_reconciliation_coverage)
             OR EXISTS (SELECT FROM payment_reconciliation_coverage
                        WHERE progress IS NOT NULL OR
                              covered_through < date_trunc('hour', clock_timestamp(), 'UTC')
                                                - interval '2 hours')",
    )
    .fetch_one(&service.pool)
    .await;
    let coverage_incomplete = match coverage_incomplete {
        Ok(value) => value,
        Err(error) => return failure(locale, error.into()),
    };
    let rows = sqlx::query_as(
        "SELECT id, environment, merchant, kind, reference, reason, local_evidence, provider_evidence
         FROM payment_reconciliation_discrepancies WHERE resolved_at IS NULL AND id > $1
         ORDER BY id LIMIT 51",
    )
    .bind(filter.after.unwrap_or(Uuid::nil()))
    .fetch_all(&service.pool)
    .await;
    let mut rows: Vec<Discrepancy> = match rows {
        Ok(rows) => rows,
        Err(error) => return failure(locale, error.into()),
    };
    let next = if rows.len() > 50 {
        rows.truncate(50);
        rows.last().map(|row| row.id)
    } else {
        None
    };
    let (topups, topups_next) = if topup_recovery::enabled(service.flags) {
        match topup_recovery::list(&service.pool, context.account, filter.topups_after).await {
            Ok((rows, next)) => (Some(rows), next),
            Err(error) => return failure(locale, error),
        }
    } else {
        (None, None)
    };
    let Ok(csrf) = session.csrf_token().await else {
        return failure(locale, Error::Unavailable);
    };
    oteryn_web::render(&Page {
        locale,
        csrf,
        coverage_incomplete,
        rows,
        next,
        topups,
        topups_next,
    })
}

#[derive(Deserialize)]
pub(super) struct Resolution {
    note: String,
}

pub(super) async fn resolve<A: rbac::AccountStateReader, E: Effects>(
    State(service): State<Arc<Commerce<A, E>>>,
    Extension(context): Extension<rbac::CheckContext>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    input: Result<Form<Resolution>, FormRejection>,
) -> Response {
    let locale = Locale::from_headers(&headers);
    let (Ok(Path(id)), Ok(Form(input))) = (path, input) else {
        return failure(locale, Error::Invalid);
    };
    match resolve_in(&service, context, id, input.note.trim()).await {
        Ok(()) => Redirect::to(URL).into_response(),
        Err(error) => failure(locale, error),
    }
}

async fn resolve_in<A: rbac::AccountStateReader, E: Effects>(
    service: &Commerce<A, E>,
    context: rbac::CheckContext,
    id: Uuid,
    note: &str,
) -> Result<(), Error> {
    Command::Reconcile.validate(service.flags)?;
    if !valid_id(id) || !(10..=500).contains(&note.chars().count()) || note.contains('\0') {
        return Err(Error::Invalid);
    }
    let mut tx = service.pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    rbac::lock_accounts_and_mutation(&mut tx, &[context.account]).await?;
    service
        .authorize_in(&mut tx, context, &Command::Reconcile)
        .await?;

    // The guarded UPDATE locks the row and leaves the original resolution on replay.
    let changed = sqlx::query(
        "UPDATE payment_reconciliation_discrepancies
         SET resolved_at=now(), resolved_by=$2, resolution_note=$3
         WHERE id=$1 AND resolved_at IS NULL",
    )
    .bind(id)
    .bind(context.account)
    .bind(note)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed == 0 {
        let replay: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM payment_reconciliation_discrepancies
             WHERE id=$1 AND resolved_by=$2 AND resolution_note=$3)",
        )
        .bind(id)
        .bind(context.account)
        .bind(note)
        .fetch_one(&mut *tx)
        .await?;
        return if replay { Ok(()) } else { Err(Error::Conflict) };
    }
    audit::append(
        &mut tx,
        audit::Entry {
            context: audit::AuditContext { actor: Some(context.account), request_id: Uuid::now_v7() },
            action: "commerce.payment_reconciliation.resolved",
            target: &id.to_string(),
            before: json!({"status": "open"}),
            after: json!({"status": "resolved", "note_sha256": format!("{:x}", Sha256::digest(note))}),
        },
    )
    .await?;
    service
        .authorize_in(&mut tx, context, &Command::Reconcile)
        .await?;
    tx.commit().await?;
    Ok(())
}
