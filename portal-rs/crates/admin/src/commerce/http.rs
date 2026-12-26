use super::{
    audit_change::{CommerceAudit, ValueDecision},
    *,
};
use crate::{
    staff_actions::{self, Action as StaffAction, Guard, StepUp},
    web::{self, PanelConfig, StaffSession},
};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{
        Path, Query, Request as HttpRequest, State,
        rejection::{FormRejection, PathRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use oteryn_payments::Amount;
use oteryn_store::delivery::ServiceRefundRefusal;
use oteryn_ui::Chrome;
use oteryn_web::csrf::Verified;
use oteryn_web::session::BrowserSession;
use sqlx::Connection;
use std::sync::Arc;

pub(super) type StaffMutation = (
    Extension<rbac::CheckContext>,
    Extension<rbac::MutationAuthorization>,
    Option<Extension<Verified>>,
);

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
    let legacy_review = if service.flags.payments {
        Router::new()
            .route(
                "/admin/commerce/reconcile",
                get(panels::payments::review).post(panels::payments::record_review),
            )
            .with_state(service.pool.clone())
            .route_layer(middleware::from_fn_with_state(
                service.clone(),
                require_review::<A, E>,
            ))
    } else {
        Router::new()
    };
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
        .merge(legacy_review)
        .route_layer(middleware::from_fn_with_state(
            service,
            authorize_panel::<A, E>,
        ))
}

async fn require_review<A: rbac::AccountStateReader, E: Effects>(
    State(service): State<Arc<Commerce<A, E>>>,
    Extension(context): Extension<rbac::CheckContext>,
    request: HttpRequest,
    next: Next,
) -> Response {
    match service.authorize(context, &Command::Reconcile).await {
        Ok(()) => next.run(request).await,
        Err(error) => failure(Locale::from_headers(request.headers()), error),
    }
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
pub fn configured_router(
    pool: PgPool,
    store: oteryn_store::purchase::Settings,
) -> Result<Router, Box<dyn std::error::Error>> {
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
            store,
        ),
        pool,
        rbac::Permission::Access,
    )
}
pub(super) fn configured_routes(
    pool: PgPool,
    flags: Flags,
    payments: Option<TestPaymentAdapter>,
    store: oteryn_store::purchase::Settings,
) -> Router {
    let effects = domain_effects(pool.clone(), flags, payments, store);
    let native_refunds = effects.payments.coin_refunds.clone();
    let service = Arc::new(Commerce::new(
        pool.clone(),
        web::PortalIdentity::configured(pool),
        effects,
        flags,
    ));
    let router = routes(service);
    match native_refunds.filter(|_| flags.enabled && flags.payments && flags.refunds) {
        Some(policy) => router.layer(Extension(policy)),
        None => router,
    }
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
const REFUND_REQUESTED: &str = "refund_requested";
const REFUND_REASONS: (&[&str; 1], &[&str; 1]) = (&["refund_verified"], &["refund_withdrawn"]);
const VALUE_REASONS: (&[&str; 1], &[&str; 1]) = (&["value_verified"], &["value_withdrawn"]);

type DecisionReasons = (&'static [&'static str; 1], &'static [&'static str; 1]);

