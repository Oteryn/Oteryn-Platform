use super::{Language, enabled, localized, payment_actions_enabled, render};
use crate::commerce::{
    Command,
    configured::{RefundRoute, configured_coin_refunds, refund_route_in},
};
use crate::{
    commerce::{audit_change::CommerceAudit, http::StaffMutation},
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
use oteryn_payments::{IntentState, refund_policy::Dispatch};
use oteryn_ui::Chrome;
use oteryn_web::session::BrowserSession;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

pub fn routes(pool: PgPool) -> Router {
    let router = Router::new()
        .route("/admin/payment-review", get(review).post(record_review))
        .with_state(pool.clone());
    if enabled("OTERYN_PANEL_PAYMENTS_ENABLED")
        && enabled("OTERYN_ADMIN_COMMERCE")
        && enabled("OTERYN_PAYMENTS_ENABLED")
        && let Some(policy) = configured_coin_refunds(pool)
    {
        return router.layer(Extension(policy));
    }
    router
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
    order_coins: Option<i64>,
    refund_settled: bool,
    refund_refused: bool,
    updated_at: String,
    evidence_version: String,
    refund_state: Option<String>,
    refund_delivery: Option<String>,
    refund_attempts: Option<i32>,
    refund_requested: bool,
    credited: bool,
    reversal_kind: Option<String>,
    reversal_outcome: Option<String>,
    purchase_hold: bool,
    outstanding_debt: i64,
    requires_review: bool,
    reviewed_at: Option<String>,
}

impl Payment {
    fn price(&self) -> String {
        match self.exponent.and_then(|value| u8::try_from(value).ok()) {
            Some(exponent) => oteryn_payments::coin::Price {
                exponent,
                minor_units: self.amount,
                currency: self.currency.clone(),
            }
            .display(),
            None => super::super::http::format_refund_amount(self.amount, &self.currency),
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

    fn refund_status(&self) -> Option<&'static str> {
        Some(
            match (
                self.refund_state.as_deref(),
                self.refund_delivery.as_deref(),
            ) {
                _ if self.refund_settled => "commerce-refund-done",
                _ if self.refund_refused => "commerce-refund-refused",
                (Some("done"), _) => "commerce-refund-dispatched",
                (_, Some("dead")) => "commerce-refund-exhausted",
                (Some("refunding"), _) => "commerce-refund-processing",
                (Some("pending"), _) => "commerce-refund-queued",
                _ if self.refund_requested => "commerce-refund-approval",
                _ if self.state != "succeeded" => "commerce-refund-ineligible-state",
                _ => return None,
            },
        )
    }

    // Bind the policy result when the ledger alone cannot determine the
    // refund status. The queue also reads the ledger digest from old reviews.
    fn form_version(&self, refund_key: &str) -> String {
        if self.refund_status().is_some()
            || (self.order_coins.is_none() && (self.credited || self.provider != "test"))
        {
            return self.evidence_version.clone();
        }
        let mut digest = Sha256::new();
        digest.update(self.evidence_version.as_bytes());
        digest.update(refund_key.as_bytes());
        format!("{:x}", digest.finalize())
    }

    async fn refund_key(
        &self,
        conn: &mut PgConnection,
        legacy: bool,
        native: Option<&Dispatch>,
    ) -> Result<&'static str, Error> {
        const ELIGIBLE: &str = "commerce-refund-eligible";
        const DISABLED: &str = "commerce-refund-disabled";
        const INELIGIBLE: &str = "commerce-refund-ineligible-state";
        if let Some(status) = self.refund_status() {
            return Ok(status);
        }
        let Some(coins) = self.order_coins else {
            return Ok(if self.credited {
                "commerce-refund-ineligible-credited"
            } else if legacy && self.provider == "test" {
                ELIGIBLE
            } else {
                DISABLED
            });
        };
        if !legacy && native.is_none() {
            return Ok(DISABLED);
        }
        crate::rbac::mutation_budget(conn).await?;
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(self.account_id)
            .execute(&mut *conn)
            .await?;
        let route = refund_route_in(conn, self.id, &Command::Refund)
            .await
            .map_err(|_| Error::Unavailable)?;
        let key = match route {
            RefundRoute::SandboxPreCredit if legacy => ELIGIBLE,
            RefundRoute::ExactLot(_) => match native {
                Some(policy) => {
                    // Start at the smallest lot debit worth one currency minor unit.
                    let minimum = (coins - 1) / self.amount + 1;
                    // Preview can provision an empty Wallet row. Keep any
                    // preview writes out of the review transaction.
                    let mut preview = conn.begin().await?;
                    let eligible = policy
                        .preview_in(&mut preview, self.id, Some(minimum))
                        .await
                        .is_ok();
                    preview.rollback().await?;
                    if eligible { ELIGIBLE } else { INELIGIBLE }
                }
                None => DISABLED,
            },
            RefundRoute::SandboxPreCredit => DISABLED,
            RefundRoute::Legacy => INELIGIBLE,
        };
        Ok(key)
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

const PANEL: &str = "/admin/payment-review";
const LEGACY: &str = "/admin/commerce/reconcile";
const REVIEWED: &str = "evidence_reviewed";

fn review_path(uri: &OriginalUri) -> &'static str {
    if uri.0.path() == LEGACY {
        LEGACY
    } else {
        PANEL
    }
}

// The list, detail and locked write all use the same evidence projection. The
// digest covers the displayed facts and the generations of mutable records.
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
        WHERE $3 AND job.kind='payments.coin_refund' AND job.state='dead'
    )
    SELECT p.id,p.account_id,p.provider,p.currency,p.amount,p.state,o.exponent,o.coins AS order_coins,
        evidence.refund_settled,evidence.refund_refused,
        to_char(p.updated_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS') AS updated_at,
        version.observed AS evidence_version,
        COALESCE(f.state, CASE WHEN o.code='COIN_ORDER_REFUND_QUEUED' THEN 'pending' END) AS refund_state,
        COALESCE(coin_job.state, job.state) AS refund_delivery,
        COALESCE(coin_job.attempts, job.attempts) AS refund_attempts,
        evidence.refund_requested,evidence.credited,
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
    LEFT JOIN outbox coin_job ON coin_job.kind='payments.coin_refund' AND coin_job.idempotency_key=o.id::text
        AND coin_job.payload->>'order'=o.id::text AND coin_job.payload->>'intent'=p.id::text
    LEFT JOIN wallet_purchase_lots lot ON lot.purchase_id=o.id
        AND lot.account_id=p.account_id AND lot.credit_operation_id=p.id
    LEFT JOIN coin_purchase_reversals r ON r.order_id=o.id
    LEFT JOIN coin_purchase_holds h ON h.account_id=p.account_id
    LEFT JOIN coin_outstanding_debts d ON d.reversal_id=r.id
    LEFT JOIN LATERAL (
        SELECT id FROM coin_purchase_hold_releases WHERE account_id=p.account_id
        ORDER BY released_at DESC, id DESC LIMIT 1
    ) release ON true
    LEFT JOIN LATERAL (
        SELECT id,updated_at
        FROM commerce_operations WHERE o.id IS NULL AND target_id=p.id AND command->>'kind'='refund'
        ORDER BY updated_at DESC,id DESC LIMIT 1
    ) refund_request ON true
    LEFT JOIN LATERAL (
        SELECT jsonb_agg(jsonb_build_array(id,actor_id,command,requires_approval,approved_by,review,result,
                    extract(epoch FROM updated_at)) ORDER BY id) AS history,
               COALESCE(bool_or(result IS NULL),false) AS pending
        FROM commerce_operations
        WHERE o.id IS NOT NULL AND target_id=p.id AND command->>'kind' IN ('refund','refund_coins')
    ) native_approvals ON true
    LEFT JOIN LATERAL (
        SELECT bool_or(a.action='coin_purchase.refund_dispatched') AS paid,
               bool_or(a.action='coin_purchase.refund_refused') AS refused
        FROM wallet_lot_allocations allocation
        JOIN wallet_operations w ON w.id=allocation.operation_id
        JOIN audit_log a ON a.request_id=w.id AND a.target=o.id::text
        WHERE allocation.purchase_id=o.id AND w.reference_id=o.id AND w.account_id=p.account_id
          AND w.reason='coin-purchase-refund' AND w.amount=-allocation.coins
          AND a.action IN ('coin_purchase.refund_dispatched','coin_purchase.refund_refused')
    ) payout ON o.id IS NOT NULL
    CROSS JOIN LATERAL (
        SELECT
            (p.state='refunded' OR COALESCE(payout.paid,false)
                OR COALESCE(o.code='COIN_ORDER_PARTIALLY_REFUNDED',false)
                OR (p.state='chargeback' AND EXISTS(
                SELECT 1 FROM payment_events WHERE intent_id=p.id AND state='refunded'
            ))) AS refund_settled,
            (COALESCE(refund.result->>'refund_outcome'='refused',false) OR COALESCE(payout.refused,false)
                OR COALESCE(o.code='COIN_ORDER_REFUND_REFUSED',false)) AS refund_refused,
            CASE WHEN o.id IS NOT NULL THEN native_approvals.pending ELSE
                EXISTS(SELECT 1 FROM commerce_operations
                    WHERE target_id=p.id AND command->>'kind'='refund' AND result IS NULL)
            END AS refund_requested,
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
        ) || CASE WHEN o.id IS NULL THEN '[]'::jsonb ELSE jsonb_build_array(
            native_approvals.history,lot.remaining,coin_job.idempotency_key,coin_job.payload
        ) END)::text,'UTF8')),'hex') AS observed
    ) version
    LEFT JOIN LATERAL (
        SELECT updated_at,COALESCE(result->>'evidence_version',result->>'review_version') AS observed
        FROM commerce_operations
        WHERE target_id=p.id AND command->>'kind'='reconcile' AND result->>'resolution_code'='reviewed_no_payment_state_change'
        ORDER BY updated_at DESC,id DESC LIMIT 1
    ) review ON true
    CROSS JOIN LATERAL (
        SELECT (COALESCE(o.review_required,false) OR job.state IS NOT DISTINCT FROM 'dead'
            OR coin_job.state IS NOT DISTINCT FROM 'dead')
            AND review.observed IS DISTINCT FROM version.observed AS pending
    ) needs_review
    WHERE ($1::uuid IS NULL OR p.id=$1) AND ($2::uuid IS NULL OR p.account_id=$2)
      AND (NOT $3 OR needs_review.pending)
      AND ($4::uuid IS NULL OR (p.created_at,p.id)<(SELECT created_at,id FROM payment_intents WHERE id=$4))
    ORDER BY p.created_at DESC,p.id DESC LIMIT 26";

