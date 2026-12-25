//! SSR public and account surfaces; identity and projection adapters are injected.
use super::*;
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware,
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_characters::profile::authority::Authority as CharacterAuthority;
use oteryn_web::{
    ratelimit::{Keys, NamedPolicy, RateLimiter, client_source},
    session::{BrowserSession, SessionLayer},
};
use std::{net::SocketAddr, sync::Arc};

// Each UTF-8 byte can expand to three form bytes. Reserve 256 bytes for
// field names, the CSRF token, the report ID, and the category.
const REPORT_FORM_BODY_LIMIT: usize = MAX_REPORT_DETAIL_CHARS * 4 * 3 + 256;

#[derive(Debug, Clone, Copy)]
pub struct Locale(pub &'static str);
impl Locale {
    pub fn parse(s: &str) -> Result<Self, StatusCode> {
        match s {
            "en" => Ok(Self("en")),
            "pl" => Ok(Self("pl")),
            _ => Err(StatusCode::NOT_FOUND),
        }
    }
    pub fn text(self, key: &str) -> String {
        let source = if self.0 == "pl" {
            include_str!("moderation_pl.ftl")
        } else {
            include_str!("moderation_en.ftl")
        };
        let Ok(resource) = FluentResource::try_new(source.to_owned()) else {
            return String::new();
        };
        let Ok(lang) = self.0.parse() else {
            return String::new();
        };
        let mut bundle = FluentBundle::new(vec![lang]);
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
pub fn status(error: Error) -> StatusCode {
    match error {
        Error::Disabled | Error::NotFound => StatusCode::NOT_FOUND,
        Error::InvalidInput | Error::Overflow => StatusCode::UNPROCESSABLE_ENTITY,
        Error::Denied | Error::OutgoingGuard(_) => StatusCode::FORBIDDEN,
        Error::IllegalTransition
        | Error::IdempotencyConflict
        | Error::InsufficientFunds
        | Error::CoinsPendingMaturity => StatusCode::CONFLICT,
        Error::Database(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}
pub fn configured_router(pool: PgPool, runtime: Option<crate::game::runtime::Runtime>) -> Router {
    configured_router_from(pool, runtime, &|key| std::env::var(key).ok())
}

/// The moderation surfaces enabled by configuration. Every flag needs the exact
/// value `true`; profiles and promotions also need moderation.
#[derive(Clone)]
pub(crate) struct Reporting {
    enabled: bool,
    profiles: Option<CharacterAuthority>,
    promotions: bool,
    wallet: bool,
    mfa_enrolment: bool,
}

impl Reporting {
    pub(crate) fn from_lookup(pool: &PgPool, lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let on = |key: &str| lookup(key).as_deref() == Some("true");
        let enabled = on("OTERYN_BAZAAR_MODERATION");
        Self {
            enabled,
            profiles: (enabled && on("OTERYN_BAZAAR_PROFILES"))
                .then(|| CharacterAuthority::configured(pool.clone())),
            promotions: enabled && on("OTERYN_BAZAAR_PROMOTIONS"),
            wallet: on("OTERYN_WALLET_ENABLED"),
            mfa_enrolment: on("OTERYN_ACCOUNT_MFA"),
        }
    }

    /// Replaces the environment-configured profile authority in tests.
    #[cfg(test)]
    pub(crate) fn with_characters(mut self, characters: CharacterAuthority) -> Self {
        self.profiles = self.profiles.map(|_| characters);
        self
    }

    fn accounts(&self) -> crate::game::PlatformAccounts {
        crate::game::PlatformAccounts {
            enabled: self.enabled,
            session_hash: None,
        }
    }

    fn flags(&self) -> Flags {
        Flags {
            enabled: self.enabled,
            public_profiles: self.profiles.is_some(),
            promotions: self.promotions,
        }
    }

    pub(crate) async fn allows_link(
        &self,
        pool: PgPool,
        runtime: &crate::game::runtime::Runtime,
        actor: Uuid,
        listing: Uuid,
    ) -> bool {
        self.enabled
            && Moderation::new(
                pool,
                self.accounts(),
                runtime.clone(),
                PendingIntegration,
                self.flags(),
            )
            .reportable(actor, listing)
            .await
            .is_ok()
    }

    /// The public identifier of the listing's seller (their main character),
    /// only while their public profile shows this listing.
    pub(crate) async fn seller_link(
        &self,
        runtime: &crate::game::runtime::Runtime,
        listing: Uuid,
    ) -> Option<Uuid> {
        let characters = self.profiles.clone()?;
        let (owner, now): (Uuid, i64) = sqlx::query_as(
            "SELECT owner,floor(extract(epoch FROM clock_timestamp()))::bigint
             FROM bazaar_listings WHERE id=$1",
        )
        .bind(listing)
        .fetch_optional(&runtime.pool)
        .await
        .ok()??;
        let character = characters.service.main_character(owner, now).await?;
        Moderation::new(
            runtime.pool.clone(),
            self.accounts(),
            runtime.seller_views(Some(characters)),
            PendingIntegration,
            self.flags(),
        )
        .seller_showing(character, Some(listing))
        .await
        .ok()?
        .listings
        .iter()
        .any(|l| l.id == listing)
        .then_some(character)
    }

    /// Where the owner's featuring link leads: the checkout, or first the
    /// existing step-up this session still lacks.
    pub(crate) async fn feature_link(
        &self,
        pool: &PgPool,
        headers: &HeaderMap,
        actor: Uuid,
        lang: &str,
        listing: Uuid,
    ) -> String {
        let accounts = crate::game::PlatformAccounts {
            enabled: true,
            session_hash: crate::game::runtime::browser_session_hash(headers).ok(),
        };
        let state = match pool.begin().await {
            Ok(mut tx) => accounts.state(&mut tx, actor).await.ok().flatten(),
            Err(_) => None,
        };
        match state {
            Some(state) if !state.mfa && self.mfa_enrolment => {
                format!("/{lang}/account/sudo?return_to=mfa")
            }
            Some(state) if !state.mfa || !state.sudo => format!("/{lang}/account/sudo"),
            _ => format!("/{lang}/account/bazaar/{listing}/promote"),
        }
    }

    /// Whether this listing carries the paid badge.
    pub(crate) async fn featured(
        &self,
        runtime: &crate::game::runtime::Runtime,
        listing: Uuid,
    ) -> bool {
        if !self.promotions {
            return false;
        }
        let Ok(mut tx) = runtime.pool.begin().await else {
            return false;
        };
        let purchased = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM bazaar_promotions p JOIN bazaar_listings l
             ON l.id=p.listing_id AND l.owner=p.owner
             WHERE l.id=$1 AND l.state='active' AND l.ends_at>clock_timestamp()
               AND NOT (l.kind='item' AND bazaar_item_restricted(l.id,l.price)))",
        )
        .bind(listing)
        .fetch_one(&mut *tx)
        .await
        .unwrap_or(false);
        purchased
            && runtime
                .listing_visible(&mut tx, listing)
                .await
                .unwrap_or(false)
    }

    /// Whether to link an owner to the checkout; the checkout itself decides.
    pub(crate) fn offers_featuring(&self, featured: bool) -> bool {
        self.promotions && self.wallet && !featured
    }
}

pub(crate) fn configured_router_from(
    pool: PgPool,
    runtime: Option<crate::game::runtime::Runtime>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Router {
    let Some(runtime) = runtime else {
        return Router::new();
    };
    let reporting = Reporting::from_lookup(&pool, lookup);
    configured_router_with(pool, &runtime, reporting)
}

pub(crate) fn configured_router_with(
    pool: PgPool,
    runtime: &crate::game::runtime::Runtime,
    reporting: Reporting,
) -> Router {
    router(
        pool,
        reporting.accounts(),
        runtime.seller_views(reporting.profiles.clone()),
        runtime.promotion_ledger(reporting.wallet),
        reporting.flags(),
    )
}

#[cfg(test)]
mod configured_tests {
    use super::*;
    use tower::ServiceExt;

    #[tokio::test]
    async fn browser_moderation_routes_follow_the_feature_flag() -> Result<(), axum::http::Error> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
        let id = Uuid::now_v7();
        for (enabled, promotions) in [(false, false), (false, true), (true, false), (true, true)] {
            let app = router(
                pool.clone(),
                PendingIntegration,
                PendingIntegration,
                PendingIntegration,
                Flags {
                    enabled,
                    public_profiles: false,
                    promotions,
                },
            );
            for lang in ["en", "pl"] {
                for (action, action_enabled) in [("report", true), ("promote", promotions)] {
                    for (method, enabled_status) in [
                        ("GET", StatusCode::SEE_OTHER),
                        ("POST", StatusCode::FORBIDDEN),
                    ] {
                        let request = axum::http::Request::builder()
                            .method(method)
                            .uri(format!("/{lang}/account/bazaar/{id}/{action}"))
                            .body(axum::body::Body::empty())?;
                        let Ok(response) = app.clone().oneshot(request).await;
                        let expected = if enabled && action_enabled {
                            enabled_status
                        } else {
                            StatusCode::NOT_FOUND
                        };
                        assert_eq!(
                            response.status(),
                            expected,
                            "{method} {lang}/{action} with enabled={enabled}, promotions={promotions}"
                        );
                        if expected == StatusCode::SEE_OTHER {
                            assert_eq!(
                                response.headers()[header::LOCATION],
                                format!("/{lang}/login")
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

pub fn router<A, V, L>(pool: PgPool, accounts: A, views: V, ledger: L, flags: Flags) -> Router
where
    A: Accounts + Clone + 'static,
    V: PublicViews + Clone + 'static,
    L: PromotionLedger + Clone + 'static,
{
    if !flags.enabled {
        return Router::new();
    }
    let mut app = Router::new().route(
        "/{lang}/account/bazaar/{listing}/report",
        post(report::<A, V, L>)
            .layer(middleware::from_fn(mutation_refusals))
            .get(report_form::<A, V, L>)
            .layer(DefaultBodyLimit::max(REPORT_FORM_BODY_LIMIT)),
    );
    let limiter = RateLimiter::new(pool.clone());
    if flags.public_profiles {
        app = app.route(
            "/{lang}/bazaar/sellers/{seller}",
            get(seller::<A, V, L>).layer(middleware::from_fn_with_state(limiter.clone(), throttle)),
        );
    }
    if flags.promotions {
        app = app.route(
            "/{lang}/account/bazaar/{listing}/promote",
            post(promote::<A, V, L>)
                .layer(middleware::from_fn_with_state(limiter, throttle))
                .layer(middleware::from_fn(mutation_refusals))
                .get(promotion_form::<A, V, L>),
        );
    }
    app.route_layer(middleware::from_fn_with_state(
        SessionLayer::new(pool.clone()),
        oteryn_web::session::middleware,
    ))
    .layer(DefaultBodyLimit::max(8192))
    .layer(middleware::from_fn(no_store))
    .with_state(Arc::new(Moderation::new(
        pool, accounts, views, ledger, flags,
    )))
}
/// Budgets for the public seller page and the paid featuring checkout.
async fn throttle(
    State(limiter): State<RateLimiter>,
    request: Request,
    next: middleware::Next,
) -> Response {
    let post = request.method() == axum::http::Method::POST;
    let actor = match request.extensions().get::<BrowserSession>() {
        Some(session) if post => session.account_id().await,
        _ => None,
    };
    if post && actor.is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(ConnectInfo(peer)) = request.extensions().get::<ConnectInfo<SocketAddr>>() else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let Ok(source) = client_source(*peer, request.headers()) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let mut keys = Keys::source(source);
    keys.account = actor.map(|actor| actor.to_string());
    let policy = if post {
        NamedPolicy::MarketplaceBid
    } else {
        NamedPolicy::PublicGameData
    };
    let lang = if request.uri().path().starts_with("/pl/") {
        oteryn_web::Language::Pl
    } else {
        oteryn_web::Language::En
    };
    match limiter.check(policy, &[keys]).await {
        Ok(()) => next.run(request).await,
        Err(denial) => denial.response(lang, false),
    }
}
async fn mutation_refusals(request: axum::extract::Request, next: middleware::Next) -> Response {
    let locale = Locale::parse(request.uri().path().split('/').nth(1).unwrap_or_default());
    let response = next.run(request).await;
    match (locale, response.status()) {
        (Ok(locale), status @ (StatusCode::FORBIDDEN | StatusCode::UNPROCESSABLE_ENTITY)) => {
            mutation_refusal(locale, status)
        }
        _ => response,
    }
}
fn mutation_refusal(locale: Locale, status: StatusCode) -> Response {
    let chrome = oteryn_ui::Registry::default().chrome(
        locale.0,
        &format!("/{}/bazaar", locale.0),
        oteryn_ui::Account::Anonymous,
    );
    oteryn_ui::error(&chrome, status)
}
async fn no_store(req: axum::extract::Request, next: middleware::Next) -> Response {
    let mut response = next.run(req).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    response
}
#[derive(Template)]
#[template(
    source = r#"<!doctype html><html lang="{{ locale.0 }}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{{ self.text("bazaar") }} · Oteryn</title><link rel="stylesheet" href="/static/css/tokens.css"><link rel="stylesheet" href="/static/css/components.css"></head><body class="op-theme"><main class="op-stack"><h1>{{ self.text("bazaar") }}</h1>
{% if let Some(n) = notice %}<p role="alert">{{ self.text(n) }}</p>{% elif let Some(p) = profile %}<h2>{{ p.character_name }}</h2><p>{{ self.text("joined") }}: {{ p.joined }}</p><p>{{ self.text("completed") }}: {{ p.completed_transactions }}</p><h2>{{ self.text("active") }}</h2><ul class="op-stack">{% for l in p.listings %}<li><a href="/{{ locale.0 }}/bazaar/{{ l.id }}">{{ l.title }}</a>{% if l.featured %} <span class="op-badge">{{ self.text("featured") }}</span>{% endif %}</li>{% endfor %}</ul>{% else %}
<h2>{{ self.text(action) }}</h2><form method="post" class="op-panel op-stack"><input type="hidden" name="_csrf" value="{{ csrf }}"><input type="hidden" name="id" value="{{ id }}">
{% if action == "report" %}<label for="category">{{ self.text("category") }}</label><select class="op-input" id="category" name="category" required><option value="fraud">{{ self.text("fraud") }}</option><option value="inappropriate">{{ self.text("inappropriate") }}</option><option value="other">{{ self.text("other") }}</option></select><label for="detail">{{ self.text("detail") }}</label><textarea class="op-input" id="detail" name="detail" minlength="10" maxlength="{{ MAX_REPORT_DETAIL_CHARS }}" required></textarea>{% else %}<p>{{ self.text("promotion-help") }}</p>{% if let Some(q) = quote %}<p>{{ self.text("promotion-price") }}: {{ q.amount }}</p><input type="hidden" name="fee_revision" value="{{ q.revision }}"><input type="hidden" name="amount" value="{{ q.amount }}">{% endif %}{% endif %}<button type="submit" class="op-button">{{ self.text(action) }}</button></form>{% endif %}</main></body></html>"#,
    ext = "html"
)]
struct Page {
    locale: Locale,
    profile: Option<SellerProfile>,
    quote: Option<PromotionQuote>,
    csrf: String,
    id: Uuid,
    action: &'static str,
    notice: Option<&'static str>,
}
impl Page {
    fn text(&self, key: &str) -> String {
        self.locale.text(key)
    }
    fn response(self) -> Result<Response, StatusCode> {
        self.render()
            .map(|s| Html(s).into_response())
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }
}
async fn seller<A: Accounts, V: PublicViews, L: PromotionLedger>(
    State(api): State<Arc<Moderation<A, V, L>>>,
    Path((lang, id)): Path<(String, String)>,
) -> Result<Response, StatusCode> {
    let locale = Locale::parse(&lang)?;
    // A malformed identifier names no seller.
    let id = Uuid::parse_str(&id).map_err(|_| StatusCode::NOT_FOUND)?;
    let profile = api.seller(id).await.map_err(|error| match error {
        Error::InvalidInput => StatusCode::NOT_FOUND,
        error => status(error),
    })?;
    Page {
        locale,
        profile: Some(profile),
        quote: None,
        csrf: String::new(),
        id: Uuid::nil(),
        action: "",
        notice: None,
    }
    .response()
}
async fn form(
    lang: String,
    session: BrowserSession,
    action: &'static str,
    quote: Option<PromotionQuote>,
) -> Result<Response, StatusCode> {
    let locale = Locale::parse(&lang)?;
    if session.account_id().await.is_none() {
        return Ok(Redirect::to(&format!("/{lang}/login")).into_response());
    }
    let csrf = session
        .csrf_token()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Page {
        locale,
        profile: None,
        quote,
        csrf,
        id: Uuid::now_v7(),
        action,
        notice: None,
    }
    .response()
}
async fn report_form<A: Accounts, V: PublicViews, L: PromotionLedger>(
    State(api): State<Arc<Moderation<A, V, L>>>,
    Path((lang, listing)): Path<(String, Uuid)>,
    Extension(session): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    Locale::parse(&lang)?;
    let Some(actor) = session.account_id().await else {
        return Ok(Redirect::to(&format!("/{lang}/login")).into_response());
    };
    api.reportable(actor, listing).await.map_err(status)?;
    form(lang, session, "report", None).await
}
/// Binds step-up evidence to the session that sent this request.
fn bound<A: Accounts + Clone, V: Clone, L: Clone>(
    api: &Moderation<A, V, L>,
    headers: &HeaderMap,
) -> Moderation<A, V, L> {
    let mut api = api.clone();
    if let Ok(hash) = crate::game::runtime::browser_session_hash(headers)
        && let Some(accounts) = api.accounts.for_session(hash)
    {
        api.accounts = accounts;
    }
    api
}
async fn promotion_form<A: Accounts + Clone, V: PublicViews + Clone, L: PromotionLedger + Clone>(
    State(api): State<Arc<Moderation<A, V, L>>>,
    Path((lang, listing)): Path<(String, Uuid)>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    Locale::parse(&lang)?;
    let Some(actor) = session.account_id().await else {
        return Ok(Redirect::to(&format!("/{lang}/login")).into_response());
    };
    let quote = bound(&api, &headers)
        .promotion_quote(actor, listing)
        .await
        .map_err(status)?;
    form(lang, session, "promote", Some(quote)).await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    id: Uuid,
    #[serde(default)]
    fee_revision: Option<Uuid>,
    #[serde(default)]
    amount: Option<i64>,
    #[serde(default)]
    category: String,
    #[serde(default)]
    detail: String,
    #[serde(rename = "_csrf")]
    _csrf: String,
}
async fn report<A: Accounts, V: PublicViews, L: PromotionLedger>(
    State(api): State<Arc<Moderation<A, V, L>>>,
    Path((lang, listing)): Path<(String, Uuid)>,
    Extension(session): Extension<BrowserSession>,
    Form(input): Form<Input>,
) -> Result<Response, StatusCode> {
    Locale::parse(&lang)?;
    let actor = session.account_id().await.ok_or(StatusCode::FORBIDDEN)?;
    api.report_with_session(
        actor,
        ReportInput {
            id: input.id,
            listing,
            category: input.category,
            detail: input.detail,
        },
        Some(&session),
    )
    .await
    .map_err(status)?;
    Ok(Redirect::to(&format!("/{lang}/bazaar/{listing}")).into_response())
}
async fn promote<A: Accounts + Clone, V: PublicViews + Clone, L: PromotionLedger + Clone>(
    State(api): State<Arc<Moderation<A, V, L>>>,
    Path((lang, listing)): Path<(String, Uuid)>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    Form(input): Form<Input>,
) -> Result<Response, StatusCode> {
    let locale = Locale::parse(&lang)?;
    let actor = session.account_id().await.ok_or(StatusCode::FORBIDDEN)?;
    let outcome = bound(&api, &headers)
        .promote_with_session(
            actor,
            listing,
            input.id,
            PromotionQuote {
                revision: input.fee_revision.ok_or(StatusCode::UNPROCESSABLE_ENTITY)?,
                amount: input.amount.ok_or(StatusCode::UNPROCESSABLE_ENTITY)?,
            },
            Some(&session),
        )
        .await;
    let notice = match outcome {
        Ok(()) => None,
        Err(Error::InsufficientFunds) => Some("insufficient-coins"),
        Err(Error::CoinsPendingMaturity) => Some("coins-pending"),
        Err(Error::OutgoingGuard(oteryn_wallet::Refusal::DebtOutstanding)) => Some("coins-debt"),
        Err(Error::OutgoingGuard(oteryn_wallet::Refusal::OutgoingFrozen)) => Some("coins-frozen"),
        Err(error) => return Err(status(error)),
    };
    if notice.is_some() {
        let page = Page {
            locale,
            profile: None,
            quote: None,
            csrf: String::new(),
            id: Uuid::nil(),
            action: "",
            notice,
        }
        .response()?;
        return Ok((StatusCode::CONFLICT, page).into_response());
    }
    Ok(Redirect::to(&format!("/{lang}/bazaar/{listing}")).into_response())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::*;
    #[tokio::test]
    async fn report_and_promotion_refusals_use_route_locale() {
        for (lang, status, expected) in [
            (
                "en",
                StatusCode::UNPROCESSABLE_ENTITY,
                "Some information could not be accepted. Check your input and try again.",
            ),
            (
                "pl",
                StatusCode::FORBIDDEN,
                "Nie masz uprawnień do wyświetlenia tej strony.",
            ),
        ] {
            let response = mutation_refusal(Locale::parse(lang).unwrap(), status);
            assert_eq!(response.status(), status);
            let body = axum::body::to_bytes(response.into_body(), 262_144)
                .await
                .unwrap();
            assert!(std::str::from_utf8(&body).unwrap().contains(expected));
        }
    }
    #[test]
    fn public_pages_are_localized_escaped_and_labelled() {
        for lang in ["pl", "en"] {
            let locale = Locale::parse(lang).unwrap();
            for action in ["report", "promote", ""] {
                let profile = (action.is_empty()).then(|| SellerProfile {
                    character_name: "<script>name</script>".into(),
                    joined: "2026-11-05".into(),
                    completed_transactions: 3,
                    listings: vec![PublicListing {
                        id: Uuid::now_v7(),
                        title: "<unsafe>".into(),
                        featured: false,
                    }],
                });
                let html = Page {
                    locale,
                    profile,
                    quote: Some(PromotionQuote {
                        revision: Uuid::now_v7(),
                        amount: 25,
                    }),
                    csrf: "fixture-token".into(),
                    id: Uuid::now_v7(),
                    action,
                    notice: None,
                }
                .render()
                .unwrap();
                assert!(html.contains("width=device-width"));
                assert!(!html.contains("<script>name"));
                assert!(!html.contains("<unsafe>"));
                if action == "report" {
                    assert!(html.contains("for=\"detail\""));
                    assert!(html.contains("for=\"category\""));
                }
                if action == "promote" {
                    assert!(html.contains("name=\"fee_revision\""));
                    assert!(html.contains("25"));
                }
                std::fs::write(format!("/tmp/t64-public-{lang}-{action}.html"), html).unwrap();
            }
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn configured_bazaar_surfaces_require_qualified_adapters()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let app = configured_router_from(pool, None, &|_| Some("true".into()));
    let id = Uuid::now_v7();
    for (method, path) in [
        ("GET", format!("/en/account/bazaar/{id}/report")),
        ("POST", format!("/pl/account/bazaar/{id}/report")),
        ("GET", format!("/pl/account/bazaar/{id}/promote")),
        ("GET", format!("/en/bazaar/sellers/{id}")),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    Ok(())
}
