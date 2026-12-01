use super::*;
use crate::web::{self, PanelConfig, StaffSession};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{
        Path, Query, Request as HttpRequest, State,
        rejection::{FormRejection, PathRejection},
    },
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use oteryn_web::session::BrowserSession;
use std::{collections::HashMap, sync::Arc};

/// The application injects trusted session and domain authority adapters here.
pub fn router<I, A, E>(
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    accounts: A,
    effects: E,
    flags: Flags,
) -> Router
where
    I: StaffSession,
    A: rbac::AccountStateReader + Clone + 'static,
    E: Effects + 'static,
{
    if !flags.enabled {
        return Router::new();
    }
    let service = Arc::new(Commerce::new(
        pool.clone(),
        accounts.clone(),
        effects,
        flags,
    ));
    web::guarded(
        routes(service),
        pool,
        config,
        identity,
        accounts,
        rbac::Permission::Access,
    )
}
fn routes<A: rbac::AccountStateReader + 'static, E: Effects + 'static>(
    service: Arc<Commerce<A, E>>,
) -> Router {
    let mut router = Router::new();
    if service.flags.payments {
        router = router
            .route(
                "/admin/commerce/reconciliation",
                get(payment_reconciliation::page::<A, E>),
            )
            .route(
                "/admin/commerce/reconciliation/{id}/resolve",
                post(payment_reconciliation::resolve::<A, E>),
            );
    }
    if topup_recovery::enabled(service.flags) {
        router = router.route(
            "/admin/commerce/reconciliation/{id}/retry-top-up",
            post(topup_recovery::requeue::<A, E>),
        );
    }
    router
        .route("/admin/commerce", get(page::<A, E>))
        .route("/admin/commerce/{action}", post(submit::<A, E>))
        .route("/admin/commerce/wallet", get(wallet_console::page::<A, E>))
        .route(
            "/admin/commerce/operation-status",
            get(super::operation_status::page::<A, E>),
        )
        .route("/admin/commerce/approvals/{id}", post(approve::<A, E>))
        .route("/admin/commerce/cancellations/{id}", post(cancel::<A, E>))
        .with_state(service.clone())
        .route_layer(middleware::from_fn_with_state(
            service,
            authorize_panel::<A, E>,
        ))
}

async fn authorize_panel<A: rbac::AccountStateReader, E: Effects>(
    State(s): State<Arc<Commerce<A, E>>>,
    Extension(context): Extension<rbac::CheckContext>,
    request: HttpRequest,
    next: Next,
) -> Response {
    let locale = Locale::from_headers(request.headers());
    for permission in [
        rbac::Permission::ManagePremiumTime,
        rbac::Permission::ManageMarketplace,
        rbac::Permission::ReconcilePayments,
    ] {
        match s.auth.check(context, permission).await {
            Ok(()) => return next.run(request).await,
            Err(rbac::Error::Denied) => (),
            Err(error) => return failure(locale, error.into()),
        }
    }
    failure(locale, Error::Denied)
}
pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    let flags = Flags {
        enabled: enabled("OTERYN_ADMIN_COMMERCE"),
        premium: enabled("OTERYN_PREMIUM_ENABLED"),
        wallet: enabled("OTERYN_WALLET_ENABLED"),
        payments: enabled("OTERYN_PAYMENTS_ENABLED"),
        refunds: enabled("OTERYN_REFUNDS_ENABLED"),
    };
    if !flags.enabled {
        return Ok(Router::new());
    }
    web::configured_guard(
        configured_routes(
            pool.clone(),
            flags,
            configured_payment_adapter(pool.clone())?,
        ),
        pool,
        rbac::Permission::Access,
    )
}
pub(super) fn configured_routes(
    pool: PgPool,
    flags: Flags,
    payments: Option<TestPaymentAdapter>,
) -> Router {
    let service = Arc::new(Commerce::new(
        pool.clone(),
        web::PortalIdentity::configured(pool.clone()),
        domain_effects(pool, flags, payments),
        flags,
    ));
    routes(service)
}