async fn lock_evidence(conn: &mut sqlx::PgConnection, id: Uuid, payer: Uuid) -> Result<(), Error> {
    // The caller already holds the payer account lock shared with signed
    // settlement, hold release, and commerce approval writers. Follow refund
    // dispatch's refund-before-intent order and the native ledger's
    // intent-before-wallet order.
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

async fn load_payments(
    conn: &mut PgConnection,
    filter: &Filter,
    queue: bool,
) -> Result<Vec<Payment>, Error> {
    Ok(sqlx::query_as(PAYMENTS)
        .bind(filter.id)
        .bind(filter.account)
        .bind(queue)
        .bind(filter.before)
        .fetch_all(conn)
        .await?)
}

async fn read_review(
    pool: &PgPool,
    filter: &Filter,
    queue: bool,
    legacy: bool,
    native: Option<&Dispatch>,
) -> Result<(Vec<Payment>, &'static str), Error> {
    if filter.id.is_none() {
        return Ok((
            load_payments(&mut *pool.acquire().await?, filter, queue).await?,
            "",
        ));
    }

    // Derive the token and displayed eligibility from the same snapshot.
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx)
        .await?;
    let rows = load_payments(&mut tx, filter, queue).await?;
    let key = if let Some(row) = rows.first() {
        row.refund_key(&mut tx, legacy, native).await?
    } else {
        ""
    };
    tx.rollback().await?;
    Ok((rows, key))
}

