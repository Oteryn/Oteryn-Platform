//! Default-off, private SSR shop. Browser state never supplies the acting account.
use std::{future::Future, pin::Pin, sync::Arc};

use askama::Template;
use axum::{
    Extension, Router,
    extract::{Path, Query, RawQuery, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use fluent_bundle::{FluentArgs, FluentBundle, FluentResource};
use oteryn_wallet::op_auth::{self, Binding, Challenge, Effect};
use oteryn_web::session::{BrowserSession, SessionLayer};
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

#[path = "web_backend.rs"]
pub(crate) mod backend;
pub use backend::{Access, Backend, Buy, Domain, TopUps, configured as configured_backend};
#[path = "web_history.rs"]
pub mod history_view;

pub type FutureResult<'a, T> = Pin<Box<dyn Future<Output = Result<T, Error>> + Send + 'a>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Denied,
    Conflict,
    Unavailable,
    Limited(u32),
    OutgoingFrozen,
    SensitiveHold(time::OffsetDateTime),
    InsufficientFunds,
    CoinsPendingMaturity {
        transferable: i64,
        eligible_at: time::OffsetDateTime,
    },
}
impl From<crate::purchase::Error> for Error {
    fn from(error: crate::purchase::Error) -> Self {
        use crate::purchase::Error as E;
        match error {
            E::Invalid => Self::Invalid,
            E::Conflict => Self::Conflict,
            E::Limited(n) => Self::Limited(n),
            E::Unauthorized | E::UnknownAccount => Self::Denied,
            E::Unavailable => Self::Unavailable,
            E::Funding(refusal) => Self::from(oteryn_wallet::Error::Refused(refusal)),
        }
    }
}
impl From<oteryn_wallet::Error> for Error {
    fn from(error: oteryn_wallet::Error) -> Self {
        use oteryn_wallet::{Error as E, Refusal as R};
        match error {
            E::Refused(
                R::InvalidAmount | R::InvalidIdentifier | R::SameAccount | R::InvalidPage,
            ) => Self::Invalid,
            E::Refused(R::IdempotencyConflict) => Self::Conflict,
            E::Refused(R::InsufficientFunds) => Self::InsufficientFunds,
            E::Refused(R::CoinsPendingMaturity {
                transferable,
                eligible_at,
            }) => Self::CoinsPendingMaturity {
                transferable,
                eligible_at,
            },
            E::Refused(R::OutgoingFrozen) => Self::OutgoingFrozen,
            E::Refused(R::SensitiveHold { until }) => Self::SensitiveHold(until),
            E::Storage(_) | E::Refused(R::Disabled | R::TransferStateUnknown) => Self::Unavailable,
            E::Refused(_) => Self::Denied,
        }
    }
}

/// All flags are false by default. Enabling the surface grants no domain permission.
#[derive(Clone, Copy, Debug, Default)]
pub struct Flags {
    pub shop: bool,
    pub purchases: bool,
    pub transfers: bool,
    pub top_ups: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Package {
    pub key: String,
    pub coins: i64,
    pub minor_units: i64,
    pub currency: String,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PurchaseForm {
    #[serde(rename = "_csrf")]
    pub csrf: String,
    pub operation: Uuid,
    pub character: Uuid,
    pub world: Uuid,
    pub revision: String,
    pub offer: String,
    pub price: String,
    pub quantity: u8,
    authorize: Option<String>,
    proof: Option<String>,
}
impl std::fmt::Debug for PurchaseForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PurchaseForm")
            .field("operation", &self.operation)
            .finish_non_exhaustive()
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferForm {
    #[serde(rename = "_csrf")]
    _csrf: String,
    operation: Uuid,
    recipient: Uuid,
    amount: String,
    authorize: Option<String>,
    proof: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TopUpForm {
    #[serde(rename = "_csrf")]
    _csrf: String,
    operation: Uuid,
    package: String,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Paging {
    before: Option<Uuid>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OfferQuery {
    #[serde(default)]
    q: String,
}
impl OfferQuery {
    fn parse(raw: &str) -> Result<Self, Error> {
        if raw.len() > 512 {
            return Err(Error::Invalid);
        }
        let mut query: Self = serde_urlencoded::from_str(raw).map_err(|_| Error::Invalid)?;
        query.q = query.q.trim().to_ascii_lowercase();
        if query.q.len() > 128
            || !query
                .q
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
        {
            return Err(Error::Invalid);
        }
        Ok(query)
    }

    fn matches(&self, offer: &crate::catalog::Offer) -> bool {
        offer.available() && offer.offer_key.contains(&self.q)
    }
}

#[derive(Clone)]
struct Shop {
    pool: PgPool,
    backend: Arc<dyn Backend>,
    flags: Flags,
    coin_maturity: bool,
}

impl Shop {
    fn failure(&self, locale: Locale, error: Error) -> Response {
        funding_failure(locale, error, false, self.flags.shop)
    }
}

#[derive(Clone, Copy)]
struct GiftCodeLink;

/// Explicit backend injection is required for any authorized mutation. The default
/// configured composition offers reads and refuses missing policy/provider adapters.
pub fn router(
    pool: PgPool,
    flags: Flags,
    backend: Arc<dyn Backend>,
    origins: Vec<String>,
) -> Router {
    router_with_maturity(
        pool,
        flags,
        backend,
        origins,
        oteryn_wallet::coin_maturity_enabled(),
    )
}

fn router_with_maturity(
    pool: PgPool,
    flags: Flags,
    backend: Arc<dyn Backend>,
    origins: Vec<String>,
    coin_maturity: bool,
) -> Router {
    let mut sessions = SessionLayer::new(pool.clone());
    sessions.csrf.trusted_origins = origins;
    // Existing scoped payment windows still need proof when both flags are off.
    let mut routes = Router::new().route(
        "/{lang}/shop/authorize-auction/{listing}",
        axum::routing::post(authorize_auction),
    );
    if backend.test_checkout() {
        routes = routes.route(
            "/{lang}/shop/test-checkout/{intent}",
            get(checkout_page).post(checkout_post),
        );
    }
    if flags.shop {
        routes = routes
            .route("/{lang}/shop", get(offers).post(buy))
            .route("/{lang}/shop/coins", get(coins).post(top_up))
            .route("/{lang}/shop/history", get(history))
            .route("/{lang}/shop/history/redemptions", get(history_view::codes))
            .route("/{lang}/shop/transfer", get(transfer_page).post(transfer));
    }
    routes
        .route_layer(middleware::from_fn_with_state(
            sessions,
            oteryn_web::session::middleware,
        ))
        .layer(middleware::from_fn(private))
        .with_state(Shop {
            pool,
            backend,
            flags,
            coin_maturity,
        })
}
pub fn configured_router(pool: PgPool) -> Router {
    configured_router_with_topups(pool, None, crate::purchase::Settings::default())
}

/// The binary supplies the top-up adapter and effective Game exchange settings.
pub fn configured_router_with_topups(
    pool: PgPool,
    topups: Option<Arc<dyn TopUps>>,
    settings: crate::purchase::Settings,
) -> Router {
    configured_router_with_topups_from(pool, topups, settings, |name| std::env::var(name).ok())
}

pub fn configured_router_with_topups_from(
    pool: PgPool,
    topups: Option<Arc<dyn TopUps>>,
    settings: crate::purchase::Settings,
    get: impl Fn(&str) -> Option<String>,
) -> Router {
    let enabled = |name| get(name).as_deref() == Some("true");
    let roster_authority = get("OTERYN_LCFA_SOURCE_AUTHORITY")
        .filter(|authority| enabled("OTERYN_LCFA_ENABLED") && !authority.is_empty());
    let wallet_enabled = enabled("OTERYN_WALLET_ENABLED");
    let flags = Flags {
        shop: enabled("OTERYN_SHOP_ENABLED"),
        // Match wallet credit delivery prerequisites while retaining the adapter for status reads.
        top_ups: topups.is_some()
            && enabled("OTERYN_SHOP_TOP_UPS_ENABLED")
            && enabled("OTERYN_PAYMENTS_ENABLED")
            && wallet_enabled,
        purchases: settings.valid() && roster_authority.is_some(),
        transfers: get("OTERYN_ENV").as_deref() == Some("testing")
            && enabled("OTERYN_SHOP_TEST_PAYMENTS_ENABLED")
            && enabled("OTERYN_SHOP_TRANSFERS_ENABLED")
            && wallet_enabled,
    };
    let origins = get("OTERYN_PUBLIC_ORIGIN").into_iter().collect();
    let purchases = (settings.valid() && roster_authority.is_some()).then(|| {
        Arc::new(
            crate::purchase::database(pool.clone(), settings, enabled("OTERYN_PREMIUM_ENABLED"))
                .with_browser_roster_authority(roster_authority.clone()),
        ) as Arc<dyn Buy>
    });
    let roster_authority = roster_authority.filter(|_| {
        get("PORTAL_LCFA_INTERNAL_IDENTITY").is_some_and(|identity| {
            !identity.trim().is_empty()
                && oteryn_internal_api::guard::Identity::san(&identity).is_ok()
        })
    });
    let routes = router(
        pool.clone(),
        flags,
        backend::configured_with_purchases(pool, topups, roster_authority, purchases),
        origins,
    );
    if enabled("OTERYN_STORE_CODES_ENABLED") {
        routes.layer(Extension(GiftCodeLink))
    } else {
        routes
    }
}
pub(crate) async fn private(request: Request, next: Next) -> Response {
    private_response(next.run(request).await)
}
fn private_response(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, header::HeaderValue::from_static("default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"));
    response
}
#[derive(Clone, Copy)]
pub(super) struct Locale(&'static str);
impl Locale {
    pub(super) fn parse(lang: &str) -> Result<Self, StatusCode> {
        match lang {
            "pl" => Ok(Self("pl")),
            "en" => Ok(Self("en")),
            _ => Err(StatusCode::NOT_FOUND),
        }
    }
    pub(super) fn text(self, key: &str) -> String {
        self.text_args(key, None)
    }
    fn gift_codes(self) -> &'static str {
        if self.0 == "pl" {
            "Zrealizuj kod"
        } else {
            "Redeem a gift code"
        }
    }
    fn coin_count(self, count: i64) -> String {
        let mut args = FluentArgs::new();
        args.set("count", count);
        self.text_args("coin-count", Some(&args))
    }
    fn currency(self, minor_units: i64, currency: &str) -> String {
        // ISO 4217 minor-unit exponents for currencies outside the two-digit default.
        let digits = match currency {
            "BIF" | "CLP" | "DJF" | "GNF" | "ISK" | "JPY" | "KMF" | "KRW" | "PYG" | "RWF"
            | "UGX" | "UYI" | "VND" | "VUV" | "XAF" | "XOF" | "XPF" => 0,
            "BHD" | "IQD" | "JOD" | "KWD" | "LYD" | "OMR" | "TND" => 3,
            "CLF" | "UYW" => 4,
            _ => 2,
        };
        let scale = 10_u64.pow(digits);
        let magnitude = minor_units.unsigned_abs();
        let sign = if minor_units < 0 { "-" } else { "" };
        let mut amount = format!("{sign}{}", magnitude / scale);
        if digits > 0 {
            let separator = if self.0 == "pl" { ',' } else { '.' };
            let fraction = magnitude % scale;
            amount.push_str(&format!(
                "{separator}{fraction:0width$}",
                width = digits as usize
            ));
        }
        if self.0 == "pl" {
            let symbol = if currency == "PLN" { "zł" } else { currency };
            format!("{amount} {symbol}")
        } else {
            format!("{currency} {amount}")
        }
    }
    fn maturity_date(self, date: time::OffsetDateTime) -> String {
        oteryn_wallet::view::utc_date(self.0, date)
    }
    fn credited_transferability(self, date: time::OffsetDateTime) -> String {
        let mut args = FluentArgs::new();
        args.set("date", self.maturity_date(date));
        self.text_args("checkout-credited-transferable", Some(&args))
    }
    fn text_args(self, key: &str, args: Option<&FluentArgs<'_>>) -> String {
        let source = if self.0 == "pl" {
            include_str!("web_pl.ftl")
        } else {
            include_str!("web_en.ftl")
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
            .and_then(|m| m.value())
            .map(|p| bundle.format_pattern(p, args, &mut Vec::new()).into_owned())
            .unwrap_or_default()
    }
}

#[derive(Template)]
#[template(path = "store/codes.html", config = "src/web_askama.toml")]
struct GiftCodePage<'a> {
    lang: &'static str,
    title: &'static str,
    csrf: &'a str,
    operation: Uuid,
    message: String,
    success: bool,
}

/// Render the private form or the outcome selected by the authenticated adapter.
pub fn gift_code_page(
    lang: &str,
    csrf: &str,
    operation: Uuid,
    outcome: Option<StatusCode>,
) -> Response {
    let Ok(locale) = Locale::parse(lang) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let success = outcome == Some(StatusCode::OK);
    let message = match outcome {
        None => String::new(),
        Some(StatusCode::OK) => locale.text("gift-code-redeemed"),
        Some(StatusCode::SERVICE_UNAVAILABLE) => locale.text("unavailable"),
        Some(_) => locale.text("gift-code-refused"),
    };
    let mut response = oteryn_web::render(&GiftCodePage {
        lang: locale.0,
        title: locale.gift_codes(),
        csrf,
        operation,
        message,
        success,
    });
    if response.status().is_success() {
        *response.status_mut() = outcome.unwrap_or(StatusCode::OK);
    }
    private_response(response)
}

async fn account(
    shop: &Shop,
    session: &BrowserSession,
    locale: Locale,
) -> Result<Uuid, Box<Response>> {
    let Some(account) = session.account_id().await else {
        return Err(Box::new(
            Redirect::to(&format!("/{}/login", locale.0)).into_response(),
        ));
    };
    match shop.backend.active(account).await {
        Ok(true) => Ok(account),
        Ok(false) => Err(Box::new(shop.failure(locale, Error::Denied))),
        Err(e) => Err(Box::new(shop.failure(locale, e))),
    }
}
fn failure(locale: Locale, error: Error) -> Response {
    funding_failure(locale, error, false, true)
}
fn funding_failure(
    locale: Locale,
    error: Error,
    coin_maturity: bool,
    shop_navigation: bool,
) -> Response {
    let (status, key) = match error {
        Error::Invalid => (StatusCode::UNPROCESSABLE_ENTITY, "invalid"),
        Error::Denied => (StatusCode::FORBIDDEN, "denied"),
        Error::Conflict => (StatusCode::CONFLICT, "conflict"),
        Error::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        Error::Limited(_) => (StatusCode::TOO_MANY_REQUESTS, "limited"),
        Error::OutgoingFrozen => (StatusCode::FORBIDDEN, "outgoing-frozen"),
        Error::SensitiveHold(_) => (StatusCode::FORBIDDEN, "outgoing-held"),
        Error::InsufficientFunds => (StatusCode::FORBIDDEN, "insufficient-funds"),
        Error::CoinsPendingMaturity { .. } => (StatusCode::FORBIDDEN, "maturity-refusal"),
    };
    let mut page = Page::new(locale, "shop");
    page.shop_navigation = shop_navigation;
    page.message = match error {
        Error::SensitiveHold(until) => {
            let mut args = FluentArgs::new();
            args.set(
                "until",
                if coin_maturity {
                    locale.maturity_date(until)
                } else {
                    until.to_string()
                },
            );
            locale.text_args(key, Some(&args))
        }
        Error::CoinsPendingMaturity {
            transferable,
            eligible_at,
        } => {
            let mut args = FluentArgs::new();
            args.set("transferable", transferable);
            args.set("date", locale.maturity_date(eligible_at));
            locale.text_args(key, Some(&args))
        }
        _ => locale.text(key),
    };
    let mut response = (status, oteryn_web::render(&page)).into_response();
    if let Error::Limited(seconds) = error
        && let Ok(value) = seconds.max(1).to_string().parse()
    {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}
fn uuid7(id: Uuid) -> bool {
    id.get_version_num() == 7 && id.get_variant() == uuid::Variant::RFC4122
}
fn amount(value: &str) -> Result<i64, Error> {
    if value.starts_with('0') || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Invalid);
    }
    value
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or(Error::Invalid)
}

struct OfferView {
    can_purchase: bool,
    offer_key: String,
    unit_price: String,
    max_quantity: u8,
    operation: Uuid,
}
struct WalletView {
    transferable: i64,
    pending: i64,
    reserved: i64,
    pending_by_maturity: Vec<(String, i64)>,
}
struct PackageView {
    key: String,
    heading: String,
    price: String,
    operation: Uuid,
}

#[derive(Template)]
#[template(
    source = r##"<!doctype html>
<html lang="{{ lang }}" data-theme="dark">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{{ title }} · Oteryn</title><link rel="stylesheet" href="/static/css/tokens.css"><link rel="stylesheet" href="/static/css/components.css"></head>
<body class="op-theme op-stack">
<div class="op-card op-stack"><a class="op-skip" href="#main">{{ skip }}</a>{% if shop_navigation %}<nav class="op-tabs" aria-label="{{ shop }}"><a href="/{{ lang }}/shop">{{ shop }}</a><a href="/{{ lang }}/shop/coins">{{ coins }}</a><a href="/{{ lang }}/shop/history">{{ history }}</a>{% if transfers_available %}<a href="/{{ lang }}/shop/transfer">{{ transfer }}</a>{% endif %}</nav>{% endif %}</div>
<main id="main" tabindex="-1" class="op-card op-stack"><h1>{{ title }}</h1>
{% if !message.is_empty() %}<p class="op-alert{% if message_role == "alert" %} op-alert--danger{% endif %}" role="{{ message_role }}"{% if focus_message %} tabindex="-1" autofocus{% endif %}>{{ message }}</p>{% endif %}
{% if let Some(b) = maturity_balance %}<section class="op-panel"><dl>{% if section == "shop" %}<dt>{{ store_spendable }}</dt><dd>{{ b.transferable + b.pending }}</dd>{% endif %}<dt>{{ transferable }}</dt><dd>{{ b.transferable }}</dd><dt>{{ wallet_pending }}</dt><dd>{{ b.pending }}</dd><dt>{{ reserved }}</dt><dd>{{ b.reserved }}</dd>{% if let Some((date, _)) = b.pending_by_maturity.first() %}<dt>{{ next_maturity }}</dt><dd>{{ date }}</dd>{% endif %}</dl>{% if !b.pending_by_maturity.is_empty() %}<dl>{% for (date, amount) in b.pending_by_maturity %}<dt>{{ date }}</dt><dd>{{ amount }}</dd>{% endfor %}</dl>{% endif %}</section>{% else if let Some(b) = balance %}<section class="op-panel"><dl><dt>{{ available }}</dt><dd>{{ b.available }}</dd><dt>{{ reserved }}</dt><dd>{{ b.reserved }}</dd></dl></section>{% endif %}
{% if section == "checkout" %}
<p class="op-alert">{{ test_banner }}</p>
{% if let Some(c) = checkout %}<dl><dt>{{ package_label }}</dt><dd>{{ c.package.key }}</dd><dt>{{ coins_label }}</dt><dd>{{ c.package.coins }}</dd><dt>{{ payment_amount }}</dt><dd>{{ checkout_price }}</dd></dl>{% if !checkout_quote.is_empty() %}<p>{{ checkout_quote }}</p>{% endif %}
{% if enabled %}<form method="post" class="op-stack" action="/{{ lang }}/shop/test-checkout/{{ operation }}"><input type="hidden" name="_csrf" value="{{ csrf }}"><button class="op-button" name="action" value="pay">{{ test_pay }}</button><button class="op-button" name="action" value="reject">{{ test_reject }}</button><button class="op-button" name="action" value="cancel">{{ test_cancel }}</button></form>{% endif %}{% endif %}
{% if let Some(id) = retry_checkout %}<form method="post" action="/{{ lang }}/shop/test-checkout/{{ id }}"><input type="hidden" name="_csrf" value="{{ csrf }}"><button class="op-button" name="action" value="pay">{{ test_retry_delivery }}</button></form>{% endif %}
{% if shop_navigation %}<a href="/{{ lang }}/shop/coins">{{ coins }}</a>{% endif %}
{% else if section == "shop" %}
{% if let Some(filter) = offer_filter %}
<form class="op-stack" method="get" action="/{{ lang }}/shop" role="search" aria-label="{{ offer_filter_label }}">
<div class="op-field">
<label for="offer-filter">{{ offer_filter_label }}</label>
<input id="offer-filter" class="op-input" type="search" name="q" maxlength="128" value="{{ filter }}" aria-describedby="offer-filter-hint">
<p class="op-hint" id="offer-filter-hint">{{ offer_filter_hint }}</p>
</div>
<button class="op-button" type="submit">{{ apply_filter }}</button>
</form>
{% endif %}
{% if let Some(label) = gift_codes %}<a href="/{{ lang }}/shop/codes">{{ label }}</a>{% endif %}
{% for offer in offers %}<article class="op-card op-stack"><h2>{{ offer.offer_key }}</h2><p>{{ price }}: {{ offer.unit_price }}</p>
{% if offer.can_purchase %}<form method="post" class="op-stack" action="/{{ lang }}/shop"><input type="hidden" name="_csrf" value="{{ csrf }}"><input type="hidden" name="operation" value="{{ offer.operation }}"><input type="hidden" name="revision" value="{{ revision }}"><input type="hidden" name="offer" value="{{ offer.offer_key }}"><input type="hidden" name="price" value="{{ offer.unit_price }}"><label class="op-field">{{ quantity }}<input class="op-input" type="number" name="quantity" min="1" max="{{ offer.max_quantity }}" value="1" required></label><label class="op-field">{{ character }}<input class="op-input" name="character" required maxlength="36"></label><label class="op-field">{{ world }}<input class="op-input" name="world" required maxlength="36"></label><p>{{ confirm }}</p><button class="op-button"{% if authorize_purchase %} name="authorize" value="yes"{% endif %}>{{ submit }}</button></form>{% else %}<p>{{ unavailable }}</p>{% endif %}</article>{% endfor %}
{% else if section == "transfer" %}
<label class="op-field">{{ own_transfer_label }}<input class="op-input" value="{{ own_transfer_id }}" readonly aria-describedby="transfer-id-hint"></label><p id="transfer-id-hint">{{ transfer_hint }}</p>
{% if enabled %}<form method="post" class="op-stack" action="/{{ lang }}/shop/transfer"><input type="hidden" name="_csrf" value="{{ csrf }}"><input type="hidden" name="operation" value="{{ operation }}"><label class="op-field">{{ recipient }}<input class="op-input" name="recipient" minlength="36" maxlength="36" pattern="[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}" required></label><label class="op-field">{{ amount }}<input class="op-input" name="amount" inputmode="numeric" pattern="[1-9][0-9]*" required></label><p>{{ confirm }}</p><button class="op-button"{% if authorize_transfer %} name="authorize" value="yes"{% endif %}>{{ submit }}</button></form>{% else %}<p>{{ unavailable }}</p>{% endif %}
{% else if section == "coins" %}
{% if let Some(id) = retry_checkout %}<form method="post" action="/{{ lang }}/shop/test-checkout/{{ id }}"><input type="hidden" name="_csrf" value="{{ csrf }}"><button class="op-button" name="action" value="pay">{{ test_retry_delivery }}</button></form>{% endif %}
{% if !checkout_quote.is_empty() %}<p>{{ checkout_quote }}</p>{% endif %}{% if enabled %}{% for package in packages %}<form method="post" class="op-card op-stack" action="/{{ lang }}/shop/coins"><input type="hidden" name="_csrf" value="{{ csrf }}"><input type="hidden" name="operation" value="{{ package.operation }}"><input type="hidden" name="package" value="{{ package.key }}"><h2>{{ package.heading }}</h2><p>{{ package.price }}</p><p>{{ top_up_hint }}</p><button class="op-button">{{ buy }}</button></form>{% else %}<p>{{ unavailable }}</p>{% endfor %}{% else %}<p>{{ unavailable }}</p>{% endif %}
{% else if section == "history" %}
{% include "store/history.html" %}
{% endif %}
</main></body></html>
"##,
    ext = "html",
    config = "src/web_askama.toml"
)]
struct Page {
    shop_navigation: bool,
    transfers_available: bool,
    checkout: Option<Checkout>,
    test_banner: String,
    test_pay: String,
    test_retry_delivery: String,
    retry_checkout: Option<Uuid>,
    test_reject: String,
    test_cancel: String,
    package_label: String,
    lang: &'static str,
    title: String,
    shop: String,
    coins: String,
    history: String,
    transfer: String,
    skip: String,
    available: String,
    reserved: String,
    price: String,
    quantity: String,
    character: String,
    world: String,
    recipient: String,
    amount: String,
    submit: String,
    unavailable: String,
    empty: String,
    next: String,
    date: String,
    delta: String,
    operation_label: String,
    confirm: String,
    coins_label: String,
    payment_amount: String,
    checkout_price: String,
    checkout_quote: String,
    own_transfer_label: String,
    own_transfer_id: String,
    authorize_transfer: bool,
    authorize_purchase: bool,
    transfer_hint: String,
    top_up_hint: String,
    buy: String,
    message: String,
    message_role: &'static str,
    focus_message: bool,
    gift_codes: Option<&'static str>,
    offer_filter: Option<String>,
    offer_filter_label: String,
    offer_filter_hint: String,
    apply_filter: String,
    section: &'static str,
    balance: Option<oteryn_wallet::Balance>,
    maturity_balance: Option<WalletView>,
    store_spendable: String,
    transferable: String,
    wallet_pending: String,
    next_maturity: String,
    offers: Vec<OfferView>,
    revision: String,
    entries: Vec<history_view::Entry>,
    delivery_reference: String,
    game_gold: String,
    packages: Vec<PackageView>,
    before: Option<Uuid>,
    csrf: String,
    operation: Uuid,
    enabled: bool,
}
impl Page {
    fn new(l: Locale, section: &'static str) -> Self {
        Self {
            shop_navigation: true,
            transfers_available: false,
            checkout: None,
            test_banner: l.text("test-banner"),
            test_pay: l.text("test-pay"),
            test_retry_delivery: l.text("test-retry-delivery"),
            retry_checkout: None,
            test_reject: l.text("test-reject"),
            test_cancel: l.text("test-cancel"),
            package_label: l.text("package"),
            lang: l.0,
            title: l.text(section),
            shop: l.text("shop"),
            coins: l.text("coins"),
            history: l.text("history"),
            transfer: l.text("transfer"),
            skip: l.text("skip"),
            available: l.text("available"),
            reserved: l.text("reserved"),
            price: l.text("price"),
            quantity: l.text("quantity"),
            character: l.text("character"),
            world: l.text("world"),
            recipient: l.text("recipient"),
            amount: l.text("amount"),
            submit: l.text("submit"),
            unavailable: l.text("unavailable"),
            empty: l.text("empty"),
            next: l.text("next"),
            date: l.text("date"),
            delta: l.text("delta"),
            operation_label: l.text("operation"),
            confirm: l.text("confirm"),
            coins_label: l.text("coins-label"),
            payment_amount: l.text("payment-amount"),
            checkout_price: String::new(),
            checkout_quote: String::new(),
            own_transfer_label: l.text("own-transfer-label"),
            own_transfer_id: String::new(),
            authorize_transfer: false,
            authorize_purchase: op_auth::enabled(),
            transfer_hint: l.text("transfer-hint"),
            top_up_hint: l.text("top-up-hint"),
            buy: l.text("buy"),
            message: String::new(),
            message_role: "status",
            focus_message: false,
            gift_codes: None,
            offer_filter: None,
            offer_filter_label: l.text("offer-filter"),
            offer_filter_hint: l.text("offer-filter-hint"),
            apply_filter: l.text("apply-filter"),
            section,
            balance: None,
            maturity_balance: None,
            store_spendable: l.text("wallet-store-spendable"),
            transferable: l.text("wallet-transferable"),
            wallet_pending: l.text("wallet-pending"),
            next_maturity: l.text("wallet-next-maturity"),
            offers: Vec::new(),
            revision: String::new(),
            entries: Vec::new(),
            delivery_reference: l.text("delivery-reference"),
            game_gold: l.text("game-gold"),
            packages: Vec::new(),
            before: None,
            csrf: String::new(),
            operation: Uuid::now_v7(),
            enabled: false,
        }
    }
}
async fn page(
    shop: &Shop,
    session: &BrowserSession,
    lang: &str,
    section: &'static str,
) -> Result<(Uuid, Locale, Page), Box<Response>> {
    let locale = Locale::parse(lang).map_err(|status| Box::new(status.into_response()))?;
    let account = account(shop, session, locale).await?;
    let mut page = Page::new(locale, section);
    page.transfers_available = shop.flags.transfers;
    let snapshot = shop
        .backend
        .maturity_balance(account)
        .await
        .map_err(|e| Box::new(failure(locale, e)))?;
    if shop.coin_maturity || snapshot.pending > 0 {
        page.maturity_balance = Some(WalletView {
            transferable: snapshot.transferable,
            pending: snapshot.pending,
            reserved: snapshot.reserved,
            pending_by_maturity: snapshot
                .pending_by_maturity
                .into_iter()
                .map(|(date, amount)| (locale.maturity_date(date), amount))
                .collect(),
        });
    } else {
        page.balance = Some(oteryn_wallet::Balance {
            available: snapshot.transferable,
            reserved: snapshot.reserved,
        });
    }
    page.csrf = session
        .csrf_token()
        .await
        .map_err(|_| Box::new(failure(locale, Error::Unavailable)))?;
    Ok((account, locale, page))
}
async fn offers(
    State(s): State<Shop>,
    Extension(session): Extension<BrowserSession>,
    gift_codes: Option<Extension<GiftCodeLink>>,
    Path(lang): Path<String>,
    RawQuery(raw): RawQuery,
) -> Response {
    let (account, l, mut p) = match page(&s, &session, &lang, "shop").await {
        Ok(p) => p,
        Err(r) => return *r,
    };
    p.gift_codes = gift_codes.map(|_| l.gift_codes());
    p.focus_message = raw.is_some();
    let query = match OfferQuery::parse(raw.as_deref().unwrap_or_default()) {
        Ok(query) => query,
        Err(_) => {
            p.offer_filter = Some(String::new());
            p.message = l.text("invalid");
            p.message_role = "alert";
            return (StatusCode::UNPROCESSABLE_ENTITY, oteryn_web::render(&p)).into_response();
        }
    };
    match s.backend.catalog().await {
        Ok(Some(c)) => {
            p.revision = c.revision().into();
            let can_purchase = s.flags.purchases
                && c.offers()
                    .iter()
                    .any(|offer| query.matches(offer) && s.backend.can_purchase_offer(offer))
                && s.backend
                    .has_purchase_target(account)
                    .await
                    .unwrap_or(false);
            p.offers = c
                .offers()
                .iter()
                .filter(|offer| query.matches(offer))
                .map(|o| OfferView {
                    can_purchase: can_purchase && s.backend.can_purchase_offer(o),
                    offer_key: o.offer_key.clone(),
                    unit_price: o.unit_price.clone(),
                    max_quantity: o.max_quantity,
                    operation: Uuid::now_v7(),
                })
                .collect();
            if p.focus_message {
                let mut args = FluentArgs::new();
                args.set("count", p.offers.len() as i64);
                p.message = l.text_args("offer-results", Some(&args));
            } else if p.offers.is_empty() {
                p.message = l.text("empty");
            }
        }
        Ok(None) => p.message = l.text("unavailable"),
        Err(e) => return failure(l, e),
    }
    p.offer_filter = Some(query.q);
    oteryn_web::render(&p)
}
async fn coins(
    State(s): State<Shop>,
    Extension(session): Extension<BrowserSession>,
    Path(lang): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    let (account, locale, mut p) = match page(&s, &session, &lang, "coins").await {
        Ok(p) => p,
        Err(r) => return *r,
    };
    if s.backend.checkout_status_available() {
        let status = match serde_urlencoded::from_str::<CheckoutStatus>(
            query.as_deref().unwrap_or_default(),
        ) {
            Ok(status) => status,
            Err(_) => return failure(locale, Error::Invalid),
        };
        if let Some(id) = status.checkout {
            match s.backend.checkout(account, id, None).await {
                Ok(Some(checkout)) => {
                    p.message = locale.text(checkout.status_key(s.flags.top_ups));
                    p.retry_checkout = (s.flags.top_ups && checkout.retry_delivery).then_some(id);
                    if s.coin_maturity && checkout.status == "checkout-credited" {
                        // The legacy sandbox checkout credits eligible coins at posting.
                        // Read the committed posting time only for this authenticated payer.
                        let posted = sqlx::query_scalar(
                            "SELECT created_at FROM wallet_operations
                             WHERE id=$1 AND account_id=$2 AND kind='top_up'",
                        )
                        .bind(id)
                        .bind(account)
                        .fetch_optional(&s.pool)
                        .await;
                        match posted {
                            Ok(Some(date)) => {
                                p.checkout_quote = locale.credited_transferability(date);
                            }
                            Ok(None) => {}
                            Err(_) => return failure(locale, Error::Unavailable),
                        }
                    }
                }
                Ok(None) => return StatusCode::NOT_FOUND.into_response(),
                Err(e) => return failure(locale, e),
            }
        }
    }
    p.packages = s
        .backend
        .packages()
        .into_iter()
        .filter(|p| {
            (1..=oteryn_wallet::MAX_BALANCE).contains(&p.coins)
                && p.minor_units > 0
                && p.currency.len() == 3
                && p.currency.bytes().all(|b| b.is_ascii_uppercase())
                && !p.key.is_empty()
        })
        .map(|p| PackageView {
            key: p.key,
            heading: locale.coin_count(p.coins),
            price: locale.currency(p.minor_units, &p.currency),
            operation: Uuid::now_v7(),
        })
        .collect();
    p.enabled = s.flags.top_ups;
    oteryn_web::render(&p)
}
async fn transfer_page(
    State(s): State<Shop>,
    Extension(session): Extension<BrowserSession>,
    Path(lang): Path<String>,
) -> Response {
    let (account, _, mut p) = match page(&s, &session, &lang, "transfer").await {
        Ok(p) => p,
        Err(r) => return *r,
    };
    p.own_transfer_id = account.to_string();
    p.enabled = s.flags.transfers;
    p.authorize_transfer = op_auth::enabled();
    oteryn_web::render(&p)
}
const HISTORY_PAGE_SIZE: usize = 25;

async fn history(
    State(s): State<Shop>,
    Extension(session): Extension<BrowserSession>,
    Path(lang): Path<String>,
    query: Result<Query<Paging>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let (a, l, mut p) = match page(&s, &session, &lang, "history").await {
        Ok(p) => p,
        Err(r) => return *r,
    };
    let invalid_cursor = || {
        let mut response = failure(l, Error::Invalid);
        *response.status_mut() = StatusCode::BAD_REQUEST;
        response
    };
    let Ok(Query(query)) = query else {
        return invalid_cursor();
    };
    if query.before.is_some_and(|id| !uuid7(id)) {
        return invalid_cursor();
    }
    let mut entries = match s.backend.history(a, query.before).await {
        Ok(e) => e,
        Err(e) => return failure(l, e),
    };
    if entries.len() > HISTORY_PAGE_SIZE {
        entries.truncate(HISTORY_PAGE_SIZE);
        p.before = entries.last().map(|e| e.id);
    }
    p.entries = match history_view::entries(&s.pool, l, a, entries).await {
        Ok(entries) => entries,
        Err(_) => return failure(l, Error::Unavailable),
    };
    oteryn_web::render(&p)
}
async fn mutation(
    s: &Shop,
    session: &BrowserSession,
    lang: &str,
    enabled: bool,
) -> Result<(Uuid, Locale), Box<Response>> {
    let l = Locale::parse(lang).map_err(|status| Box::new(status.into_response()))?;
    if !enabled {
        return Err(Box::new(s.failure(l, Error::Unavailable)));
    }
    let a = account(s, session, l).await?;
    limit_mutation(s, a)
        .await
        .map_err(|error| Box::new(s.failure(l, error)))?;
    Ok((a, l))
}
async fn limit_mutation(s: &Shop, actor: Uuid) -> Result<(), Error> {
    // Shared PostgreSQL limiter, keyed by the authenticated account, independent of rollback.
    let attempts: i32 = sqlx::query_scalar("INSERT INTO store_wire_limits(scope,subject,attempts) VALUES('purchase',$1,1) ON CONFLICT(scope,subject) DO UPDATE SET window_start=CASE WHEN store_wire_limits.window_start<=clock_timestamp()-interval '60 seconds' THEN clock_timestamp() ELSE store_wire_limits.window_start END, attempts=CASE WHEN store_wire_limits.window_start<=clock_timestamp()-interval '60 seconds' THEN 1 ELSE LEAST(store_wire_limits.attempts+1,11) END, updated_at=clock_timestamp() RETURNING attempts")
        .bind(format!("web:{actor}")).fetch_one(&s.pool).await.map_err(|_| Error::Unavailable)?;
    if attempts > 10 {
        return Err(Error::Limited(60));
    }
    Ok(())
}
async fn parse<T: serde::de::DeserializeOwned>(request: Request) -> Result<T, Error> {
    if request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|v| v.split(';').next() != Some("application/x-www-form-urlencoded"))
    {
        return Err(Error::Invalid);
    }
    let body = axum::body::to_bytes(request.into_body(), 8192)
        .await
        .map_err(|_| Error::Invalid)?;
    serde_urlencoded::from_bytes(&body).map_err(|_| Error::Invalid)
}
async fn transfer(
    State(s): State<Shop>,
    Extension(session): Extension<BrowserSession>,
    Path(lang): Path<String>,
    request: Request,
) -> Response {
    let (a, l) = match mutation(&s, &session, &lang, s.flags.transfers).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let form: TransferForm = match parse(request).await {
        Ok(v) => v,
        Err(e) => return failure(l, e),
    };
    let amount = match amount(&form.amount) {
        Ok(n) => n,
        Err(e) => return failure(l, e),
    };
    if !uuid7(form.operation) || !uuid7(form.recipient) || form.recipient == a {
        return failure(l, Error::Invalid);
    }
    let result = if op_auth::enabled() {
        let Some(hash) = session.identity_hash().await else {
            return failure(l, Error::Denied);
        };
        let binding = Binding {
            operation: form.operation,
            effect: Effect::BrowserTransfer,
            sender: a,
            recipient: form.recipient,
            amount,
            context: "",
        };
        if form.authorize.as_deref() == Some("yes") || form.proof.is_some() {
            let challenge =
                match confirm_operation(&s.pool, &session, &binding, &hash, form.proof.as_deref())
                    .await
                {
                    Ok(challenge) => challenge,
                    Err(error) => return funding_failure(l, error, s.coin_maturity, s.flags.shop),
                };
            if challenge != Challenge::Ready {
                return operation_confirmation(
                    l,
                    &form._csrf,
                    &format!("/{}/shop/transfer", l.0),
                    &[
                        ("operation", form.operation.to_string()),
                        ("recipient", form.recipient.to_string()),
                        ("amount", form.amount),
                    ],
                    &binding,
                    challenge,
                    form.proof.is_some(),
                );
            }
        }
        s.backend
            .transfer_with_proof(&binding, &hash, &session)
            .await
    } else {
        s.backend
            .transfer_for_session(a, form.operation, form.recipient, amount, &session)
            .await
    };
    match result {
        Ok(_) => Redirect::to(&format!("/{}/shop/history", l.0)).into_response(),
        Err(Error::InsufficientFunds) if !s.coin_maturity => failure(l, Error::Denied),
        Err(e) => funding_failure(l, e, s.coin_maturity, s.flags.shop),
    }
}
async fn confirm_operation(
    pool: &PgPool,
    session: &BrowserSession,
    binding: &Binding<'_>,
    hash: &[u8],
    code: Option<&str>,
) -> Result<Challenge, Error> {
    let mut tx = pool.begin().await.map_err(|_| Error::Unavailable)?;
    oteryn_db::mutation_budget(&mut tx)
        .await
        .map_err(|_| Error::Unavailable)?;
    let mut challenge = op_auth::prepare_in(&mut tx, binding, hash).await?;
    if let Some(code) = code.filter(|_| challenge != Challenge::Ready) {
        let email = (challenge == Challenge::Email)
            .then(|| Uuid::parse_str(code).ok())
            .flatten();
        let totp = if challenge == Challenge::Totp {
            oteryn_identity::mfa::Mfa::configured(pool.clone())
                .map_err(|_| Error::Unavailable)?
                .verify_totp_in_connection(&mut tx, binding.sender, code)
                .await
                .map_err(|_| Error::Unavailable)?
        } else {
            false
        };
        if op_auth::approve_in(&mut tx, binding, hash, email, totp).await? {
            challenge = Challenge::Ready;
        }
    }
    if !session
        .live_in(&mut tx)
        .await
        .map_err(|_| Error::Unavailable)?
    {
        tx.rollback().await.map_err(|_| Error::Unavailable)?;
        return Err(Error::Denied);
    }
    tx.commit().await.map_err(|_| Error::Unavailable)?;
    Ok(challenge)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuctionAuthorizationForm {
    #[serde(rename = "_csrf")]
    csrf: String,
    request_id: Uuid,
    action: String,
    maximum: Option<i64>,
    buyer_character_id: Option<Uuid>,
    proof: Option<String>,
}

async fn authorize_auction(
    State(shop): State<Shop>,
    Extension(session): Extension<BrowserSession>,
    Path((lang, listing)): Path<(String, Uuid)>,
    request: Request,
) -> Response {
    let scoped_enabled = op_auth::enabled();
    let locale = match Locale::parse(&lang) {
        Ok(locale) => locale,
        Err(status) => return status.into_response(),
    };
    let actor = match account(&shop, &session, locale).await {
        Ok(actor) => actor,
        Err(response) => return *response,
    };
    if scoped_enabled && let Err(error) = limit_mutation(&shop, actor).await {
        return failure(locale, error);
    }
    let form = match parse::<AuctionAuthorizationForm>(request).await {
        Ok(form) if uuid7(listing) && uuid7(form.request_id) => form,
        _ if !scoped_enabled => return StatusCode::NOT_FOUND.into_response(),
        _ => return failure(locale, Error::Invalid),
    };
    let Some(hash) = session.identity_hash().await else {
        return failure(locale, Error::Denied);
    };
    let mut fields = vec![
        ("request_id", form.request_id.to_string()),
        ("action", form.action.clone()),
    ];
    let (effect, seller, amount, context, destination) =
        match (form.action.as_str(), form.maximum, form.buyer_character_id) {
            ("pay", None, None) => {
                // Match Bazaar's durable scope: the window opening marker or
                // the latest winning bid's stored authorization.
                let payment: Result<Option<(Uuid, Uuid, i64, i64)>, _> = sqlx::query_as(
                    "SELECT l.owner,p.reservation,p.price,p.price-least(p.price,p.original_reserve)
                 FROM bazaar_auction_payment_windows p JOIN bazaar_listings l ON l.id=p.listing_id
                 WHERE p.listing_id=$1 AND p.buyer=$2 AND l.state='active'
                   AND p.deadline>clock_timestamp() AND l.leader=p.buyer AND l.tibia_funding
                   AND p.price=l.price AND p.reservation=l.reservation
                   AND p.original_reserve<p.price AND p.price<=$4
                   AND ($3 OR EXISTS (
                       SELECT FROM audit_log a WHERE a.request_id=p.forfeit_key
                         AND a.action='bazaar.payment_window_scoped'
                         AND a.target=p.listing_id::text AND a.actor=p.buyer
                   ) OR (
                       SELECT r.funding_authorization IS NOT NULL FROM bazaar_bids b
                       LEFT JOIN bazaar_authority_bid_requests r ON r.listing_id=b.listing_id
                         AND r.request_id::text=b.idempotency_key AND r.buyer=b.account
                       WHERE b.listing_id=p.listing_id AND b.account=p.buyer
                       ORDER BY b.id DESC LIMIT 1
                   ))",
                )
                .bind(listing)
                .bind(actor)
                .bind(scoped_enabled)
                .bind(oteryn_wallet::MAX_BALANCE)
                .fetch_optional(&shop.pool)
                .await;
                let Ok(Some((seller, reservation, price, amount))) = payment else {
                    return failure(locale, Error::Denied);
                };
                (
                    Effect::BazaarPayment,
                    seller,
                    amount,
                    format!("{listing}:{reservation}:{price}"),
                    "control",
                )
            }
            ("bid", Some(maximum), Some(character)) if maximum > 0 && uuid7(character) => {
                if !scoped_enabled {
                    return failure(locale, Error::Unavailable);
                }
                let seller: Result<Option<Uuid>, _> = sqlx::query_scalar(
                    "SELECT owner FROM bazaar_listings WHERE id=$1 AND currency='coins'
                 AND state='active' AND owner<>$2 AND ends_at>clock_timestamp()",
                )
                .bind(listing)
                .bind(actor)
                .fetch_optional(&shop.pool)
                .await;
                let Ok(Some(seller)) = seller else {
                    return failure(locale, Error::Denied);
                };
                fields.extend([
                    ("buyer_character_id", character.to_string()),
                    ("maximum", maximum.to_string()),
                ]);
                (
                    Effect::BazaarBid,
                    seller,
                    maximum,
                    format!("{listing}:{character}"),
                    "bids",
                )
            }
            _ => return failure(locale, Error::Invalid),
        };
    // A rollback keeps only existing scoped payment windows available.
    if !scoped_enabled && let Err(error) = limit_mutation(&shop, actor).await {
        return failure(locale, error);
    }
    let binding = Binding {
        operation: form.request_id,
        effect,
        sender: actor,
        recipient: seller,
        amount,
        context: &context,
    };
    let challenge =
        match confirm_operation(&shop.pool, &session, &binding, &hash, form.proof.as_deref()).await
        {
            Ok(challenge) => challenge,
            Err(error) => return failure(locale, error),
        };
    let next = if challenge == Challenge::Ready {
        if destination == "bids" {
            fields.retain(|(name, _)| *name != "action");
        }
        format!("/{}/account/bazaar/{listing}/{destination}", locale.0)
    } else {
        format!("/{}/shop/authorize-auction/{listing}", locale.0)
    };
    operation_confirmation(
        locale,
        &form.csrf,
        &next,
        &fields,
        &binding,
        challenge,
        form.proof.is_some(),
    )
}

#[derive(Template)]
#[template(path = "store/op_confirmation.html", config = "src/web_askama.toml")]
struct OperationConfirmation<'a> {
    lang: &'static str,
    title: String,
    detail: String,
    instruction: String,
    invalid: String,
    submit: String,
    csrf: &'a str,
    action: &'a str,
    fields: &'a [(&'a str, String)],
    challenge: Challenge,
}

