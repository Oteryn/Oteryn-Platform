use super::{Language, localized, render};
use crate::{
    commerce::{
        audit_change::CommerceAudit,
        http::{Locale, StaffMutation},
    },
    rbac::Permission,
    staff_actions::{self, Action, Error, Guard, StepUp},
};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{
        OriginalUri, Query, State,
        rejection::{FormRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use oteryn_payments::{
    IntentState,
    refund_policy::{Dispatch, Refusal},
};
use oteryn_ui::Chrome;
use oteryn_web::session::BrowserSession;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::ffi::{OsStr, OsString};
use uuid::Uuid;

#[derive(Clone, Default)]
pub(in crate::commerce) struct RefundOptions {
    legacy: bool,
    native: Option<Dispatch>,
}

impl RefundOptions {
    pub(in crate::commerce) fn configured(
        pool: &PgPool,
        lookup: impl Fn(&str) -> Option<OsString>,
    ) -> Self {
        if [
            "OTERYN_ADMIN_COMMERCE",
            "OTERYN_PAYMENTS_ENABLED",
            "OTERYN_REFUNDS_ENABLED",
        ]
        .iter()
        .any(|flag| lookup(flag).as_deref() != Some(OsStr::new("true")))
        {
            return Self::default();
        }
        Self {
            legacy: lookup("OTERYN_ENV").as_deref() != Some(OsStr::new("production"))
                && lookup("OTERYN_COMMERCE_TEST_PROVIDER_KEY_FILE").is_some(),
            native: Dispatch::configured(pool.clone(), |key| lookup(key)?.into_string().ok()),
        }
    }
}

pub(in crate::commerce) fn routes(
    path: &'static str,
    pool: PgPool,
    refunds: RefundOptions,
) -> Router {
    Router::new()
        .route(path, get(review).post(record_review))
        .layer(Extension(refunds))
        .with_state(pool)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::commerce) struct Filter {
    lang: Option<String>,
    #[serde(default, deserialize_with = "optional_uuid")]
    id: Option<Uuid>,
    #[serde(default, deserialize_with = "optional_uuid")]
    account: Option<Uuid>,
    queue: Option<bool>,
    before: Option<Uuid>,
}

fn optional_uuid<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Uuid>, D::Error> {
    let value = String::deserialize(d)?;
    if value.is_empty() {
        return Ok(None);
    }
    Uuid::parse_str(&value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

#[derive(sqlx::FromRow)]
struct Payment {
    id: Uuid,
    account_id: Uuid,
    provider: String,
    currency: String,
    amount: i64,
    state: String,
    exponent: Option<i16>,
    refund_settled: bool,
    refund_refused: bool,
    refund_paid_minor: Option<i64>,
    updated_at: String,
    review_version: String,
    refund_state: Option<String>,
    refund_exhausted: bool,
    refund_attempts: Option<i32>,
    refund_requested: bool,
    credited: bool,
    native_purchase: bool,
    reversal_kind: Option<String>,
    reversal_outcome: Option<String>,
    purchase_hold: bool,
    outstanding_debt: i64,
    requires_review: bool,
    reviewed_at: Option<String>,
}

impl Payment {
    fn price(&self) -> String {
        self.format_amount(self.amount)
    }

    fn paid_refund_amount(&self) -> Option<String> {
        self.refund_paid_minor
            .map(|amount| self.format_amount(amount))
    }

    fn format_amount(&self, amount: i64) -> String {
        match self.exponent.and_then(|value| u8::try_from(value).ok()) {
            Some(exponent) => oteryn_payments::coin::Price {
                exponent,
                minor_units: amount,
                currency: self.currency.clone(),
            }
            .display(),
            None => super::super::http::format_refund_amount(amount, &self.currency),
        }
    }

    fn status_key(&self) -> &'static str {
        match self.state.as_str() {
            "created" => "commerce-payment-created",
            "pending" => "commerce-payment-pending",
            "succeeded" => "commerce-payment-succeeded",
            "failed" => "commerce-payment-failed",
            "refunded" => "commerce-payment-refunded",
            "chargeback" => "commerce-payment-chargeback",
            _ => "commerce-state-unknown",
        }
    }

    async fn refund_key(&self, pool: &PgPool, options: &RefundOptions) -> &'static str {
        match self.refund_state.as_deref() {
            _ if self.refund_settled => "commerce-refund-done",
            _ if self.refund_refused => "commerce-refund-refused",
            Some("done") => "commerce-refund-dispatched",
            _ if self.refund_exhausted => "commerce-refund-exhausted",
            Some("refunding") => "commerce-refund-processing",
            Some("pending") => "commerce-refund-queued",
            _ if self.refund_requested => "commerce-refund-approval",
            _ if self.state != "succeeded" => "commerce-refund-ineligible-state",
            _ if self.credited && self.native_purchase => match &options.native {
                Some(dispatch) => match preview_native_refund(pool, dispatch, self.id).await {
                    Ok(()) => "commerce-refund-eligible",
                    Err(Refusal::Unavailable | Refusal::Disabled) => "commerce-refund-disabled",
                    Err(_) => "commerce-refund-ineligible-state",
                },
                None => "commerce-refund-disabled",
            },
            _ if self.credited => "commerce-refund-ineligible-credited",
            _ if !options.legacy || self.provider != "test" => "commerce-refund-disabled",
            _ => "commerce-refund-eligible",
        }
    }

    fn reversal_kind_key(&self) -> Option<&'static str> {
        match self.reversal_kind.as_deref() {
            Some("refund") => Some("commerce-refund-reversal"),
            Some("chargeback") => Some("commerce-payment-chargeback"),
            _ => None,
        }
    }

    fn reversal_key(&self) -> &'static str {
        match self.reversal_outcome.as_deref() {
            Some("debited") => "commerce-reversal-debited",
            Some("held") => "commerce-reversal-held",
            Some("fenced") => "commerce-reversal-fenced",
            _ => "commerce-state-unknown",
        }
    }
}