fn decision_reasons(command: &Command) -> Option<DecisionReasons> {
    match command {
        Command::Refund
        | Command::RefundCoins { .. }
        | Command::RequestServiceRefund
        | Command::PayServiceRefund => Some(REFUND_REASONS),
        Command::Grant { .. } | Command::Adjust { .. } | Command::ReverseTransfer => {
            Some(VALUE_REASONS)
        }
        _ => None,
    }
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
    target_label: &'static str,
    verify_reason: &'static str,
    withdraw_reason: &'static str,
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
    refund_notice: Option<&'static str>,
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
    lang: Option<String>,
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
    let locale = match filter.lang.as_deref() {
        Some("en") => Locale("en"),
        Some("pl") => Locale("pl"),
        _ => Locale::from_headers(&headers),
    };
    let intent = filter.intent.as_deref().filter(|id| !id.is_empty());
    let event = filter.event.as_deref().filter(|id| !id.is_empty());
    if !s.flags.payments && (intent.is_some() || event.is_some()) {
        return failure(locale, Error::Disabled);
    }
    let commands: Vec<_> = [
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
        ("refund", Command::Refund),
        ("refund-coins", Command::RefundCoins { coins: 1 }),
    ]
    .into_iter()
    .filter(|(_, command)| command.validate(s.flags).is_ok())
    .collect();
    let permissions = commands
        .iter()
        .map(|(_, command)| command.permission())
        .chain(s.flags.payments.then(|| Command::Reconcile.permission()))
        .collect();
    let granted = match s.page_permissions(context, permissions).await {
        Ok(granted) => granted,
        Err(Error::Denied) => Default::default(),
        Err(error) => return failure(locale, error),
    };
    let qualification = if s.flags.payments {
        match granted.contains(&Command::Reconcile.permission()) {
            true => {
                match qualification::Qualification::load(&s.pool, locale, intent, event).await {
                    Ok(value) => Some(value),
                    Err(error) => return failure(locale, error),
                }
            }
            false if intent.is_none() && event.is_none() => None,
            false => return failure(locale, Error::Denied),
        }
    } else {
        None
    };
    let refund_providers = s.effects.refund_providers();
    let mut refund_queue = false;
    let mut refund_notice = None;
    let mut actions = vec![];
    for (key, command) in commands {
        if !granted.contains(&command.permission()) {
            continue;
        }
        // Without a configured provider the request could never be approved.
        // Keep the queue of earlier requests visible.
        refund_queue |= key == "refund";
        if !refund_providers.can_submit(&command) {
            refund_notice = Some(if refund_providers.legacy {
                "refund-coins-provider-unavailable"
            } else {
                "refund-provider-unavailable"
            });
            continue;
        }
        actions.push(Action {
            key,
            title: locale.text(key),
            days: key == "grant",
            amount: key == "adjust",
            request: Uuid::now_v7(),
        });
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
    let service_queue = Command::PayServiceRefund.validate(s.flags).is_ok()
        && granted.contains(&Command::PayServiceRefund.permission());
    let operation_status = qualification.as_ref().map(|_| locale.text("status-title"));
    // Apply permission predicates in SQL before exposing any queue entries.
    // Native refunds show their amount at the order's stored currency exponent.
    let rows = sqlx::query(
        "SELECT op.id,op.target_id,op.actor_id,op.command,op.review,coin.exponent
         FROM commerce_operations op
         LEFT JOIN coin_purchase_orders coin ON coin.payment_intent_id=op.target_id
             AND op.command->>'kind' IN ('refund','refund_coins')
         WHERE op.result IS NULL
           AND ($3::uuid IS NULL OR (op.created_at,op.id)>(
               SELECT created_at,id FROM commerce_operations WHERE id=$3))
           AND ((op.command->>'kind' IN ('adjust','reverse_transfer') AND $1)
                OR (op.command->>'kind' IN ('refund','refund_coins') AND $2)
                OR (op.command->>'kind'='grant' AND $4)
                OR (op.command->>'kind' IN ('request_service_refund','pay_service_refund') AND $5))
         ORDER BY op.created_at,op.id LIMIT 101",
    )
    .bind(actions.iter().any(|a| a.key == "adjust"))
    .bind(refund_queue)
    .bind(filter.after)
    .bind(actions.iter().any(|a| a.key == "grant"))
    .bind(service_queue)
    .fetch_all(&s.pool)
    .await;
    let mut pending = match rows.and_then(|rows| {
        rows.into_iter()
            .map(|r| {
                let command: Value = r.try_get("command")?;
                let kind = command
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let label_key = match kind {
                    "refund_coins" => "refund-coins",
                    "reverse_transfer" => "reverse-transfer",
                    "request_service_refund" => "service-refund",
                    "pay_service_refund" => "service-refund-payout",
                    _ => kind,
                };
                let review: Value = r.try_get("review")?;
                let service_target =
                    matches!(kind, "request_service_refund" | "pay_service_refund");
                let label = if let Some(amount) = command
                    .get("amount")
                    .or_else(|| command.get("days"))
                    .or_else(|| command.get("coins"))
                    .or_else(|| review.get("coins").filter(|_| service_target))
                    .and_then(Value::as_i64)
                {
                    format!("{}: {amount}", locale.text(label_key))
                } else {
                    locale.text(label_key)
                };
                let parsed: Command = serde_json::from_value(command.clone())
                    .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
                let (&[verify_reason], &[withdraw_reason]) = decision_reasons(&parsed)
                    .ok_or_else(|| sqlx::Error::Protocol("unexpected approval command".into()))?;
                let amount = review.get("amount").and_then(Value::as_i64);
                let currency = review.get("currency").and_then(Value::as_str);
                let exponent = r
                    .try_get::<Option<i16>, _>("exponent")?
                    .map(u8::try_from)
                    .transpose()
                    .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
                let can_cancel = r.try_get::<Uuid, _>("actor_id")? != context.account;
                let approval_notice = if !refund_providers.can_approve(&parsed, &review) {
                    Some("refund-provider-unavailable")
                } else if parsed.service_refund() && !s.effects.supports_service_refunds() {
                    Some("service-refund-unavailable")
                } else {
                    None
                };
                Ok(Pending {
                    id: r.try_get("id")?,
                    target: r.try_get("target_id")?,
                    actor: r.try_get("actor_id")?,
                    command: label,
                    can_approve: can_cancel && approval_notice.is_none(),
                    can_cancel,
                    approval_notice,
                    target_label: if service_target {
                        "service-refund-unit"
                    } else if kind == "reverse_transfer" {
                        "transfer-operation"
                    } else {
                        "account"
                    },
                    verify_reason,
                    withdraw_reason,

                    adjustment_amount: amount.filter(|_| kind == "adjust"),
                    refund_amount: amount
                        .filter(|_| matches!(kind, "refund" | "refund_coins"))
                        .zip(currency)
                        .map(|(amount, currency)| match exponent {
                            Some(exponent) => oteryn_payments::coin::Price {
                                minor_units: amount,
                                currency: currency.to_owned(),
                                exponent,
                            }
                            .display(),
                            None => format_refund_amount(amount, currency),
                        }),
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()
    }) {
        Ok(value) => value,
        Err(e) => return failure(locale, Error::Storage(e)),
    };
    let next = if pending.len() > 100 {
        pending.truncate(100);
        pending.last().map(|row| row.id)
    } else {
        None
    };
    let csrf = match session.csrf_token().await {
        Ok(v) => v,
        Err(_) => return failure(locale, Error::Unavailable),
    };
    let mut response = oteryn_web::render(&Page {
        locale,
        reconciliation: qualification.is_some(),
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
        refund_notice,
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
    });
    response
        .headers_mut()
        .insert(header::CONTENT_LANGUAGE, HeaderValue::from_static(locale.0));
    response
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
async fn submit<A: rbac::AccountStateReader + 'static, E: Effects + 'static>(
    State(s): State<Arc<Commerce<A, E>>>,
    (Extension(context), Extension(authority), csrf): StaffMutation,
    chrome: Option<Extension<Chrome>>,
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
        ("service-refund", None, None, None) => Command::RequestServiceRefund,
        ("service-refund-payout", None, None, None) => Command::PayServiceRefund,
        _ => return failure(locale, Error::Invalid),
    };
    if let Some(account) = form.wallet_account
        && let Err(error) =
            wallet_console::check_target(&s, context, &command, account, form.target).await
    {
        return failure(locale, error);
    }
    let request = Request {
        request_id: form.request_id,
        target: form.target,
        reason: form.reason,
        command,
    };
    if request.command == Command::Refund || request.command.service_refund() {
        if let Err(error) = s.validate_submission(&request.command) {
            return failure(locale, error);
        }
        let chrome = decision_chrome(chrome, locale);
        let guard = Guard {
            actor: context,
            authority: &authority,
            csrf: csrf.map(|value| value.0),
        };
        let id = request.request_id;
        return match request_refund(&s, guard, request).await {
            Ok(()) => match recorded_cancellation(&s.pool, id).await {
                Ok(false) => Redirect::to("/admin/commerce").into_response(),
                Ok(true) => failure(locale, Error::Cancelled),
                Err(error) => failure(locale, error.into()),
            },
            Err(error) => error.response(&chrome),
        };
    }
    match s.submit(context, request).await {
        Ok(outcome) if outcome.cancelled => failure(locale, Error::Cancelled),
        Ok(_) => match form.wallet_account {
            Some(account) => {
                Redirect::to(&format!("/admin/commerce/wallet?account={account}")).into_response()
            }
            None => Redirect::to("/admin/commerce").into_response(),
        },
        Err(e) => failure(locale, e),
    }
}

/// A replayed refund request reports the recorded cancellation instead of a fresh acceptance.
async fn recorded_cancellation(pool: &sqlx::PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COALESCE(result->>'status' = 'cancelled', false) FROM commerce_operations WHERE id=$1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map(|cancelled| cancelled.unwrap_or(false))
}

async fn request_refund<A: rbac::AccountStateReader + 'static, E: Effects + 'static>(
    service: &Arc<Commerce<A, E>>,
    guard: Guard<'_>,
    mut request: Request,
) -> Result<(), staff_actions::Error> {
    let reason = std::mem::take(&mut request.reason);
    let actor = guard.actor;
    let pool = &service.pool;
    if !valid_id(request.request_id) || !valid_id(request.target) {
        return Err(staff_actions::Error::Invalid);
    }
    service
        .authorize(actor, &request.command)
        .await
        .map_err(approval_error)?;
    let owner = payment_owner(
        &mut *pool.acquire().await?,
        &request.command,
        request.target,
    )
    .await
    .map_err(approval_error)?;
    let service = service.clone();
    staff_actions::run(
        pool,
        guard,
        StaffAction {
            permission: rbac::Permission::ReconcilePayments,
            reason: &reason,
            reason_codes: &[REFUND_REQUESTED],
            step_up: StepUp::SessionMfa,
        },
        || {
            if owner == actor.account {
                return Err(staff_actions::Error::Forbidden);
            }
            Ok((vec![owner], request))
        },
        {
            let service = service.clone();
            move |conn, request| {
                Box::pin(async move {
                    let mut tx = conn.begin().await?;
                    rbac::mutation_budget(&mut tx).await?;
                    let hash = hex::encode(Sha256::digest(REFUND_REQUESTED.as_bytes()));
                    let submission = service
                        .submit_locked(&mut tx, actor, &request, &hash)
                        .await
                        .map_err(approval_error)?;
                    let audit = match submission {
                        Submission::Replay { .. } => None,
                        Submission::Created { review, .. } => {
                            Some(request_audit(&request, &review)?.into())
                        }
                    };
                    tx.commit().await?;
                    Ok(audit)
                })
            }
        },
    )
    .await
}

fn request_audit(request: &Request, review: &Value) -> Result<CommerceAudit, staff_actions::Error> {
    let (id, target) = (request.request_id, request.target);
    Ok(match service_command(&request.command) {
        Some(command) => CommerceAudit::ServiceRefundRequest {
            id,
            unit: target,
            command,
            coins: review
                .get("coins")
                .and_then(Value::as_i64)
                .ok_or(staff_actions::Error::Unavailable)?,
        },
        None => CommerceAudit::RefundRequest {
            id,
            intent: target,
            amount: refund_amount(review)?,
        },
    })
}

/// The recorded name of a Store service refund step.
fn service_command(command: &Command) -> Option<&'static str> {
    match command {
        Command::RequestServiceRefund => Some("request_service_refund"),
        Command::PayServiceRefund => Some("pay_service_refund"),
        _ => None,
    }
}

#[derive(Deserialize)]
struct ApprovalForm {
    #[serde(default)]
    reason: String,
}

async fn approve<A: rbac::AccountStateReader + 'static, E: Effects + 'static>(
    State(s): State<Arc<Commerce<A, E>>>,
    (Extension(context), Extension(authority), csrf): StaffMutation,
    chrome: Option<Extension<Chrome>>,
    path: Result<Path<Uuid>, PathRejection>,
    headers: HeaderMap,
    form: Result<Form<ApprovalForm>, FormRejection>,
) -> Response {
    decide(
        s,
        Guard {
            actor: context,
            authority: &authority,
            csrf: csrf.map(|value| value.0),
        },
        chrome,
        path,
        headers,
        form,
        false,
    )
    .await
}

async fn decide<A: rbac::AccountStateReader + 'static, E: Effects + 'static>(
    service: Arc<Commerce<A, E>>,
    guard: Guard<'_>,
    chrome: Option<Extension<Chrome>>,
    path: Result<Path<Uuid>, PathRejection>,
    headers: HeaderMap,
    form: Result<Form<ApprovalForm>, FormRejection>,
    cancel: bool,
) -> Response {
    let context = guard.actor;
    let locale = Locale::from_headers(&headers);
    let Ok(Path(id)) = path else {
        return failure(locale, Error::Invalid);
    };
    let target =
        match async { approval_target(&mut *service.pool.acquire().await?, id).await }.await {
            Ok(target) => target,
            Err(error) => return failure(locale, error),
        };
    if let Err(error) = target.command.validate(service.flags) {
        return failure(locale, error);
    }
    let Ok(Form(form)) = form else {
        return failure(locale, Error::Invalid);
    };
    let chrome = decision_chrome(chrome, locale);
    let Some((verify, withdraw)) = decision_reasons(&target.command) else {
        return failure(locale, Error::Denied);
    };
    let reason_codes = if cancel { withdraw } else { verify };
    let pool = service.pool.clone();
    let result = staff_actions::run(
        &pool,
        guard,
        StaffAction {
            permission: target.command.permission(),
            reason: &form.reason,
            reason_codes,
            step_up: StepUp::SessionMfa,
        },
        || {
            let mut accounts = vec![target.original];
            accounts.extend_from_slice(&target.target_accounts);
            Ok((accounts, target))
        },
        move |conn, target| {
            Box::pin(async move {
                // Re-arm the outer transaction's deadline before the ledger's
                // savepoint acquires additional domain locks.
                let mut tx = conn.begin().await?;
                rbac::mutation_budget(&mut tx).await?;
                let proposer = target.original;
                let audit = if cancel {
                    service
                        .cancel_locked(&mut tx, context, id, proposer, &target.target_accounts)
                        .await
                        .map_err(approval_error)?
                        .map(|request| cancellation_audit(request, proposer))
                        .transpose()?
                } else {
                    service
                        .approve_locked(&mut tx, context, id, &target.target_accounts)
                        .await
                        .map_err(approval_error)?
                        .map(|(proposer, request, hash, result)| {
                            approval_audit(request, proposer, &hash, &result)
                        })
                        .transpose()?
                };
                tx.commit().await?;
                Ok(audit.map(Into::into))
            })
        },
    )
    .await;
    match result {
        Ok(()) => Redirect::to("/admin/commerce").into_response(),
        Err(error) => error.response(&chrome),
    }
}

fn decision_chrome(chrome: Option<Extension<Chrome>>, locale: Locale) -> Chrome {
    chrome.map(|value| value.0).unwrap_or_else(|| Chrome {
        lang: locale.0.to_owned(),
        ..Chrome::default()
    })
}

fn refund_amount(result: &Value) -> Result<Amount, staff_actions::Error> {
    let missing = staff_actions::Error::Unavailable;
    let amount = Amount {
        minor_units: result
            .get("amount")
            .and_then(Value::as_i64)
            .ok_or(missing)?,
        currency: result
            .get("currency")
            .and_then(Value::as_str)
            .ok_or(staff_actions::Error::Unavailable)?
            .to_owned(),
    };
    amount
        .validate()
        .map_err(|_| staff_actions::Error::Unavailable)?;
    Ok(amount)
}

fn approval_audit(
    request: Request,
    proposer: Uuid,
    reason_hash: &str,
    result: &Value,
) -> Result<CommerceAudit, staff_actions::Error> {
    let Request {
        request_id: id,
        target,
        command,
        ..
    } = request;
    let read_id = |key: &str| {
        result
            .get(key)
            .and_then(Value::as_str)
            .and_then(|value| value.parse().ok())
            .ok_or(staff_actions::Error::Unavailable)
    };
    let change = match command {
        Command::Refund | Command::RefundCoins { .. } => {
            let partial = matches!(command, Command::RefundCoins { .. });
            let coins = result.get("coins").and_then(Value::as_i64);
            if partial && coins.is_none() {
                return Err(staff_actions::Error::Unavailable);
            }
            return Ok(CommerceAudit::RefundApproval {
                id,
                intent: target,
                proposer,
                amount: refund_amount(result)?,
                partial,
                coins,
                queued: result
                    .get("queued")
                    .and_then(Value::as_bool)
                    .ok_or(staff_actions::Error::Unavailable)?,
            });
        }
        Command::ReverseTransfer => ValueDecision::TransferReversalApproved {
            ledger: read_id("operation")?,
            reason_sha256: reason_hash.to_owned(),
        },
        Command::Adjust { amount } => ValueDecision::WalletApproved {
            coins: amount,
            ledger: read_id("operation")?,
        },
        Command::Grant { days } => ValueDecision::PremiumApproved {
            days,
            entitlement: read_id("entitlement")?,
            revision: result
                .get("revision")
                .and_then(Value::as_i64)
                .ok_or(staff_actions::Error::Unavailable)?,
        },
        Command::RequestServiceRefund => ValueDecision::ServiceRefundRequested {
            operation: read_id("operation")?,
        },
        Command::PayServiceRefund => {
            let coins = |key: &str| {
                result
                    .get(key)
                    .and_then(Value::as_i64)
                    .ok_or(staff_actions::Error::Unavailable)
            };
            ValueDecision::ServiceRefundPaid {
                owed: coins("coins")?,
                credited: coins("credited")?,
                ledger: read_id("operation")?,
            }
        }
        _ => return Err(staff_actions::Error::Forbidden),
    };
    Ok(CommerceAudit::ValueDecision {
        id,
        target,
        proposer,
        change,
    })
}

fn cancellation_audit(
    request: Request,
    proposer: Uuid,
) -> Result<CommerceAudit, staff_actions::Error> {
    let Request {
        request_id: id,
        target,
        command,
        ..
    } = request;
    let change = match command {
        Command::Refund | Command::RefundCoins { .. } => {
            return Ok(CommerceAudit::RefundCancellation {
                id,
                intent: target,
                proposer,
                coins: match command {
                    Command::RefundCoins { coins } => Some(coins),
                    _ => None,
                },
            });
        }
        Command::ReverseTransfer => ValueDecision::TransferReversalCancelled,
        Command::Adjust { amount } => ValueDecision::WalletCancelled { coins: amount },
        Command::Grant { days } => ValueDecision::PremiumCancelled { days },
        _ => match service_command(&command) {
            Some(command) => ValueDecision::ServiceRefundCancelled { command },
            None => return Err(staff_actions::Error::Forbidden),
        },
    };
    Ok(CommerceAudit::ValueDecision {
        id,
        target,
        proposer,
        change,
    })
}

fn approval_error(error: Error) -> staff_actions::Error {
    match error {
        Error::Denied => staff_actions::Error::Forbidden,
        Error::Invalid => staff_actions::Error::Invalid,
        Error::Conflict | Error::Cancelled => staff_actions::Error::Conflict,
        Error::ServiceRefund(refusal) => staff_actions::Error::Refused(match refusal {
            ServiceRefundRefusal::NotOpen => "staff-service-refund-not-open",
            ServiceRefundRefusal::NothingOwed => "staff-service-refund-nothing-owed",
            ServiceRefundRefusal::AccountClosed => "staff-service-refund-account-closed",
            ServiceRefundRefusal::BalanceFull => "staff-service-refund-balance-full",
            ServiceRefundRefusal::WalletRefused => "staff-service-refund-wallet-refused",
        }),
        Error::RefundPolicy(_) | Error::Disabled | Error::Unavailable | Error::Storage(_) => {
            staff_actions::Error::Unavailable
        }
    }
}
// Cancellation shares the approval authority and locking order, but never applies
// a domain effect. A second authorized reviewer can retire obsolete intents even
// after the original requester has lost authority.
impl<A: rbac::AccountStateReader, E: Effects> Commerce<A, E> {
    async fn cancel_locked(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: rbac::CheckContext,
        id: Uuid,
        original: Uuid,
        target_accounts: &[Uuid],
    ) -> Result<Option<Request>, Error> {
        let row = sqlx::query("SELECT target_id,command,requires_approval,result,approved_by FROM commerce_operations WHERE id=$1 FOR UPDATE")
            .bind(id).fetch_one(&mut **tx).await?;
        let command: Command =
            serde_json::from_value(row.try_get("command")?).map_err(|_| Error::Unavailable)?;
        command.validate(self.flags)?;
        self.authorize_in(tx, context, &command).await?;
        if original == context.account
            || target_accounts.contains(&context.account)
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
            return Ok(None);
        }
        complete(tx, id, Some(context.account), cancelled).await?;
        Ok(Some(Request {
            request_id: id,
            target: row.try_get("target_id")?,
            reason: String::new(),
            command,
        }))
    }
}
async fn cancel<A: rbac::AccountStateReader + 'static, E: Effects + 'static>(
    State(service): State<Arc<Commerce<A, E>>>,
    (Extension(context), Extension(authority), csrf): StaffMutation,
    chrome: Option<Extension<Chrome>>,
    path: Result<Path<Uuid>, PathRejection>,
    headers: HeaderMap,
    form: Result<Form<ApprovalForm>, FormRejection>,
) -> Response {
    decide(
        service,
        Guard {
            actor: context,
            authority: &authority,
            csrf: csrf.map(|value| value.0),
        },
        chrome,
        path,
        headers,
        form,
        true,
    )
    .await
}
pub(super) fn failure(locale: Locale, error: Error) -> Response {
    let (status, key) = match error {
        Error::Invalid => (StatusCode::UNPROCESSABLE_ENTITY, "invalid"),
        Error::Denied => (StatusCode::FORBIDDEN, "denied"),
        Error::Conflict | Error::ServiceRefund(_) => (StatusCode::CONFLICT, "conflict"),
        Error::Cancelled => (StatusCode::CONFLICT, "request-cancelled"),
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
    let message = locale.text(key);
    (
        status,
        axum::response::Html(format!(
            "<!doctype html><html lang=\"{}\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{message}</title></head><body><main><h1>{message}</h1><a href=\"/admin/commerce\">{}</a></main></body></html>",
            locale.0,
            locale.text("back"),
        )),
    )
        .into_response()
}

#[cfg(test)]
mod locale_tests {
    use super::*;
    use axum::http::{HeaderValue, header};

    #[test]
    fn native_coin_refunds_support_both_audited_decisions() -> Result<(), String> {
        let request = Request {
            request_id: Uuid::now_v7(),
            target: Uuid::now_v7(),
            reason: String::new(),
            command: Command::RefundCoins { coins: 15 },
        };
        let proposer = Uuid::now_v7();
        assert_eq!(
            decision_reasons(&request.command),
            Some((&["refund_verified"], &["refund_withdrawn"]))
        );
        let approval = approval_audit(
            request.clone(),
            proposer,
            "",
            &json!({"amount": 125, "currency": "PLN", "queued": true, "coins": 15}),
        )
        .map_err(|error| format!("native coin approval audit: {error:?}"))?;
        let (event, payment, _, change) = approval.project();
        assert_eq!((event, payment), ("commerce.approved", request.target));
        assert_eq!(change["command"], "refund_coins");
        assert_eq!(change["result"]["amount"], 125);
        assert_eq!(change["result"]["coins"], 15);

        let payment_id = request.target;
        let cancellation = cancellation_audit(request, proposer)
            .map_err(|error| format!("native coin cancellation audit: {error:?}"))?;
        let (event, payment, _, change) = cancellation.project();
        assert_eq!((event, payment), ("commerce.cancelled", payment_id));
        assert_eq!(change["command"], "refund_coins");
        assert_eq!(change["coins"], 15);
        Ok(())
    }

    #[test]
    fn wallet_reversal_unit_supports_both_audited_decisions() -> Result<(), String> {
        let request = Request {
            request_id: Uuid::now_v7(),
            target: Uuid::now_v7(),
            reason: String::new(),
            command: Command::ReverseTransfer,
        };
        let proposer = Uuid::now_v7();
        let ledger = Uuid::now_v7();
        let digest = "a".repeat(64);
        assert_eq!(decision_reasons(&request.command), Some(VALUE_REASONS));
        let approval = approval_audit(
            request.clone(),
            proposer,
            &digest,
            &json!({"operation": ledger}),
        )
        .map_err(|error| format!("transfer reversal approval audit: {error:?}"))?;
        let (event, transfer, _, change) = approval.project();
        assert_eq!((event, transfer), ("commerce.approved", request.target));
        assert_eq!(change["command"], "reverse_transfer");
        assert_eq!(change["result"]["operation"], json!(ledger));
        assert_eq!(change["result"]["reason_sha256"], digest);

        let transfer_id = request.target;
        let cancellation = cancellation_audit(request, proposer)
            .map_err(|error| format!("transfer reversal cancellation audit: {error:?}"))?;
        let (event, transfer, _, change) = cancellation.project();
        assert_eq!((event, transfer), ("commerce.cancelled", transfer_id));
        assert_eq!(change["command"], "reverse_transfer");
        assert_eq!(change["result"]["status"], "cancelled");
        Ok(())
    }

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