fn operation_confirmation(
    locale: Locale,
    csrf: &str,
    action: &str,
    fields: &[(&str, String)],
    binding: &Binding<'_>,
    challenge: Challenge,
    invalid: bool,
) -> Response {
    let mut args = FluentArgs::new();
    args.set("amount", binding.amount.to_string());
    args.set("recipient", binding.recipient.to_string());
    oteryn_web::render(&OperationConfirmation {
        lang: locale.0,
        title: locale.text("op-confirm-title"),
        detail: locale.text_args("op-confirm-detail", Some(&args)),
        instruction: locale.text(if challenge == Challenge::Email {
            "op-email-code"
        } else {
            "op-totp-code"
        }),
        invalid: if invalid && challenge != Challenge::Ready {
            locale.text("op-invalid-code")
        } else {
            String::new()
        },
        submit: locale.text("op-confirm-submit"),
        csrf,
        action,
        fields,
        challenge,
    })
}

async fn top_up(
    State(s): State<Shop>,
    Extension(session): Extension<BrowserSession>,
    Path(lang): Path<String>,
    request: Request,
) -> Response {
    let (a, l) = match mutation(&s, &session, &lang, s.flags.top_ups).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let form: TopUpForm = match parse(request).await {
        Ok(v) => v,
        Err(e) => return failure(l, e),
    };
    if !uuid7(form.operation) {
        return failure(l, Error::Invalid);
    }
    match s
        .backend
        .top_up(a, form.operation, form.package, &session)
        .await
    {
        Ok(id) => {
            if s.backend.test_checkout() {
                return Redirect::to(&format!("/{}/shop/test-checkout/{id}", l.0)).into_response();
            }
            let mut p = Page::new(l, "coins");
            p.message = format!("{} {id}", l.text("pending"));
            oteryn_web::render(&p)
        }
        Err(e) => failure(l, e),
    }
}
async fn buy(
    State(s): State<Shop>,
    Extension(session): Extension<BrowserSession>,
    Path(lang): Path<String>,
    request: Request,
) -> Response {
    let (a, l) = match mutation(&s, &session, &lang, s.flags.purchases).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let form: PurchaseForm = match parse(request).await {
        Ok(v) => v,
        Err(e) => return failure(l, e),
    };
    if !uuid7(form.operation)
        || !uuid7(form.character)
        || !uuid7(form.world)
        || !(1..=100).contains(&form.quantity)
        || amount(&form.price).is_err()
    {
        return failure(l, Error::Invalid);
    }
    let checkout_session = if op_auth::enabled() {
        let Some(hash) = session.identity_hash().await else {
            return failure(l, Error::Denied);
        };
        Some(hash)
    } else {
        None
    };
    if let Some(hash) = &checkout_session
        && (form.authorize.as_deref() == Some("yes") || form.proof.is_some())
    {
        let committed: Result<bool, _> = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM store_purchase_requests
                            WHERE purchase_request_id=$1 AND account_id=$2)",
        )
        .bind(form.operation)
        .bind(a)
        .fetch_one(&s.pool)
        .await;
        let required = match committed {
            // The repository compares the exact bytes before returning the stored answer.
            Ok(true) => None,
            Ok(false) => match s.backend.grant_authorization(&s.pool, a, &form).await {
                Ok(required) => required,
                Err(error) => return failure(l, error),
            },
            Err(_) => return failure(l, Error::Unavailable),
        };
        if let Some((amount, context)) = required {
            let binding = Binding {
                operation: form.operation,
                effect: Effect::StoreGrant,
                sender: a,
                recipient: a,
                amount,
                context: &context,
            };
            let challenge =
                match confirm_operation(&s.pool, &session, &binding, hash, form.proof.as_deref())
                    .await
                {
                    Ok(challenge) => challenge,
                    Err(error) => return failure(l, error),
                };
            if challenge != Challenge::Ready {
                let fields = [
                    ("operation", form.operation.to_string()),
                    ("character", form.character.to_string()),
                    ("world", form.world.to_string()),
                    ("revision", form.revision),
                    ("offer", form.offer),
                    ("price", form.price),
                    ("quantity", form.quantity.to_string()),
                ];
                return operation_confirmation(
                    l,
                    &form.csrf,
                    &format!("/{}/shop", l.0),
                    &fields,
                    &binding,
                    challenge,
                    form.proof.is_some(),
                );
            }
        }
    }
    match s.backend.purchase(a, form, &session).await {
        Ok(()) => Redirect::to(&format!("/{}/shop/history", l.0)).into_response(),
        Err(e) => funding_failure(l, e, s.coin_maturity, s.flags.shop),
    }
}