fn enabled(name: &str) -> bool {
    std::env::var(name).as_deref() == Ok("true")
}
#[derive(Clone, Copy)]
pub(super) struct Locale(pub(super) &'static str);
impl Locale {
    pub(super) fn from_headers(headers: &HeaderMap) -> Self {
        for header in headers.get_all(axum::http::header::COOKIE) {
            if let Ok(cookies) = header.to_str() {
                for cookie in cookies.split(';') {
                    match cookie.trim() {
                        "portal_language=en" => return Self("en"),
                        "portal_language=pl" => return Self("pl"),
                        _ => {}
                    }
                }
            }
        }
        Self(
            if headers
                .get("accept-language")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|s| s.starts_with("en"))
            {
                "en"
            } else {
                "pl"
            },
        )
    }
    pub(super) fn text(self, key: &str) -> String {
        let source = if self.0 == "en" {
            include_str!("en.ftl")
        } else {
            include_str!("pl.ftl")
        };
        let Ok(locale) = self.0.parse() else {
            return String::new();
        };
        let Ok(resource) = fluent_bundle::FluentResource::try_new(source.to_owned()) else {
            return String::new();
        };
        let mut bundle = fluent_bundle::FluentBundle::new(vec![locale]);
        if bundle.add_resource(resource).is_err() {
            return String::new();
        }
        bundle
            .get_message(key)
            .and_then(|m| m.value())
            .map(|p| bundle.format_pattern(p, None, &mut vec![]).into_owned())
            .unwrap_or_default()
    }
}

struct Action {
    key: &'static str,
    title: String,
    days: bool,
    amount: bool,
    request: Uuid,
}
struct Pending {
    id: Uuid,
    target: Uuid,
    actor: Uuid,
    command: String,
    adjustment_amount: Option<i64>,
    refund_amount: Option<String>,
    can_approve: bool,
    can_cancel: bool,
    approval_notice: Option<&'static str>,
}

#[derive(sqlx::FromRow)]
struct PendingRow {
    id: Uuid,
    target_id: Uuid,
    actor_id: Uuid,
    command: Value,
    review: Value,
    requires_approval: bool,
}
#[derive(Template)]
#[template(path = "commerce/page.html", config = "src/commerce/askama.toml")]
struct Page {
    locale: Locale,
    qualification: Option<qualification::Qualification>,
    reconciliation: bool,
    lang: &'static str,
    title: String,
    note: String,
    account: String,
    request: String,
    reason: String,
    days: String,
    amount: String,
    refund_amount: String,
    refund_provider_unavailable: bool,
    submit: String,
    pending_label: String,
    approvals: String,
    empty: String,
    approve: String,
    cancel: String,
    next_label: String,
    next: Option<Uuid>,
    csrf: String,
    operation_status: Option<String>,
    actions: Vec<Action>,
    pending: Vec<Pending>,
    wallet_lookup: bool,
    premium_lookup: bool,
    premium_status: Option<PremiumStatus>,
}
struct PremiumStatus {
    account: Uuid,
    state: &'static str,
    expiry: Option<String>,
    revision: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct QueueFilter {
    after: Option<Uuid>,
    premium_account: Option<String>,
    // Site-wide locale switch parameter carried by admin navigation links.
    #[serde(rename = "lang")]
    _lang: Option<String>,
    intent: Option<String>,
    event: Option<String>,
}
pub(super) fn format_refund_amount(minor_units: i64, currency: &str) -> String {
    // ISO 4217 currencies whose minor units differ from the usual hundredths.
    let exponent = match currency {
        "BIF" | "CLP" | "DJF" | "GNF" | "ISK" | "JPY" | "KMF" | "KRW" | "PYG" | "RWF" | "UGX"
        | "UYI" | "VND" | "VUV" | "XAF" | "XOF" | "XPF" => 0,
        "BHD" | "IQD" | "JOD" | "KWD" | "LYD" | "OMR" | "TND" => 3,
        "CLF" | "UYW" => 4,
        _ => 2,
    };
    oteryn_payments::coin::Price {
        minor_units,
        currency: currency.to_owned(),
        exponent,
    }
    .display()
}

async fn premium_status(pool: &PgPool, account: Uuid) -> Result<Option<PremiumStatus>, Error> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1)")
        .bind(account)
        .fetch_one(pool)
        .await?;
    if !exists {
        return Ok(None);
    }
    let entitlement = oteryn_store::account::premium(pool, account)
        .await
        .map_err(|_| Error::Unavailable)?;
    let (state, expiry, revision) = match entitlement {
        Some(entitlement) => {
            use time::{OffsetDateTime, format_description::well_known::Rfc3339};
            let expiry = OffsetDateTime::from_unix_timestamp(entitlement.until)
                .map_err(|_| Error::Unavailable)?
                .format(&Rfc3339)
                .map_err(|_| Error::Unavailable)?;
            (
                entitlement.classify(OffsetDateTime::now_utc().unix_timestamp()),
                Some(expiry),
                Some(entitlement.revision),
            )
        }
        None => ("no-premium", None, None),
    };
    Ok(Some(PremiumStatus {
        account,
        state,
        expiry,
        revision,
    }))
}