fn legacy_refunds_enabled() -> bool {
    payment_actions_enabled() && enabled("OTERYN_REFUNDS_ENABLED")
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
    refunds: bool,
    refund_label: String,
    refund_key: &'static str,
    version: String,
}

pub(in crate::commerce) async fn review(
    State(pool): State<PgPool>,
    uri: OriginalUri,
    chrome: Option<Extension<Chrome>>,
    headers: HeaderMap,
    Extension(session): Extension<BrowserSession>,
    native: Option<Extension<Dispatch>>,
    filter: Result<Query<Filter>, QueryRejection>,
) -> Response {
    let chrome = review_chrome(chrome, &headers);
    let Ok(Query(filter)) = filter else {
        return oteryn_ui::error(&chrome, StatusCode::UNPROCESSABLE_ENTITY);
    };
    let chrome = localized(chrome, filter.lang.as_deref());
    let queue = filter.queue.unwrap_or(false);
    let detail = filter.id.is_some();
    let legacy = legacy_refunds_enabled();
    let native = native.as_ref().map(|policy| &policy.0);
    let (mut rows, refund_key) = match read_review(&pool, &filter, queue, legacy, native).await {
        Ok(review) => review,
        Err(error) => return error.response(&chrome),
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
    let row = rows.first().filter(|_| detail);
    let version = row.map_or_else(String::new, |row| row.form_version(refund_key));
    let refund_label = if row.is_some_and(|row| row.order_coins.is_some()) {
        super::super::http::Locale(if chrome.lang == "en" { "en" } else { "pl" })
            .text("refund-coins")
    } else {
        chrome.text("commerce-refund")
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
        refunds: (legacy || native.is_some()) && refund_key != "commerce-refund-disabled",
        refund_label,
        refund_key,
        version,
    })
}

