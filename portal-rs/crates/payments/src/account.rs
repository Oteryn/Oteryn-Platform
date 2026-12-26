//! Account-scoped read-only premium, payment history and printable receipts.
use askama::Template;
use axum::{
    Extension, Router,
    extract::{Path, RawQuery, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_store::account::{
    PREMIUM_PAGE_SIZE, PremiumEvent, PremiumHistoryQuery, premium_history,
};
use oteryn_web::session::{BrowserSession, SessionLayer};
use sqlx::{PgPool, Row};
use std::{future::Future, pin::Pin, sync::Arc};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use crate::coin_store::CoinPurchases;

/// Implemented only by server-side session adapters, never from request parameters.
pub trait CurrentAccount {
    fn current_account(&self) -> Pin<Box<dyn Future<Output = Option<Uuid>> + Send + '_>>;
}
impl CurrentAccount for BrowserSession {
    fn current_account(&self) -> Pin<Box<dyn Future<Output = Option<Uuid>> + Send + '_>> {
        Box::pin(self.account_id())
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Flags {
    pub panel_premium_payments: bool,
}

/// Route construction keeps the feature absent by default, including receipts.
pub fn router(pool: PgPool, flags: Flags) -> Router {
    let refunds =
        crate::refund_policy::Dispatch::configured(pool.clone(), |key| std::env::var(key).ok());
    router_with_refunds(pool, flags, refunds)
}

pub(super) fn router_with_refunds(
    pool: PgPool,
    flags: Flags,
    refunds: Option<crate::refund_policy::Dispatch>,
) -> Router {
    if !flags.panel_premium_payments {
        return Router::new();
    }
    panel_router(pool, refunds)
}

pub(crate) fn panel_router(
    pool: PgPool,
    refunds: Option<crate::refund_policy::Dispatch>,
) -> Router {
    Router::new()
        .route("/{lang}/panel/premium", get(premium))
        .route(
            "/{lang}/panel/payments",
            get(history).layer(Extension(refunds.map(Arc::new))),
        )
        .route("/{lang}/panel/payments/statement", get(statement::show))
        .route("/{lang}/panel/payments/receipts/{id}", get(receipt))
        .route_layer(middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            oteryn_web::session::middleware,
        ))
        .layer(middleware::from_fn(private_response))
        .with_state(pool)
}

pub fn configured_router(pool: PgPool) -> Router {
    router(
        pool,
        Flags {
            panel_premium_payments: std::env::var("PANEL_PREMIUM_PAYMENTS").as_deref()
                == Ok("true"),
        },
    )
}

#[derive(Clone, Copy)]
pub(crate) struct Locale(pub(crate) &'static str);
impl Locale {
    pub(crate) fn parse(lang: &str) -> Result<Self, StatusCode> {
        match lang {
            "pl" => Ok(Self("pl")),
            "en" => Ok(Self("en")),
            _ => Err(StatusCode::NOT_FOUND),
        }
    }
    pub(crate) fn text(self, key: &str) -> String {
        let source = if self.0 == "pl" {
            include_str!("../templates/account/pl.ftl")
        } else {
            include_str!("../templates/account/en.ftl")
        };
        let Ok(resource) = FluentResource::try_new(source.to_owned()) else {
            return String::new();
        };
        let Ok(language) = self.0.parse() else {
            return String::new();
        };
        let mut bundle = FluentBundle::new(vec![language]);
        if bundle.add_resource(resource).is_err() {
            return String::new();
        }
        bundle
            .get_message(key)
            .and_then(|message| message.value())
            .map(|pattern| {
                bundle
                    .format_pattern(pattern, None, &mut vec![])
                    .into_owned()
            })
            .unwrap_or_default()
    }
}
async fn identity(session: &impl CurrentAccount, locale: Locale) -> Result<Uuid, Redirect> {
    session
        .current_account()
        .await
        .ok_or_else(|| Redirect::to(&format!("/{}/login", locale.0)))
}

#[derive(Template)]
#[template(path = "account/page.html")]
struct Page {
    lang: &'static str,
    title: String,
    premium_label: String,
    payments_label: String,
    statement_label: String,
    order_label: String,
    coins_label: String,
    sandbox_label: Option<String>,
    status_label: String,
    amount_label: String,
    date_label: String,
    receipt_label: String,
    refund_details_label: String,
    empty_label: String,
    previous_label: String,
    next_label: String,
    paging_label: String,
    print_label: String,
    payment_reference: String,
    payment_label: String,
    locale: Locale,
    rows: Vec<Entry>,
    previous: Option<u32>,
    next: Option<u32>,
    printable: bool,
}
impl Page {
    fn new(locale: Locale, title: &str) -> Self {
        Self {
            lang: locale.0,
            title: locale.text(title),
            premium_label: locale.text("premium"),
            payments_label: locale.text("payments"),
            statement_label: locale.text("statement"),
            order_label: locale.text("sandbox-order"),
            coins_label: locale.text("sandbox-coins"),
            sandbox_label: None,
            status_label: locale.text("status"),
            amount_label: locale.text("amount"),
            date_label: locale.text("date"),
            receipt_label: locale.text("receipt"),
            refund_details_label: locale.text("coin-refund-details"),
            empty_label: locale.text("empty"),
            previous_label: locale.text("previous"),
            next_label: locale.text("next"),
            paging_label: locale.text("paging"),
            print_label: locale.text("print"),
            payment_reference: locale.text("payment-reference"),
            locale,
            payment_label: locale.text("payment-entry"),
            rows: vec![],
            previous: None,
            next: None,
            printable: false,
        }
    }
}
async fn private_response(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    for (name, value) in [
        (header::CACHE_CONTROL, "private, no-store"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (
            header::STRICT_TRANSPORT_SECURITY,
            "max-age=63072000; includeSubDomains",
        ),
    ] {
        response
            .headers_mut()
            .insert(name, header::HeaderValue::from_static(value));
    }
    response
}
fn render(page: &Page) -> Response {
    oteryn_web::render(page)
}
fn date(value: OffsetDateTime) -> Result<String, StatusCode> {
    value
        .format(&Rfc3339)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}
#[derive(Template)]
#[template(path = "account/premium.html")]
struct PremiumPage {
    locale: Locale,
    status: String,
    available: bool,
    game_unavailable: String,
    end: Option<String>,
    events: Vec<PremiumRow>,
    receipt: Option<PurchaseReceipt>,
    previous: Option<u32>,
    next: Option<u32>,
}

struct PremiumRow {
    event: &'static str,
    date: String,
    end: String,
    revision: i64,
    days: Option<i32>,
    order: Option<Uuid>,
}

struct PurchaseReceipt {
    order: Uuid,
    date: String,
    coins: i64,
}

impl TryFrom<PremiumEvent> for PremiumRow {
    type Error = StatusCode;

    fn try_from(event: PremiumEvent) -> Result<Self, Self::Error> {
        Ok(Self {
            event: if event.entitlement.revoked {
                "revocation"
            } else {
                "grant"
            },
            date: date(event.recorded_at)?,
            end: end_date(event.entitlement.until)?,
            revision: event.entitlement.revision,
            days: event.days,
            order: event.purchase.map(|purchase| purchase.order),
        })
    }
}

fn end_date(until: i64) -> Result<String, StatusCode> {
    date(OffsetDateTime::from_unix_timestamp(until).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?)
}

fn premium_query(query: Option<&str>) -> Result<PremiumHistoryQuery, StatusCode> {
    if let Some(id) = query.and_then(|query| query.strip_prefix("receipt=")) {
        return Uuid::parse_str(id)
            .ok()
            .filter(|uuid| uuid.to_string() == id)
            .map(PremiumHistoryQuery::Receipt)
            .ok_or(StatusCode::BAD_REQUEST);
    }
    paging(query).map(PremiumHistoryQuery::Page)
}

async fn premium(
    State(pool): State<PgPool>,
    Extension(session): Extension<BrowserSession>,
    Path(lang): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, StatusCode> {
    let locale = Locale::parse(&lang)?;
    let account = match identity(&session, locale).await {
        Ok(id) => id,
        Err(redirect) => return Ok(redirect.into_response()),
    };
    let query = premium_query(query.as_deref())?;
    let mut page = PremiumPage {
        locale,
        status: oteryn_ui::text(locale.0, "error-503-title"),
        available: false,
        game_unavailable: oteryn_ui::text(locale.0, "online-unavailable"),
        end: None,
        events: Vec::new(),
        receipt: None,
        previous: None,
        next: None,
    };
    let history = match premium_history(&pool, account, query).await {
        Ok(history) => history,
        Err(_) => {
            return Ok((StatusCode::SERVICE_UNAVAILABLE, oteryn_web::render(&page)).into_response());
        }
    };
    page.available = true;
    let mut events = history.events;
    match query {
        PremiumHistoryQuery::Page(number) => {
            page.status = locale.text(history.current.as_ref().map_or("NONE", |entitlement| {
                entitlement.classify(OffsetDateTime::now_utc().unix_timestamp())
            }));
            page.end = history
                .current
                .map(|entitlement| end_date(entitlement.until))
                .transpose()?;
            if events.len() > PREMIUM_PAGE_SIZE {
                events.truncate(PREMIUM_PAGE_SIZE);
                page.next = next_page(number);
            }
            page.previous = previous_page(number);
        }
        PremiumHistoryQuery::Receipt(_) => {
            let purchase = events
                .first()
                .and_then(|event| event.purchase.as_ref())
                .ok_or(StatusCode::NOT_FOUND)?;
            page.receipt = Some(PurchaseReceipt {
                order: purchase.order,
                date: date(purchase.purchased_at)?,
                coins: purchase.coins,
            });
        }
    }
    page.events = events
        .into_iter()
        .map(PremiumRow::try_from)
        .collect::<Result<_, _>>()?;
    Ok(oteryn_web::render(&page))
}

/// Strict, bounded pages avoid overflow, duplicate parameters and expensive offsets.
const MAX_PAGE: u32 = 10_000;

fn next_page(page: u32) -> Option<u32> {
    (page < MAX_PAGE).then_some(page + 1)
}

fn previous_page(page: u32) -> Option<u32> {
    (page > 1).then_some(page - 1)
}

fn paging(query: Option<&str>) -> Result<u32, StatusCode> {
    let Some(query) = query.filter(|query| !query.is_empty()) else {
        return Ok(1);
    };
    let value = query.strip_prefix("page=").ok_or(StatusCode::BAD_REQUEST)?;
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let page: u32 = value.parse().map_err(|_| StatusCode::BAD_REQUEST)?;
    if !(1..=MAX_PAGE).contains(&page) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(page)
}
// A capture and a wallet posting are separate facts. Use the same evidence
// on the history page, printable receipt and statement.
macro_rules! credit_state {
    () => {
        "CASE WHEN p.state='succeeded' THEN CASE
          WHEN o.state='processing' AND o.review_required THEN 'coins-held'
          WHEN EXISTS (
            SELECT FROM wallet_operations w JOIN wallet_entries e
              ON e.operation_id=w.id AND e.account_id=w.account_id
            WHERE w.id=p.id AND w.kind='top_up' AND w.account_id=p.account_id
              AND w.amount=e.available_delta AND e.reserved_delta=0 AND w.amount>0
          ) THEN 'coins-added'
          WHEN EXISTS (
            SELECT FROM store_web_topups t
            WHERE (t.payment_intent_id=p.id OR (t.payment_intent_id IS NULL AND t.intended_payment_intent_id=p.id))
              AND (t.intended_payment_intent_id IS NULL OR t.intended_payment_intent_id=p.id)
              AND t.account_id=p.account_id AND t.minor_units=p.amount AND t.currency=p.currency
          ) THEN CASE WHEN EXISTS (
            SELECT FROM outbox j WHERE j.kind='wallet.top_up' AND j.state='dead'
              AND j.idempotency_key=COALESCE((
                SELECT replacement.idempotency_key FROM commerce_refunds r
                JOIN outbox replacement ON replacement.kind='wallet.top_up'
                  AND replacement.idempotency_key='refund-refused:' || r.operation_id::text
                WHERE r.intent_id=p.id AND r.account_id=p.account_id
              ),p.id::text)
          ) THEN 'coins-held' ELSE 'coins-pending' END
          WHEN o.id IS NOT NULL THEN 'coins-pending'
        END END AS credit"
    };
}

macro_rules! payment_state {
    () => {
        concat!(
            "CASE WHEN o.cancelled_at IS NOT NULL THEN 'cancelled'
             WHEN ",
            crate::refund_policy::refund_delivery_exhausted!("o"),
            " THEN 'coin-refund-exhausted'
             WHEN o.code='COIN_ORDER_REFUND_QUEUED' THEN 'coin-refund-queued'
             WHEN o.code='COIN_ORDER_PARTIALLY_REFUNDED' THEN 'coin-refund-partial'
             WHEN o.code='COIN_ORDER_REFUND_REFUSED' THEN 'coin-refund-refused'
             WHEN o.code='COIN_ORDER_REFUND_UNPAID' THEN 'coin-refund-unpaid'
             ELSE p.state END AS state"
        )
    };
}

mod statement;

// A receipt records the original sale. Current delivery and refund states
// are shown alongside it, and excluded from the saved copy.
macro_rules! sale {
    () => {
        "p.provider='test' AS sandbox,
         CASE WHEN i.line_version=1 THEN i.line_order ELSE l.order_id END AS sale_order,
         CASE WHEN i.line_version=1 THEN i.line_coins ELSE l.coins END AS quantity,
         CASE WHEN i.line_version=1 THEN i.line_exponent ELSE l.exponent END AS exponent,"
    };
}

#[derive(Debug)]
struct Sale {
    amount: String,
    order: Option<Uuid>,
    coins: Option<i64>,
    sandbox: bool,
    support: bool,
}

fn sale_amount(
    locale: Locale,
    minor_units: i64,
    currency: String,
    exponent: Option<i16>,
) -> String {
    match exponent {
        Some(n @ 0..=3) => crate::coin::Price {
            minor_units,
            currency,
            exponent: n as u8,
        }
        .display_for_locale(locale.0),
        _ => oteryn_store::web::history_view::payment_amount(locale.0, minor_units, &currency),
    }
}

impl Sale {
    fn read(row: &sqlx::postgres::PgRow, locale: Locale) -> Result<Self, sqlx::Error> {
        let sandbox = row.try_get("sandbox")?;
        let minor_units = row.try_get("amount")?;
        let currency: String = row.try_get("currency")?;
        let amount = if sandbox {
            sale_amount(locale, minor_units, currency, row.try_get("exponent")?)
        } else {
            format!("{minor_units} {currency} {}", locale.text("minor"))
        };
        Ok(Self {
            amount,
            sandbox,
            order: row.try_get("sale_order")?,
            coins: row.try_get("quantity")?,
            support: sandbox && std::env::var("OTERYN_SUPPORT_TICKETS").as_deref() == Ok("true"),
        })
    }
}

#[derive(Debug)]
struct Entry {
    id: Uuid,
    sale: Sale,
    status: String,
    date: String,
    receipt: Option<Uuid>,
    payment: Option<Uuid>,
    refund_checkout: Option<String>,
    credit: Option<String>,
    held_checkout: Option<String>,
}
// The list also opens before the receipt-line migration has run.
macro_rules! entries_sql {
    ($sale:expr, $lines:expr) => {
        concat!("SELECT p.id,p.amount,p.currency,",$sale,credit_state!(),",",payment_state!(),",p.created_at,i.id AS receipt,
        CASE WHEN p.state='succeeded' AND o.review_required AND o.state='processing' AND o.environment=$4
             THEN o.id END AS held_order,
        CASE WHEN o.state='paid' AND NOT o.review_required AND p.state='succeeded'
                  AND o.code=$3 AND EXISTS (SELECT FROM refundable_coin_purchase_lots l WHERE l.order_id=o.id)
             THEN o.id END AS refund_order
        FROM payment_intents p ",$lines,"
        LEFT JOIN coin_purchase_orders o ON o.payment_intent_id=p.id AND o.payer_account_id=p.account_id
        LEFT JOIN invoices i ON i.intent_id=p.id AND i.account_id=p.account_id AND i.amount=p.amount AND i.currency=p.currency AND p.state IN ('succeeded','refunded','chargeback') WHERE p.account_id=$1 ORDER BY p.created_at DESC,p.id DESC LIMIT 21 OFFSET $2")
    };
}

async fn entries(
    pool: &PgPool,
    account: Uuid,
    page: u32,
    locale: Locale,
    checkout_environment: Option<&str>,
    refunds: Option<&crate::refund_policy::Dispatch>,
) -> Result<Vec<Entry>, sqlx::Error> {
    let statement = if crate::storage::receipt_lines(pool).await? {
        entries_sql!(
            sale!(),
            "LEFT JOIN sandbox_payment_lines l ON l.intent_id=p.id AND l.account_id=p.account_id"
        )
    } else {
        entries_sql!(
            "p.provider='test' AS sandbox,NULL::uuid AS sale_order,
             NULL::bigint AS quantity,NULL::smallint AS exponent,",
            ""
        )
    };
    let rows = sqlx::query(statement)
        .bind(account)
        .bind(i64::from(page - 1) * 20)
        .bind(crate::coin::OrderState::Paid.code())
        .bind(checkout_environment)
        .fetch_all(pool)
        .await?;
    let refund_orders = if let Some(refunds) = refunds {
        let candidates = rows
            .iter()
            .map(|row| row.try_get::<Option<Uuid>, _>("refund_order"))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            Vec::new()
        } else {
            refunds.offerable_orders(&candidates).await?
        }
    } else {
        Vec::new()
    };
    rows.into_iter()
        .map(|row| {
            Ok(Entry {
                id: row.try_get("id")?,
                sale: Sale::read(&row, locale)?,
                status: locale.text(&row.try_get::<String, _>("state")?),
                credit: row
                    .try_get::<Option<&str>, _>("credit")?
                    .map(|key| locale.text(key)),
                date: row.try_get::<OffsetDateTime, _>("created_at")?.to_string(),
                receipt: row.try_get("receipt")?,
                payment: None,
                held_checkout: row
                    .try_get::<Option<Uuid>, _>("held_order")?
                    .map(|id| format!("{}?lang={}", crate::coin::checkout_path(id), locale.0)),
                refund_checkout: row
                    .try_get::<Option<Uuid>, _>("refund_order")?
                    .filter(|order| refund_orders.contains(order))
                    .map(|id| format!("{}?lang={}", crate::coin::checkout_path(id), locale.0)),
            })
        })
        .collect()
}
async fn history(
    State(pool): State<PgPool>,
    checkout: Option<Extension<Arc<CoinPurchases>>>,
    Extension(session): Extension<BrowserSession>,
    Extension(refunds): Extension<Option<Arc<crate::refund_policy::Dispatch>>>,
    Path(lang): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, StatusCode> {
    let locale = Locale::parse(&lang)?;
    let account = match identity(&session, locale).await {
        Ok(id) => id,
        Err(redirect) => return Ok(redirect.into_response()),
    };
    let number = paging(query.as_deref())?;
    let mut page = Page::new(locale, "payments");
    page.sandbox_label = crate::coin_http::browser::enabled().then(|| locale.text("sandbox-title"));
    let refund_dispatch = match checkout.as_deref() {
        Some(checkout) => checkout.refund_dispatch_for_order(),
        None => refunds.as_deref(),
    };
    page.rows = entries(
        &pool,
        account,
        number,
        locale,
        checkout.as_ref().map(|service| service.environment()),
        refund_dispatch,
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if page.rows.len() > 20 {
        page.rows.truncate(20);
        page.next = next_page(number);
    }
    page.previous = previous_page(number);
    Ok(render(&page))
}
async fn receipt_entry(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    locale: Locale,
) -> Result<Option<Entry>, sqlx::Error> {
    let row = sqlx::query(concat!(
        "SELECT i.id,i.intent_id,i.amount,i.currency,
         CASE WHEN p.provider='test' THEN coalesce(o.sandbox_captured_at,i.created_at) ELSE i.created_at END AS created_at,
         p.state,",sale!(),credit_state!()," FROM invoices i
         JOIN payment_intents p ON p.id=i.intent_id AND p.account_id=i.account_id
           AND p.amount=i.amount AND p.currency=i.currency
         LEFT JOIN sandbox_payment_lines l ON l.intent_id=p.id AND l.account_id=p.account_id
        LEFT JOIN coin_purchase_orders o ON o.payment_intent_id=p.id AND o.payer_account_id=p.account_id
         WHERE i.id=$1 AND i.account_id=$2 AND p.state IN ('succeeded','refunded','chargeback')"),
    )
    .bind(id)
    .bind(account)
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        Ok(Entry {
            id: row.try_get("id")?,
            sale: Sale::read(&row, locale)?,
            status: locale.text(&row.try_get::<String, _>("state")?),
            credit: row
                .try_get::<Option<&str>, _>("credit")?
                .map(|key| locale.text(key)),
            date: row.try_get::<OffsetDateTime, _>("created_at")?.to_string(),
            receipt: None,
            payment: Some(row.try_get("intent_id")?),
            refund_checkout: None,
            held_checkout: None,
        })
    })
    .transpose()
}
async fn receipt(
    State(pool): State<PgPool>,
    Extension(session): Extension<BrowserSession>,
    Path((lang, id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Result<Response, StatusCode> {
    let locale = Locale::parse(&lang)?;
    let account = match identity(&session, locale).await {
        Ok(id) => id,
        Err(redirect) => return Ok(redirect.into_response()),
    };
    let id = Uuid::parse_str(&id).map_err(|_| StatusCode::NOT_FOUND)?;
    let download = match query.as_deref() {
        None | Some("") => false,
        Some("download=1") => true,
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    let entry = receipt_entry(&pool, account, id, locale)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if download {
        if !entry.sale.sandbox {
            return Err(StatusCode::NOT_FOUND);
        }
        let payment = entry.payment.ok_or(StatusCode::NOT_FOUND)?;
        let mut copy = format!(
            "{} {id} · v1\n{} {payment}\n{} {}\n{} {}\n{}\n",
            locale.text("receipt"),
            locale.text("payment-reference"),
            locale.text("date"),
            entry.date,
            locale.text("amount"),
            entry.sale.amount,
            locale.text("test-method")
        );
        if let (Some(order), Some(coins)) = (entry.sale.order, entry.sale.coins) {
            copy.push_str(&format!(
                "{} {order}\n{} {coins}\n",
                locale.text("sandbox-reference"),
                locale.text("sandbox-coins")
            ));
        }
        return Ok((
            [(
                header::CONTENT_DISPOSITION,
                "attachment; filename=receipt.txt",
            )],
            copy,
        )
            .into_response());
    }
    let mut page = Page::new(locale, "receipt");
    page.printable = true;
    page.rows.push(entry);
    Ok(render(&page))
}

#[cfg(test)]
#[path = "account_tests.rs"]
mod tests;

#[cfg(test)]
pub(crate) use tests::cookie as test_session_cookie;