async fn page<A: rbac::AccountStateReader, E: Effects>(
    State(s): State<Arc<Commerce<A, E>>>,
    Extension(context): Extension<rbac::CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    Query(filter): Query<QueueFilter>,
) -> Response {
    let locale = Locale::from_headers(&headers);
    let intent = filter.intent.as_deref().filter(|id| !id.is_empty());
    let event = filter.event.as_deref().filter(|id| !id.is_empty());
    let qualification = match s
        .auth
        .check(context, rbac::Permission::ReconcilePayments)
        .await
    {
        Ok(()) => match qualification::Qualification::load(&s.pool, locale, intent, event).await {
            Ok(value) => Some(value),
            Err(error) => return failure(locale, error),
        },
        Err(rbac::Error::Denied) if intent.is_none() && event.is_none() => None,
        Err(error) => return failure(locale, error.into()),
    };
    let refund_availability = s.effects.refund_availability();
    let mut refund_queue = false;
    let mut refund_provider_unavailable = false;
    let mut actions = vec![];
    for (key, command) in [
        ("grant", Command::Grant { days: 1 }),
        ("revoke", Command::Revoke),
        ("adjust", Command::Adjust { amount: 1 }),
        (
            "freeze-outgoing",
            Command::FreezeOutgoing {
                reason_code: String::new(),
            },
        ),
        ("unfreeze-outgoing", Command::UnfreezeOutgoing),
        ("reverse-transfer", Command::ReverseTransfer),
        ("reconcile", Command::Reconcile),
        ("refund", Command::Refund),
        ("refund-coins", Command::RefundCoins { coins: 1 }),
    ] {
        if command.validate(s.flags).is_err() {
            continue;
        }
        match s.authorize(context, &command).await {
            Ok(()) => {
                refund_queue |= key == "refund";
                if refund_availability.can_submit(&command) {
                    actions.push(Action {
                        key,
                        title: locale.text(key),
                        days: key == "grant",
                        amount: key == "adjust",
                        request: Uuid::now_v7(),
                    });
                } else {
                    refund_provider_unavailable = true;
                }
            }
            Err(Error::Denied) => (),
            Err(error) => return failure(locale, error),
        }
    }
    let wallet_lookup = actions.iter().any(|action| action.key == "freeze-outgoing");
    let premium_lookup = actions.iter().any(|action| action.key == "grant");
    let premium_status = if let Some(input) = filter.premium_account {
        if !premium_lookup {
            return failure(locale, Error::Denied);
        }
        let Ok(account) = Uuid::parse_str(&input) else {
            return failure(locale, Error::Invalid);
        };
        if account.is_nil() || account.to_string() != input {
            return failure(locale, Error::Invalid);
        }
        match premium_status(&s.pool, account).await {
            Ok(Some(status)) => Some(status),
            Ok(None) => {
                return (StatusCode::NOT_FOUND, locale.text("account-not-found")).into_response();
            }
            Err(error) => return failure(locale, error),
        }
    } else {
        None
    };
    let operation_status = match s.authorize(context, &Command::Reconcile).await {
        Ok(()) => Some(locale.text("status-title")),
        Err(Error::Denied) => None,
        Err(error) => return failure(locale, error),
    };
    // Apply permission predicates in SQL before exposing any queue entries.
    let rows = sqlx::query_as::<_, PendingRow>(
        "SELECT id,target_id,actor_id,command,COALESCE(review,'{}'::jsonb) AS review,requires_approval
         FROM commerce_operations
         WHERE result IS NULL AND actor_id IS NOT NULL
           AND ($3::uuid IS NULL OR (created_at,id) >
               (SELECT created_at,id FROM commerce_operations WHERE id=$3))
           AND ((command->>'kind'='adjust' AND $1)
             OR (command->>'kind' IN ('refund','refund_coins') AND $2)
             OR (command->>'kind'='grant' AND $4))
         ORDER BY created_at,id LIMIT 101",
    )
    .bind(actions.iter().any(|a| a.key == "adjust"))
    .bind(refund_queue)
    .bind(filter.after)
    .bind(actions.iter().any(|a| a.key == "grant"))
    .fetch_all(&s.pool)
    .await;
    let pending = async {
        let rows = rows?;
        let refund_ids = rows
            .iter()
            .take(100)
            .filter(|row| {
                matches!(
                    row.command["kind"].as_str(),
                    Some("refund" | "refund_coins")
                )
            })
            .map(|row| row.target_id)
            .collect::<Vec<_>>();
        let mut targets = HashMap::new();
        if !refund_ids.is_empty() {
            let mut connection = s.pool.acquire().await?;
            for target in refund_targets(&mut connection, &refund_ids).await? {
                targets.insert(target.id, target);
            }
        }
        let has_next = rows.len() > 100;
        let pending = rows
            .into_iter()
            .take(100)
            .map(|r| {
                let command = r.command;
                let kind = command
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let label_key = if kind == "refund_coins" {
                    "refund-coins"
                } else {
                    kind
                };
                let label = if let Some(amount) = command
                    .get("amount")
                    .or_else(|| command.get("days"))
                    .or_else(|| command.get("coins"))
                    .and_then(Value::as_i64)
                {
                    format!("{}: {amount}", locale.text(label_key))
                } else {
                    locale.text(label_key)
                };
                let review = r.review;
                let amount = review.get("amount").and_then(Value::as_i64);
                let currency = review.get("currency").and_then(Value::as_str);
                let mut can_cancel = r.actor_id != context.account && r.requires_approval;
                let mut approval_notice = None;
                if matches!(kind, "refund" | "refund_coins") {
                    if let Some(payment) = targets.get(&r.target_id) {
                        can_cancel &= payment.account_id != context.account;
                        approval_notice =
                            refund_availability.approval_notice(kind, payment, &review);
                    } else {
                        can_cancel = false;
                        approval_notice = Some("refund-unavailable");
                    }
                }
                Pending {
                    id: r.id,
                    target: r.target_id,
                    actor: r.actor_id,
                    command: label,
                    can_approve: can_cancel && approval_notice.is_none(),
                    can_cancel,
                    approval_notice,
                    adjustment_amount: amount.filter(|_| kind == "adjust"),
                    refund_amount: amount
                        .filter(|_| matches!(kind, "refund" | "refund_coins"))
                        .zip(currency)
                        .map(|(amount, currency)| format_refund_amount(amount, currency)),
                }
            })
            .collect::<Vec<_>>();
        let next = pending.last().filter(|_| has_next).map(|row| row.id);
        Ok((pending, next))
    };
    let (pending, next) = match pending.await {
        Ok(value) => value,
        Err(e) => return failure(locale, Error::Storage(e)),
    };
    let csrf = match session.csrf_token().await {
        Ok(v) => v,
        Err(_) => return failure(locale, Error::Unavailable),
    };
    oteryn_web::render(&Page {
        locale,
        reconciliation: s.flags.payments && qualification.is_some(),
        qualification,
        lang: locale.0,
        title: locale.text("title"),
        note: locale.text("note"),
        account: locale.text("account"),
        request: locale.text("request"),
        reason: locale.text("reason"),
        days: locale.text("days"),
        amount: locale.text("amount"),
        refund_amount: locale.text("refund-amount"),
        refund_provider_unavailable,
        submit: locale.text("submit"),
        pending_label: locale.text("pending"),
        approvals: locale.text("approvals"),
        empty: locale.text("empty"),
        approve: locale.text("approve"),
        cancel: locale.text("cancel"),
        next_label: locale.text("next"),
        next,
        csrf,
        operation_status,
        actions,
        pending,
        wallet_lookup,
        premium_lookup,
        premium_status,
    })
}
#[derive(Deserialize)]
struct Input {
    request_id: Uuid,
    target: Uuid,
    reason: String,
    days: Option<u16>,
    amount: Option<i64>,
    reason_code: Option<String>,
    wallet_account: Option<Uuid>,
}
async fn submit<A: rbac::AccountStateReader, E: Effects>(
    State(s): State<Arc<Commerce<A, E>>>,
    Extension(context): Extension<rbac::CheckContext>,
    Path(action): Path<String>,
    headers: HeaderMap,
    form: Result<Form<Input>, FormRejection>,
) -> Response {
    let locale = Locale::from_headers(&headers);
    let Ok(Form(form)) = form else {
        return failure(locale, Error::Invalid);
    };
    let command = match (action.as_str(), form.days, form.amount, form.reason_code) {
        ("grant", Some(days), None, None) => Command::Grant { days },
        ("revoke", None, None, None) => Command::Revoke,
        ("adjust", None, Some(amount), None) => Command::Adjust { amount },
        ("reconcile", None, None, None) => Command::Reconcile,
        ("refund", None, None, None) => Command::Refund,
        ("refund-coins", None, Some(coins), None) => Command::RefundCoins { coins },
        ("freeze-outgoing", None, None, Some(reason_code)) => {
            Command::FreezeOutgoing { reason_code }
        }
        ("unfreeze-outgoing", None, None, None) => Command::UnfreezeOutgoing,
        ("lift-recovery-hold", None, None, None) => Command::LiftRecoveryHold,
        ("reverse-transfer", None, None, None) => Command::ReverseTransfer,
        _ => return failure(locale, Error::Invalid),
    };
    if let Some(account) = form.wallet_account
        && let Err(error) =
            wallet_console::check_target(&s, context, &command, account, form.target).await
    {
        return failure(locale, error);
    }
    match s
        .submit(
            context,
            Request {
                request_id: form.request_id,
                target: form.target,
                reason: form.reason,
                command,
            },
        )
        .await
    {
        Ok(_) => match form.wallet_account {
            Some(account) => {
                Redirect::to(&format!("/admin/commerce/wallet?account={account}")).into_response()
            }
            None => Redirect::to("/admin/commerce").into_response(),
        },
        Err(e) => failure(locale, e),
    }
}
async fn approve<A: rbac::AccountStateReader, E: Effects>(
    State(s): State<Arc<Commerce<A, E>>>,
    Extension(context): Extension<rbac::CheckContext>,
    path: Result<Path<Uuid>, PathRejection>,
    headers: HeaderMap,
) -> Response {
    let Ok(Path(id)) = path else {
        return failure(Locale::from_headers(&headers), Error::Invalid);
    };
    match s.approve(context, id).await {
        Ok(_) => Redirect::to("/admin/commerce").into_response(),
        Err(e) => failure(Locale::from_headers(&headers), e),
    }
}
// Cancellation shares the approval authority and locking order, but never applies
// a domain effect. A second authorized reviewer can retire obsolete intents even
// after the original requester has lost authority.
impl<A: rbac::AccountStateReader, E: Effects> Commerce<A, E> {
    async fn cancel(&self, context: rbac::CheckContext, id: Uuid) -> Result<(), Error> {
        if !self.flags.enabled {
            return Err(Error::Disabled);
        }
        if !valid_id(id) {
            return Err(Error::Invalid);
        }
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        let (original, target, saved): (Uuid, Uuid, Value) = sqlx::query_as(
            "SELECT actor_id,target_id,command FROM commerce_operations WHERE id=$1 AND actor_id IS NOT NULL",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Invalid)?;
        let saved: Command = serde_json::from_value(saved).map_err(|_| Error::Unavailable)?;
        let owner = payment_owner(&mut tx, &saved, target).await?;
        rbac::lock_accounts_and_mutation(&mut tx, &[context.account, original, owner]).await?;
        let row = sqlx::query("SELECT command,requires_approval,result,approved_by FROM commerce_operations WHERE id=$1 FOR UPDATE")
            .bind(id).fetch_one(&mut *tx).await?;
        let command: Command =
            serde_json::from_value(row.try_get("command")?).map_err(|_| Error::Unavailable)?;
        command.validate(self.flags)?;
        self.authorize_in(&mut tx, context, &command).await?;
        if original == context.account
            || owner == context.account
            || !row.try_get::<bool, _>("requires_approval")?
        {
            return Err(Error::Denied);
        }
        let cancelled = json!({"status":"cancelled"});
        if let Some(result) = row.try_get::<Option<Value>, _>("result")? {
            if result != cancelled
                || row.try_get::<Option<Uuid>, _>("approved_by")? != Some(context.account)
            {
                return Err(Error::Conflict);
            }
            tx.commit().await?;
            return Ok(());
        }
        complete(&mut tx, id, Some(context.account), cancelled).await?;
        let request = Request {
            request_id: id,
            target,
            reason: String::new(),
            command,
        };
        record(
            &mut tx,
            context.account,
            &request,
            "commerce.cancelled",
            json!({"pending":true}),
            json!({"requested_by":original,"pending":false,"status":"cancelled"}),
        )
        .await?;
        self.authorize_in(&mut tx, context, &request.command)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
async fn cancel<A: rbac::AccountStateReader, E: Effects>(
    State(s): State<Arc<Commerce<A, E>>>,
    Extension(context): Extension<rbac::CheckContext>,
    path: Result<Path<Uuid>, PathRejection>,
    headers: HeaderMap,
) -> Response {
    let Ok(Path(id)) = path else {
        return failure(Locale::from_headers(&headers), Error::Invalid);
    };
    match s.cancel(context, id).await {
        Ok(()) => Redirect::to("/admin/commerce").into_response(),
        Err(e) => failure(Locale::from_headers(&headers), e),
    }
}
pub(super) fn failure(locale: Locale, error: Error) -> Response {
    let (status, key) = match error {
        Error::Invalid => (StatusCode::UNPROCESSABLE_ENTITY, "invalid"),
        Error::Denied => (StatusCode::FORBIDDEN, "denied"),
        Error::Conflict => (StatusCode::CONFLICT, "conflict"),
        Error::Disabled => (StatusCode::NOT_FOUND, "unavailable"),
        Error::RefundPolicy(oteryn_payments::refund_policy::Refusal::ExceedsUnspent { .. }) => {
            (StatusCode::CONFLICT, "refund-spent")
        }
        Error::RefundPolicy(oteryn_payments::refund_policy::Refusal::AlreadyRequested) => {
            (StatusCode::CONFLICT, "refund-already-requested")
        }
        Error::RefundPolicy(oteryn_payments::refund_policy::Refusal::UnavailablePurchase) => {
            (StatusCode::CONFLICT, "refund-unavailable")
        }
        Error::RefundPolicy(oteryn_payments::refund_policy::Refusal::BelowMinorUnit) => {
            (StatusCode::UNPROCESSABLE_ENTITY, "refund-below-minor-unit")
        }
        _ => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    };
    // Only repository-owned Fluent resources are interpolated.
    (status,axum::response::Html(format!("<!doctype html><html lang=\"{}\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><main><h1>{}</h1><a href=\"/admin/commerce\">{}</a></main></html>",locale.0,locale.text(key),locale.text("back")))).into_response()
}

#[cfg(test)]
mod locale_tests {
    use super::*;
    use axum::http::{HeaderValue, header};

    #[test]
    fn commerce_uses_the_selected_portal_language() {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_LANGUAGE, HeaderValue::from_static("en"));
        assert_eq!(Locale::from_headers(&headers).0, "en");
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("other=1; portal_language=pl"),
        );
        assert_eq!(Locale::from_headers(&headers).0, "pl");
    }
}