#[cfg(test)]
#[path = "web_tests.rs"]
mod tests;
#[cfg(test)]
pub(crate) use tests::Target as TestTarget;

#[path = "web_checkout.rs"]
mod checkout;
pub use checkout::{Checkout, CheckoutTransferability};

use checkout::{CheckoutStatus, checkout_page, checkout_post};

#[cfg(test)]
mod maturity_browser_tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn flag_off_store_page_bytes() -> Result<(), askama::Error> {
        for (lang, legacy_sha256) in [
            (
                "en",
                "0b28db2d20b315fe6b11b7548f36e919ebc8825617db674dd6368d1014e864a7",
            ),
            (
                "pl",
                "432f91b7dfb89342b11f5ea67f4aed8bcea182c69ec433b58fa09c3dbae9b6ac",
            ),
        ] {
            let mut page = Page::new(Locale(lang), "shop");
            page.transfers_available = true;
            page.balance = Some(oteryn_wallet::Balance {
                available: 175,
                reserved: 20,
            });
            assert_eq!(
                hex::encode(Sha256::digest(page.render()?.as_bytes())),
                legacy_sha256
            );
        }
        Ok(())
    }

    #[test]
    fn credited_sandbox_top_up_displays_utc_posting_time() -> Result<(), askama::Error> {
        let posting = time::macros::datetime!(2090-01-01 11:15 +01:00);
        for (lang, expected) in [
            ("en", "Transferable since Jan 1, 2090, 10:15:00 UTC"),
            ("pl", "Można przekazać od 01.01.2090, 10:15:00 UTC"),
        ] {
            let locale = Locale(lang);
            let mut page = Page::new(locale, "coins");
            page.checkout_quote = locale.credited_transferability(posting);
            let html = page.render()?.replace(['\u{2068}', '\u{2069}'], "");
            assert!(html.contains(expected), "missing {expected}");
        }
        Ok(())
    }

    #[test]
    fn maturity_store_balance_displays_spendable_and_split_in_both_locales()
    -> Result<(), askama::Error> {
        for (lang, spendable, transferable, pending, reserved, next, near, far) in [
            (
                "en",
                "Spendable in the Store",
                "Transferable",
                "Pending",
                "Reserved coins",
                "Next maturity",
                "Jan 1, 2090, 10:15:00 UTC",
                "Jan 2, 2090, 12:30:00 UTC",
            ),
            (
                "pl",
                "Dostępne do wydania w sklepie",
                "Do przekazania",
                "Oczekujące",
                "Zarezerwowane coiny",
                "Najbliższe odblokowanie",
                "01.01.2090, 10:15:00 UTC",
                "02.01.2090, 12:30:00 UTC",
            ),
        ] {
            let mut page = Page::new(Locale(lang), "shop");
            page.maturity_balance = Some(WalletView {
                transferable: 50,
                pending: 125,
                reserved: 20,
                pending_by_maturity: vec![(near.into(), 65), (far.into(), 60)],
            });
            let html = page.render()?;
            for fragment in [
                format!("{spendable}</dt><dd>175"),
                format!("{transferable}</dt><dd>50"),
                format!("{pending}</dt><dd>125"),
                format!("{reserved}</dt><dd>20"),
                format!("{next}</dt><dd>{near}"),
                format!("{near}</dt><dd>65"),
                format!("{far}</dt><dd>60"),
            ] {
                assert!(html.contains(&fragment), "missing {fragment}");
            }
        }
        Ok(())
    }
}