#[derive(Deserialize)]
pub(in crate::commerce) struct ReviewForm {
    id: Uuid,
    request_id: Uuid,
    version: String,
    reason: String,
}

pub(in crate::commerce) async fn record_review(
    State(pool): State<PgPool>,
    uri: OriginalUri,
    (chrome, native): (Option<Extension<Chrome>>, Option<Extension<Dispatch>>),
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
    let legacy = legacy_refunds_enabled();
    let result = staff_actions::run(
        &pool,
        Guard { actor, authority: &authority, csrf: csrf.map(|value| value.0) },
        Action { permission: Permission::ReconcilePayments, reason: &reason, reason_codes: &[REVIEWED], step_up: StepUp::SessionMfa },
        || Ok((vec![payer], (hash, version))),
        move |conn, (hash, version)| Box::pin(async move {
            lock_evidence(conn, id, payer).await?;
            let observed: Payment = sqlx::query_as(PAYMENTS)
                .bind(id).bind(payer).bind(false).bind(None::<Uuid>)
                .fetch_optional(&mut *conn).await?.ok_or(Error::Conflict)?;
            let refund_key = observed.refund_key(conn, legacy, native.as_ref().map(|policy| &policy.0)).await?;
            if observed.form_version(refund_key) != version {
                return Err(Error::Conflict);
            }
            let state: IntentState = serde_json::from_value(serde_json::Value::String(observed.state.clone()))
                .map_err(|_| Error::Unavailable)?;
            let inserted = sqlx::query(
                "INSERT INTO commerce_operations(id,actor_id,target_id,command,reason_sha256,requires_approval,result,created_at,updated_at)
                 VALUES($1,$2,$3,'{\"kind\":\"reconcile\"}',$4,false,
                        jsonb_strip_nulls(jsonb_build_object(
                            'resolution_code','reviewed_no_payment_state_change','state',$5::text,'intent',$3::uuid,
                            'review_version',$6::text,'evidence_version',NULLIF($7::text,$6::text)
                        )),statement_timestamp(),statement_timestamp())
                 ON CONFLICT DO NOTHING"
            ).bind(request_id).bind(actor.account).bind(id).bind(&hash).bind(observed.state).bind(&version).bind(observed.evidence_version)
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
        lang: super::super::http::Locale::from_headers(headers)
            .0
            .to_owned(),
        ..Chrome::default()
    })
}