async fn preview_native_refund(
    pool: &PgPool,
    dispatch: &Dispatch,
    intent: Uuid,
) -> Result<(), Refusal> {
    // Reuse the staff request's exact-lot checks. This display preview takes
    // the policy's locks briefly and rolls back before rendering the page.
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let preview = match dispatch.preview_in(&mut tx, intent, None).await {
        Err(Refusal::ExceedsUnspent { available }) if available > 0 => {
            dispatch.preview_in(&mut tx, intent, Some(available)).await
        }
        full => full,
    };
    tx.rollback().await?;
    preview.map(|_| ())
}

pub(in crate::commerce) const PANEL: &str = "/admin/payment-review";
pub(in crate::commerce) const LEGACY: &str = "/admin/commerce/reconcile";
const REVIEWED: &str = "evidence_reviewed";

fn review_path(uri: &OriginalUri) -> &'static str {
    if uri.0.path() == LEGACY {
        LEGACY
    } else {
        PANEL
    }
}

// The list, detail and locked write all use the same evidence projection. The
// digest covers the reconciliation evidence and the generations of its mutable
// records. The live refund preview is advisory and is checked again at submission.
// Native delivery can lose its lease after committing the wallet-linked payout.
pub(in crate::commerce) const PAYMENTS: &str = "
    WITH candidates AS MATERIALIZED (
        SELECT payment_intent_id AS intent_id
        FROM coin_purchase_orders
        WHERE $3 AND review_required AND payment_intent_id IS NOT NULL
        UNION
        SELECT f.intent_id
        FROM outbox job
        JOIN commerce_refunds f
          ON f.intent_id=CASE WHEN pg_input_is_valid(job.idempotency_key,'uuid')
                             THEN job.idempotency_key::uuid END
         AND job.idempotency_key=f.intent_id::text AND job.payload->>'operation'=f.operation_id::text
        WHERE $3 AND job.kind='commerce.refund' AND job.state='dead'
        UNION
        SELECT o.payment_intent_id
        FROM outbox job JOIN coin_purchase_orders o
          ON o.id::text=job.idempotency_key AND job.payload->>'order'=o.id::text
         AND job.payload->>'intent'=o.payment_intent_id::text
        WHERE $3 AND job.kind='payments.coin_refund'
          AND (job.state='dead' OR (job.state='running' AND job.attempts>=job.max_attempts
                                   AND job.leased_until<=statement_timestamp()))
    )
    SELECT p.id,p.account_id,p.provider,p.currency,p.amount,p.state,o.exponent,
        evidence.refund_settled,evidence.refund_refused,payout.paid_minor AS refund_paid_minor,
        to_char(p.updated_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS') AS updated_at,
        version.observed AS review_version,
        COALESCE(f.state, CASE WHEN o.code='COIN_ORDER_REFUND_QUEUED' THEN 'pending' END) AS refund_state,
        (native.exhausted OR job.state IS NOT DISTINCT FROM 'dead') AS refund_exhausted,
        COALESCE(coin_job.attempts, job.attempts) AS refund_attempts,
        evidence.refund_requested,evidence.credited,o.id IS NOT NULL AS native_purchase,
        r.kind AS reversal_kind, r.outcome AS reversal_outcome, h.account_id IS NOT NULL AS purchase_hold,
        COALESCE(d.owed,0) AS outstanding_debt,
        needs_review.pending AS requires_review,
        to_char(review.updated_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS') AS reviewed_at
    FROM (
        SELECT p.* FROM payment_intents p WHERE NOT $3
        UNION ALL
        SELECT p.* FROM candidates c
        CROSS JOIN LATERAL (
            SELECT p.* FROM payment_intents p WHERE p.id=c.intent_id OFFSET 0
        ) p
    ) p
    LEFT JOIN commerce_refunds f ON f.intent_id=p.id
    LEFT JOIN commerce_operations refund ON refund.id=f.operation_id
    LEFT JOIN outbox job ON job.kind='commerce.refund' AND job.idempotency_key=p.id::text AND job.payload->>'operation'=f.operation_id::text
    LEFT JOIN coin_purchase_orders o ON o.payment_intent_id=p.id
    LEFT JOIN LATERAL (
        SELECT w.id AS request_id,a.coins
        FROM wallet_lot_allocations a JOIN wallet_operations w ON w.id=a.operation_id
        WHERE a.purchase_id=o.id AND w.reference_id=o.id AND w.reason='coin-purchase-refund'
          AND w.account_id=o.payer_account_id AND w.account_id=p.account_id AND w.amount=-a.coins
        LIMIT 1
    ) booking ON true
    LEFT JOIN outbox coin_job ON coin_job.kind='payments.coin_refund' AND coin_job.idempotency_key=o.id::text
        AND coin_job.payload->>'order'=o.id::text AND coin_job.payload->>'intent'=p.id::text
        AND coin_job.payload->>'request_id'=booking.request_id::text AND coin_job.payload->'coins'=to_jsonb(booking.coins)
    LEFT JOIN LATERAL (
        SELECT id,action,CASE WHEN action='coin_purchase.refund_dispatched'
                             THEN (after->'amount'->>'minor_units')::bigint END AS paid_minor
        FROM audit_log
        WHERE request_id=booking.request_id AND target=o.id::text
          AND action IN ('coin_purchase.refund_dispatched','coin_purchase.refund_refused','coin_purchase.refund_superseded')
        ORDER BY created_at,id LIMIT 1
    ) payout ON true
    CROSS JOIN LATERAL (
        SELECT payout.id IS NULL AND COALESCE(coin_job.state='dead'
            OR (coin_job.state='running' AND coin_job.attempts>=coin_job.max_attempts
                AND coin_job.leased_until<=statement_timestamp()),false) AS exhausted
    ) native
    LEFT JOIN coin_purchase_reversals r ON r.order_id=o.id
    LEFT JOIN coin_purchase_holds h ON h.account_id=p.account_id
    LEFT JOIN coin_outstanding_debts d ON d.reversal_id=r.id
    LEFT JOIN LATERAL (
        SELECT id FROM coin_purchase_hold_releases WHERE account_id=p.account_id
        ORDER BY released_at DESC, id DESC LIMIT 1
    ) release ON true
    LEFT JOIN LATERAL (
        SELECT id,updated_at
        FROM commerce_operations WHERE target_id=p.id AND command->>'kind' IN ('refund','refund_coins')
        ORDER BY updated_at DESC,id DESC LIMIT 1
    ) refund_request ON true
    CROSS JOIN LATERAL (
        SELECT
            (payout.action IS NOT DISTINCT FROM 'coin_purchase.refund_dispatched'
                OR p.state='refunded' OR (p.state='chargeback' AND EXISTS(
                SELECT 1 FROM payment_events WHERE intent_id=p.id AND state='refunded'
            ))) AS refund_settled,
            (COALESCE(refund.result->>'refund_outcome'='refused',false)
                OR payout.action IS NOT DISTINCT FROM 'coin_purchase.refund_refused'
                OR (payout.id IS NULL AND COALESCE(o.code='COIN_ORDER_REFUND_REFUSED',false))) AS refund_refused,
            EXISTS(SELECT 1 FROM commerce_operations
                WHERE target_id=p.id AND command->>'kind' IN ('refund','refund_coins') AND result IS NULL) AS refund_requested,
            EXISTS(SELECT 1 FROM wallet_operations WHERE id=p.id AND kind='top_up') AS credited
    ) evidence
    CROSS JOIN LATERAL (
        SELECT encode(sha256(convert_to((jsonb_build_array(
            p.id,p.account_id,p.provider,p.currency,p.amount,p.state,
            extract(epoch FROM p.updated_at),o.id,o.revision,o.exponent,o.review_required,o.code,
            r.id,r.kind,r.outcome,d.owed,h.hold_id,h.order_id,release.id,
            evidence.refund_settled,evidence.refund_refused,evidence.refund_requested,evidence.credited,
            refund_request.id,extract(epoch FROM refund_request.updated_at),
            f.operation_id,f.state,extract(epoch FROM f.updated_at),
            job.id,job.state,job.attempts,extract(epoch FROM job.updated_at),
            coin_job.id,coin_job.state,coin_job.attempts,extract(epoch FROM coin_job.updated_at)
        ) || CASE WHEN booking.request_id IS NULL THEN '[]'::jsonb ELSE jsonb_build_array(
            booking.request_id,booking.coins,payout.id,payout.action,payout.paid_minor,
            coin_job.max_attempts,extract(epoch FROM coin_job.leased_until),native.exhausted
        ) END)::text,'UTF8')),'hex') AS observed
    ) version
    LEFT JOIN LATERAL (
        SELECT updated_at,result->>'review_version' AS observed FROM commerce_operations
        WHERE target_id=p.id AND command->>'kind'='reconcile' AND result->>'resolution_code'='reviewed_no_payment_state_change'
        ORDER BY updated_at DESC,id DESC LIMIT 1
    ) review ON true
    CROSS JOIN LATERAL (
        SELECT (COALESCE(o.review_required,false) OR job.state IS NOT DISTINCT FROM 'dead'
            OR native.exhausted)
            AND review.observed IS DISTINCT FROM version.observed AS pending
    ) needs_review
    WHERE ($1::uuid IS NULL OR p.id=$1) AND ($2::uuid IS NULL OR p.account_id=$2)
      AND (NOT $3 OR needs_review.pending)
      AND ($4::uuid IS NULL OR (p.created_at,p.id)<(SELECT created_at,id FROM payment_intents WHERE id=$4))
    ORDER BY p.created_at DESC,p.id DESC LIMIT 26";

async fn lock_evidence(conn: &mut sqlx::PgConnection, id: Uuid, payer: Uuid) -> Result<(), Error> {
    // The caller already holds the payer account lock shared with signed
    // settlement and hold release. Follow refund dispatch's refund-before-intent
    // order and the native ledger's intent-before-wallet order.
    // Native bookings and payout audit rows are inserted under these same locks.
    for (statement, key) in [
        (
            "SELECT operation_id FROM commerce_refunds WHERE intent_id=$1 FOR UPDATE",
            id,
        ),
        ("SELECT id FROM payment_intents WHERE id=$1 FOR UPDATE", id),
        (
            "SELECT id FROM coin_purchase_orders WHERE payment_intent_id=$1 FOR UPDATE",
            id,
        ),
        (
            "SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE",
            payer,
        ),
    ] {
        crate::rbac::mutation_budget(conn).await?;
        sqlx::query(statement).bind(key).execute(&mut *conn).await?;
    }
    crate::rbac::mutation_budget(conn).await?;
    sqlx::query(
        "SELECT id FROM outbox WHERE (kind='commerce.refund' AND idempotency_key=$1)
         OR (kind='payments.coin_refund' AND idempotency_key IN
            (SELECT id::text FROM coin_purchase_orders WHERE payment_intent_id=$2))
         ORDER BY id FOR UPDATE",
    )
    .bind(id.to_string())
    .bind(id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[derive(Template)]
#[template(
    path = "commerce/panels/payments.html",
    config = "src/commerce/askama.toml"
)]
struct Page {
    chrome: Chrome,
    rows: Vec<Payment>,
    path: &'static str,
    detail: bool,
    account: String,
    queue: bool,
    next: Option<Uuid>,
    csrf: String,
    request_id: Uuid,
    refund_label: String,
    refund_status: Option<&'static str>,
    refunds: bool,
}

async fn review(
    State(pool): State<PgPool>,
    uri: OriginalUri,
    chrome: Option<Extension<Chrome>>,
    headers: HeaderMap,
    Extension(session): Extension<BrowserSession>,
    Extension(refunds): Extension<RefundOptions>,
    filter: Result<Query<Filter>, QueryRejection>,
) -> Response {
    let chrome = review_chrome(chrome, &headers);
    let Ok(Query(filter)) = filter else {
        return oteryn_ui::error(&chrome, StatusCode::UNPROCESSABLE_ENTITY);
    };
    let chrome = localized(chrome, filter.lang.as_deref());
    let queue = filter.queue.unwrap_or(false);
    let detail = filter.id.is_some();
    let mut rows: Vec<Payment> = match sqlx::query_as(PAYMENTS)
        .bind(filter.id)
        .bind(filter.account)
        .bind(queue)
        .bind(filter.before)
        .fetch_all(&pool)
        .await
    {
        Ok(rows) => rows,
        Err(_) => return oteryn_ui::error(&chrome, StatusCode::SERVICE_UNAVAILABLE),
    };
    if detail && rows.is_empty() {
        return oteryn_ui::error(&chrome, StatusCode::NOT_FOUND);
    }
    let next = if rows.len() > 25 {
        rows.pop();
        rows.last().map(|row| row.id)
    } else {
        None
    };
    let csrf = if detail {
        match session.csrf_token().await {
            Ok(token) => token,
            Err(_) => return Error::Unavailable.response(&chrome),
        }
    } else {
        String::new()
    };
    let refund_label =
        Locale(if chrome.lang == "en" { "en" } else { "pl" }).text("qualification-refund");
    let refund_status = if let (true, Some(payment)) = (detail, rows.first()) {
        Some(payment.refund_key(&pool, &refunds).await)
    } else {
        None
    };
    render(&Page {
        chrome,
        rows,
        path: review_path(&uri),
        detail,
        account: filter.account.map(|id| id.to_string()).unwrap_or_default(),
        queue,
        next,
        csrf,
        request_id: Uuid::now_v7(),
        refund_label,
        refund_status,
        refunds: refunds.legacy || refunds.native.is_some(),
    })
}

#[derive(Deserialize)]
pub(in crate::commerce) struct ReviewForm {
    id: Uuid,
    request_id: Uuid,
    version: String,
    reason: String,
}

async fn record_review(
    State(pool): State<PgPool>,
    uri: OriginalUri,
    chrome: Option<Extension<Chrome>>,
    headers: HeaderMap,
    (Extension(actor), Extension(authority), csrf): StaffMutation,
    Query(query): Query<Language>,
    form: Result<Form<ReviewForm>, FormRejection>,
) -> Response {
    let chrome = localized(review_chrome(chrome, &headers), query.lang.as_deref());
    let path = review_path(&uri);
    let Ok(Form(ReviewForm {
        id,
        request_id,
        version,
        reason,
    })) = form
    else {
        return Error::Invalid.response(&chrome);
    };
    if !super::super::valid_id(id)
        || !super::super::valid_id(request_id)
        || version.len() != 64
        || !version
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        return Error::Invalid.response(&chrome);
    }
    let payer = match sqlx::query_scalar("SELECT account_id FROM payment_intents WHERE id=$1")
        .bind(id)
        .fetch_optional(&pool)
        .await
    {
        Ok(Some(payer)) => payer,
        Ok(None) => return Error::Invalid.response(&chrome),
        Err(error) => return Error::from(error).response(&chrome),
    };
    let hash = format!("{:x}", Sha256::digest(REVIEWED.as_bytes()));
    let result = staff_actions::run(
        &pool,
        Guard { actor, authority: &authority, csrf: csrf.map(|value| value.0) },
        Action { permission: Permission::ReconcilePayments, reason: &reason, reason_codes: &[REVIEWED], step_up: StepUp::SessionMfa },
        || Ok((vec![payer], (hash, version))),
        |conn, (hash, version)| Box::pin(async move {
            lock_evidence(conn, id, payer).await?;
            let observed: Payment = sqlx::query_as(PAYMENTS)
                .bind(id).bind(payer).bind(false).bind(None::<Uuid>)
                .fetch_optional(&mut *conn).await?.ok_or(Error::Conflict)?;
            if observed.review_version != version {
                return Err(Error::Conflict);
            }
            let state: IntentState = serde_json::from_value(serde_json::Value::String(observed.state.clone()))
                .map_err(|_| Error::Unavailable)?;
            let inserted = sqlx::query(
                "INSERT INTO commerce_operations(id,actor_id,target_id,command,reason_sha256,requires_approval,result,created_at,updated_at)
                 VALUES($1,$2,$3,'{\"kind\":\"reconcile\"}',$4,false,
                        jsonb_build_object('resolution_code','reviewed_no_payment_state_change','state',$5::text,'intent',$3::uuid,'review_version',$6::text),statement_timestamp(),statement_timestamp())
                 ON CONFLICT DO NOTHING"
            ).bind(request_id).bind(actor.account).bind(id).bind(&hash).bind(observed.state).bind(&version)
                .execute(&mut *conn).await?.rows_affected();
            if inserted == 0 {
                let replay: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM commerce_operations
                     WHERE id=$1 AND actor_id=$2 AND target_id=$3 AND reason_sha256=$4
                       AND command->>'kind'='reconcile' AND result->>'resolution_code'='reviewed_no_payment_state_change'
                       AND result->>'review_version'=$5)"
                ).bind(request_id).bind(actor.account).bind(id).bind(hash).bind(version).fetch_one(&mut *conn).await?;
                return if replay { Ok(None) } else { Err(Error::Conflict) };
            }
            Ok(Some(CommerceAudit::PaymentReview { id: request_id, intent: id, state }.into()))
        }),
    ).await;
    match result {
        Ok(()) => Redirect::to(&format!("{path}?lang={}&id={id}", chrome.lang)).into_response(),
        Err(error) => error.response(&chrome),
    }
}

fn review_chrome(chrome: Option<Extension<Chrome>>, headers: &HeaderMap) -> Chrome {
    chrome.map(|value| value.0).unwrap_or_else(|| Chrome {
        lang: Locale::from_headers(headers).0.to_owned(),
        ..Chrome::default()
    })
}
