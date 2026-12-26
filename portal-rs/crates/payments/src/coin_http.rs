//! Routes of OTERYN_COIN_PURCHASE_V1 and the hosted sandbox checkout page.
//! Without a configured service (the default) every route answers 503.
use std::sync::Arc;

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    body::{Body, to_bytes},
    extract::{Path, Query, RawQuery, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{any, get, post},
};
use oteryn_ui::Chrome;
use oteryn_web::session::{BrowserSession, SessionKey, SessionLayer};
use oteryn_web::staff_host::NativeOrigin;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::account::Locale;
use crate::coin::{
    CHECKOUT_PATH, CoinOrder, CoinOrderRequest, MAX_REQUEST_BYTES, OrderState, canonical_id,
    checkout_path,
};
use crate::coin_store::{CheckoutStatus, CoinError, CoinPurchases};

pub(crate) mod browser;

const API: &str = "/api/v1/native-account/coin-purchases";
/// The session's post-login return target, shared with the OAuth authorize flow.
const RETURN_KEY: SessionKey<Option<String>> = SessionKey::new("oauth_return");
type Service = Option<Arc<CoinPurchases>>;
type Native = Option<Extension<NativeOrigin>>;

pub fn router(pool: PgPool, service: Service) -> Router {
    router_with_login(
        pool,
        service,
        std::env::var("OTERYN_ACCOUNT_LOGIN").as_deref() == Ok("true"),
    )
}

#[derive(Clone, Copy)]
struct LoginAvailable(bool);

pub(super) fn router_with_login(pool: PgPool, service: Service, login: bool) -> Router {
    let api = Router::new()
        .route(
            &format!("{API}/catalogue"),
            get(catalogue)
                .head(|| async { (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")]) }),
        )
        .route(&format!("{API}/balance"), get(balance))
        .route(&format!("{API}/orders"), get(orders).post(create))
        .route(&format!("{API}/requests/{{request_id}}"), get(status))
        .route(
            &format!("{API}/requests/{{request_id}}/reconcile"),
            post(reconcile),
        )
        .with_state(service.clone());
    let path = format!("{CHECKOUT_PATH}{{order_id}}");
    let page = match service {
        Some(service) => Router::new()
            .route(&path, get(page).post(act))
            .route(
                browser::PATH,
                if service.sandbox_enabled() {
                    get(browser::page).post(browser::submit)
                } else {
                    get(unavailable).post(unavailable)
                },
            )
            .route_layer(middleware::from_fn_with_state(
                SessionLayer::new(pool),
                oteryn_web::session::middleware,
            ))
            .layer(Extension(LoginAvailable(login)))
            .with_state(service),
        None => Router::new()
            .route(&path, any(unavailable))
            .route(browser::PATH, get(unavailable).post(unavailable)),
    };
    api.merge(page).layer(middleware::from_fn(private))
}

/// Compose payment history with the checkout service that handles its links.
pub fn router_with_account(pool: PgPool, service: Service, account: Router) -> Router {
    let account = match &service {
        Some(coins) => account.layer(Extension(coins.clone())),
        None => account,
    };
    router(pool, service).merge(account)
}

async fn private(request: Request, next: Next) -> Response {
    let checkout_page = request.uri().path().starts_with(CHECKOUT_PATH)
        || request
            .uri()
            .path()
            .ends_with("/panel/payments/coin-checkout");
    let mut response = next.run(request).await;
    // Chromium sends Origin: null on form submissions from a no-referrer page.
    // Retain the origin of same-origin checkout POSTs for the shared CSRF guard.
    let html = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"text/html"));
    let referrer = if checkout_page && (html || response.status() == StatusCode::OK) {
        "same-origin"
    } else {
        "no-referrer"
    };
    for (name, value) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, referrer),
    ] {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    response
        .headers_mut()
        .entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("no-referrer"));
    response
}

async fn unavailable() -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

fn refusal(error: CoinError) -> Response {
    let status = match error {
        CoinError::Invalid => StatusCode::BAD_REQUEST,
        CoinError::Unauthorized => {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
            )
                .into_response();
        }
        CoinError::Forbidden => StatusCode::FORBIDDEN,
        CoinError::NotFound => StatusCode::NOT_FOUND,
        CoinError::Conflict => StatusCode::CONFLICT,
        CoinError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
    };
    status.into_response()
}
/// Native clients accept a hosted checkout link only on the origin they call.
/// Provider links and stored orders stay as they are.
fn on_native_origin(mut order: CoinOrder, native: &Native) -> CoinOrder {
    if let (Some(Extension(NativeOrigin(origin))), Some(url)) = (native, &mut order.checkout_url) {
        let path = checkout_path(order.order_id);
        if url.ends_with(&path) {
            *url = format!("{origin}{path}");
        }
    }
    order
}

fn reply<T: Serialize>(result: Result<T, CoinError>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => refusal(error),
    }
}

/// Exactly one `Authorization: Bearer <token>` header.
async fn payer(
    service: &Service,
    headers: &HeaderMap,
) -> Result<(Arc<CoinPurchases>, Uuid), CoinError> {
    let service = service.clone().ok_or(CoinError::Unavailable)?;
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next().ok_or(CoinError::Unauthorized)?;
    if values.next().is_some() {
        return Err(CoinError::Unauthorized);
    }
    let token = value
        .to_str()
        .ok()
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or(CoinError::Unauthorized)?;
    let payer = service.payer(token).await?;
    Ok((service, payer))
}

/// Absent query, or exactly `character_id=<canonical UUIDv7>`.
fn character_query(query: Option<&str>) -> Result<Option<Uuid>, CoinError> {
    match query {
        None | Some("") => Ok(None),
        Some(query) => query
            .strip_prefix("character_id=")
            .and_then(canonical_id)
            .map(Some)
            .ok_or(CoinError::Invalid),
    }
}

async fn catalogue(
    State(service): State<Service>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    reply(
        async {
            let (service, payer) = payer(&service, &headers).await?;
            let character = character_query(query.as_deref())?;
            service.catalogue(payer, character).await
        }
        .await,
    )
}

async fn balance(
    State(service): State<Service>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    reply(
        async {
            let (service, payer) = payer(&service, &headers).await?;
            if query.is_some_and(|query| !query.is_empty()) {
                return Err(CoinError::Invalid);
            }
            service.balance(payer).await
        }
        .await,
    )
}

async fn orders(
    State(service): State<Service>,
    native: Native,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let history = async {
        let (service, payer) = payer(&service, &headers).await?;
        service
            .order_history(payer, false, history_cursor(query.as_deref())?)
            .await
    }
    .await;
    match history {
        Ok((orders, next)) => {
            let orders: Vec<_> = orders
                .into_iter()
                .map(|order| on_native_origin(order, &native))
                .collect();
            let mut response = Json(orders).into_response();
            if let Some(next) = next
                && let Ok(link) =
                    HeaderValue::from_str(&format!("<{API}/orders?after={next}>; rel=\"next\""))
            {
                response.headers_mut().insert(header::LINK, link);
            }
            response
        }
        Err(error) => refusal(error),
    }
}

/// The only accepted history query is one canonical `after` order ID.
fn history_cursor(query: Option<&str>) -> Result<Option<Uuid>, CoinError> {
    match query {
        None | Some("") => Ok(None),
        Some(query) => query
            .strip_prefix("after=")
            .and_then(canonical_id)
            .map(Some)
            .ok_or(CoinError::Invalid),
    }
}

async fn create(
    State(service): State<Service>,
    native: Native,
    headers: HeaderMap,
    body: Body,
) -> Response {
    reply(
        async {
            let (service, payer) = payer(&service, &headers).await?;
            let body = to_bytes(body, MAX_REQUEST_BYTES)
                .await
                .map_err(|_| CoinError::Invalid)?;
            let request = CoinOrderRequest::decode(&body).ok_or(CoinError::Invalid)?;
            service.create_order(payer, &request).await
        }
        .await
        .map(|order| on_native_origin(order, &native)),
    )
}

async fn status(
    State(service): State<Service>,
    native: Native,
    headers: HeaderMap,
    Path(request_id): Path<String>,
) -> Response {
    reply(
        async {
            let (service, payer) = payer(&service, &headers).await?;
            let request = canonical_id(&request_id).ok_or(CoinError::Invalid)?;
            service.order(payer, request).await
        }
        .await
        .map(|order| on_native_origin(order, &native)),
    )
}

async fn reconcile(
    State(service): State<Service>,
    native: Native,
    headers: HeaderMap,
    Path(request_id): Path<String>,
) -> Response {
    reply(
        async {
            let (service, payer) = payer(&service, &headers).await?;
            let request = canonical_id(&request_id).ok_or(CoinError::Invalid)?;
            service.reconcile(payer, request).await
        }
        .await
        .map(|order| on_native_origin(order, &native)),
    )
}

#[derive(Template)]
#[template(path = "coin/checkout.html")]
struct CheckoutPage {
    locale: Locale,
    explicit_language: bool,
    browser: bool,
    review: bool,
    credit_held: bool,
    retry_credit: bool,
    csrf: String,
    order_id: Uuid,
    coins: i64,
    price: String,
    state: String,
    sandbox_actions: bool,
    sandbox: bool,
    awaiting_payment: bool,
    start_stripe: bool,
    refundable_coins: i64,
    refund_request: Uuid,
}

impl CheckoutPage {
    fn response(&self) -> Response {
        let mut response = oteryn_web::render(self);
        // Chromium sends Origin: null on form POSTs from a no-referrer page.
        response.headers_mut().insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("same-origin"),
        );
        response
    }
}

#[derive(Deserialize)]
struct Decision {
    action: String,
    coins: Option<i64>,
    refund_request: Option<Uuid>,
}

#[derive(Deserialize)]
struct CheckoutQuery {
    lang: Option<String>,
    stripe_return: Option<String>,
}
impl CheckoutQuery {
    fn locale(&self, headers: &HeaderMap) -> Result<Locale, StatusCode> {
        Locale::parse(
            self.lang
                .as_deref()
                .or_else(|| oteryn_ui::requested_language(headers))
                .unwrap_or("en"),
        )
    }
    fn target(&self, order: Uuid, locale: Locale) -> String {
        let path = checkout_path(order);
        if self.lang.is_some() {
            format!("{path}?lang={}", locale.0)
        } else {
            path
        }
    }

    fn return_mode(&self, stripe: bool) -> Option<&str> {
        self.stripe_return
            .as_deref()
            .filter(|mode| stripe && matches!(*mode, "success" | "cancel"))
    }

    /// Send a guest to sign in, returning afterwards to a fresh GET of this checkout.
    async fn sign_in(
        &self,
        session: &BrowserSession,
        (order, locale): (Uuid, Locale),
        stripe: bool,
        login: LoginAvailable,
    ) -> Response {
        if !login.0 {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let target = Some(self.login_target(order, locale, stripe));
        if session.set(RETURN_KEY, &target).await.is_err() {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        Redirect::to(&format!("/{}/login", locale.0)).into_response()
    }

    fn login_target(&self, order: Uuid, locale: Locale, stripe: bool) -> String {
        let mut target = self.target(order, locale);
        if let Some(mode) = self.return_mode(stripe) {
            target.push(if self.lang.is_some() { '&' } else { '?' });
            target.push_str("stripe_return=");
            target.push_str(mode);
        }
        target
    }
}

async fn page(
    State(service): State<Arc<CoinPurchases>>,
    Extension(session): Extension<BrowserSession>,
    Extension(login): Extension<LoginAvailable>,
    Path(order): Path<String>,
    Query(query): Query<CheckoutQuery>,
    headers: HeaderMap,
) -> Response {
    let Ok(locale) = query.locale(&headers) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(order) = canonical_id(&order) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let stripe = !service.sandbox_enabled();
    let Some(account) = session.account_id().await else {
        return query
            .sign_in(&session, (order, locale), stripe, login)
            .await;
    };
    let returned = matches!(query.stripe_return.as_deref(), Some("success" | "cancel"));
    render_checkout(
        &service,
        &session,
        login,
        (account, order),
        locale,
        query.lang.is_some(),
        !returned,
    )
    .await
}

async fn render_checkout(
    service: &CoinPurchases,
    session: &BrowserSession,
    login: LoginAvailable,
    (account, order): (Uuid, Uuid),
    locale: Locale,
    explicit_language: bool,
    show_stripe_action: bool,
) -> Response {
    let CheckoutStatus {
        order,
        bound,
        sandbox_actions,
        can_pay,
        retry_credit,
    } = match service.checkout_status(account, order).await {
        Ok(status) => status,
        Err(CoinError::Unauthorized) if login.0 => {
            return Redirect::to(&format!("/{}/login", locale.0)).into_response();
        }
        Err(CoinError::Unauthorized) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(error) => return refusal(error),
    };
    let Ok(csrf) = session.csrf_token().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let sandbox = bound && service.sandbox_enabled();
    let refundable_coins = if bound
        && order.state == OrderState::Paid
        && order.code == OrderState::Paid.code()
        && !order.review_required
    {
        match service.refundable_coins(account, order.order_id).await {
            Ok(coins) => coins,
            Err(error) => return refusal(error),
        }
    } else {
        0
    };
    CheckoutPage {
        locale,
        explicit_language,
        browser: sandbox && order.character_id.is_none(),
        review: order.review_required,
        credit_held: order.credit_held(),
        retry_credit,
        csrf,
        order_id: order.order_id,
        coins: order.coins,
        price: order.price.display_for_locale(locale.0),
        state: locale.text(order.display_state()),
        sandbox_actions,
        start_stripe: can_pay && !sandbox && show_stripe_action && service.issuance_available(),
        refundable_coins,
        refund_request: oteryn_core::new_id(),
        sandbox,
        awaiting_payment: order.state == OrderState::AwaitingPayment,
    }
    .response()
}

fn invalid_checkout_action(chrome: Option<Extension<Chrome>>, headers: &HeaderMap) -> Response {
    if let Some(Extension(chrome)) = chrome {
        let language = if chrome.lang == "pl" { "pl" } else { "en" };
        return (
            [(header::CONTENT_LANGUAGE, language)],
            oteryn_ui::error(&chrome, StatusCode::BAD_REQUEST),
        )
            .into_response();
    }
    let language = if headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("pl"))
    {
        oteryn_web::Language::Pl
    } else {
        oteryn_web::Language::En
    };
    (
        StatusCode::BAD_REQUEST,
        [(header::CONTENT_LANGUAGE, language.code())],
        language.text("error-400-description"),
    )
        .into_response()
}

/// CSRF is verified by the session layer before this runs.
async fn act(
    State(service): State<Arc<CoinPurchases>>,
    Extension(session): Extension<BrowserSession>,
    (Extension(login), chrome): (Extension<LoginAvailable>, Option<Extension<Chrome>>),
    Path(order): Path<String>,
    Query(query): Query<CheckoutQuery>,
    headers: HeaderMap,
    Form(decision): Form<Decision>,
) -> Response {
    let Ok(locale) = query.locale(&headers) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(order) = canonical_id(&order) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(account) = session.account_id().await else {
        return query
            .sign_in(&session, (order, locale), !service.sandbox_enabled(), login)
            .await;
    };
    let sign_in = || {
        if login.0 {
            Redirect::to(&format!("/{}/login", locale.0)).into_response()
        } else {
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    };
    if decision.action == "stripe" {
        return match service
            .start_stripe_checkout(account, order, &session)
            .await
        {
            Ok(ready) if ready.state == OrderState::AwaitingPayment => {
                ready.checkout_url.as_deref().map_or_else(
                    || refusal(CoinError::Unavailable),
                    |url| Redirect::to(url).into_response(),
                )
            }
            Ok(_) => Redirect::to(&query.target(order, locale)).into_response(),
            Err(CoinError::Unauthorized) => sign_in(),
            Err(CoinError::Conflict) => {
                conflicted_checkout(&service, &session, login, (account, order), locale, &query)
                    .await
            }
            Err(error) => refusal(error),
        };
    }
    if decision.action == "refund" {
        let (Some(request_id), Some(coins)) = (decision.refund_request, decision.coins) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        return match service
            .refund_order_with_session(account, order, request_id, coins, Some(&session))
            .await
        {
            Ok(_) => Redirect::to(&query.target(order, locale)).into_response(),
            Err(crate::refund_policy::Refusal::SessionExpired) => sign_in(),
            Err(error) => refund_refusal(locale, error),
        };
    }
    let result = match decision.action.as_str() {
        "pay" | "fail" => service
            .sandbox_complete_with_session(account, order, decision.action == "pay", Some(&session))
            .await
            .map(|_| ()),
        "retry_credit" => service.reconcile_checkout(account, order, &session).await,
        _ => return invalid_checkout_action(chrome, &headers),
    };
    match result {
        Ok(_) => Redirect::to(&query.target(order, locale)).into_response(),
        Err(CoinError::Unauthorized) => sign_in(),
        Err(CoinError::Conflict) if decision.action != "retry_credit" => {
            conflicted_checkout(&service, &session, login, (account, order), locale, &query).await
        }
        Err(error) => refusal(error),
    }
}

/// Eligibility can change after the payer opens the form. Show the current
/// checkout, without payment actions that would be refused again.
async fn conflicted_checkout(
    service: &CoinPurchases,
    session: &BrowserSession,
    login: LoginAvailable,
    target: (Uuid, Uuid),
    locale: Locale,
    query: &CheckoutQuery,
) -> Response {
    let mut response = render_checkout(
        service,
        session,
        login,
        target,
        locale,
        query.lang.is_some(),
        false,
    )
    .await;
    if response.status() == StatusCode::OK {
        *response.status_mut() = StatusCode::CONFLICT;
    }
    response
}

fn refund_refusal(locale: Locale, error: crate::refund_policy::Refusal) -> Response {
    use crate::refund_policy::Refusal;
    let (status, key) = match error {
        Refusal::ExceedsUnspent { .. } => (StatusCode::CONFLICT, "coin-refund-spent"),
        Refusal::AlreadyRequested => (StatusCode::CONFLICT, "coin-refund-already-requested"),
        Refusal::UnavailablePurchase | Refusal::Disabled | Refusal::SessionExpired => {
            (StatusCode::NOT_FOUND, "coin-refund-unavailable")
        }
        Refusal::InvalidAmount | Refusal::BelowMinorUnit => {
            (StatusCode::BAD_REQUEST, "coin-refund-invalid")
        }
        Refusal::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "coin-refund-unavailable"),
    };
    (status, locale.text(key)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    #[tokio::test]
    async fn native_checkout_locale_preserves_english_without_browser_preference()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut query = CheckoutQuery {
            lang: None,
            stripe_return: None,
        };
        let mut headers = HeaderMap::new();
        let locale = query
            .locale(&headers)
            .map_err(|status| status.to_string())?;
        assert_eq!(locale.0, "en");
        let refusal = refund_refusal(
            locale,
            crate::refund_policy::Refusal::ExceedsUnspent { available: 1 },
        );
        assert_eq!(refusal.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(refusal.into_body(), 4096).await?;
        assert!(
            std::str::from_utf8(&body)?.contains("exceeds the unspent coins from this purchase")
        );
        headers.insert(
            header::ACCEPT_LANGUAGE,
            HeaderValue::from_static("pl,en;q=0.5"),
        );
        assert_eq!(query.locale(&headers).map(|locale| locale.0), Ok("pl"));
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("portal_language=en"),
        );
        assert_eq!(query.locale(&headers).map(|locale| locale.0), Ok("en"));
        query.lang = Some("pl".into());
        assert_eq!(query.locale(&headers).map(|locale| locale.0), Ok("pl"));
        Ok(())
    }

    #[tokio::test]
    async fn catalogue_head_never_enters_quote_issuance() -> Result<(), axum::http::Error> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
        let app = router(pool, None);
        for (method, status) in [
            ("HEAD", StatusCode::METHOD_NOT_ALLOWED),
            ("GET", StatusCode::SERVICE_UNAVAILABLE),
            ("POST", StatusCode::METHOD_NOT_ALLOWED),
        ] {
            let request = axum::http::Request::builder()
                .method(method)
                .uri(format!("{API}/catalogue"))
                .body(Body::empty())?;
            let Ok(response) = app.clone().oneshot(request).await;
            assert_eq!(response.status(), status);
        }
        Ok(())
    }

    #[tokio::test]
    async fn checkout_form_retains_the_same_origin_for_csrf() -> Result<(), axum::http::Error> {
        let checkout = format!("{CHECKOUT_PATH}{{order_id}}");
        let api = format!("{API}/catalogue");
        let app = Router::new()
            .route(&checkout, get(|| async { StatusCode::OK }))
            .route(&api, get(|| async { StatusCode::OK }))
            .layer(middleware::from_fn(private));
        for (path, policy) in [
            (
                checkout.replace("{order_id}", &Uuid::now_v7().to_string()),
                "same-origin",
            ),
            (api, "no-referrer"),
        ] {
            let request = axum::http::Request::get(path).body(Body::empty())?;
            let Ok(response) = app.clone().oneshot(request).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::REFERRER_POLICY], policy);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
        Ok(())
    }

    #[test]
    fn checkout_form_keeps_the_origin_for_csrf_verification() {
        let response = CheckoutPage {
            locale: Locale("en"),
            explicit_language: false,
            browser: true,
            review: false,
            credit_held: false,
            sandbox: true,
            sandbox_actions: true,
            awaiting_payment: true,
            start_stripe: false,
            retry_credit: false,
            refundable_coins: 0,
            refund_request: Uuid::now_v7(),
            csrf: "local-test-value".into(),
            order_id: Uuid::now_v7(),
            coins: 1,
            price: "1.00 PLN".into(),
            state: "Awaiting payment".into(),
        }
        .response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::REFERRER_POLICY], "same-origin");
    }

    #[tokio::test]
    async fn invalid_checkout_action_has_localized_feedback() -> Result<(), axum::Error> {
        for (lang, message) in [
            ("en", "Check the request and try again."),
            ("pl", "Sprawdź żądanie i spróbuj ponownie."),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::ACCEPT_LANGUAGE, HeaderValue::from_static(lang));
            let response = invalid_checkout_action(None, &headers);
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang);
            let body = to_bytes(response.into_body(), 256).await?;
            assert_eq!(&body[..], message.as_bytes());

            let chrome = oteryn_ui::Registry::default().chrome(
                lang,
                CHECKOUT_PATH,
                oteryn_ui::Account::Anonymous,
            );
            let response = invalid_checkout_action(Some(Extension(chrome)), &headers);
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang);
            let body = to_bytes(response.into_body(), 128 * 1024).await?;
            assert!(String::from_utf8_lossy(&body).contains(message));
        }
        Ok(())
    }
}

#[cfg(test)]
mod qualification_tests {
    use super::*;
    use axum::http::Request;
    use tower::ServiceExt;

    #[test]
    fn sandbox_checkout_requires_canonical_ids() {
        let id = "01934f10-7c02-7001-805b-3b1122334402".to_owned();
        let form = browser::Buy {
            package: id.clone(),
            quote: id.clone(),
            request: id.to_uppercase(),
            _csrf: None,
        };
        assert!(form.order_request().is_err());
        let form = browser::Buy {
            request: id,
            ..form
        };
        assert!(matches!(form.order_request(), Ok(request) if request.character_id.is_none()));
    }

    #[tokio::test]
    async fn qualification_checkout_forms_accept_only_the_selected_action()
    -> Result<(), Box<dyn std::error::Error>> {
        let app = Router::new().route(
            "/",
            post(|Form(input): Form<browser::Input>| async move {
                match input {
                    browser::Input::Quote { .. } => StatusCode::OK,
                    browser::Input::Order(buy) if buy.order_request().is_ok() => {
                        StatusCode::SEE_OTHER
                    }
                    browser::Input::Order(_) => StatusCode::BAD_REQUEST,
                }
            }),
        );
        let id = Uuid::now_v7();
        let quote = format!("action=quote&package={id}&_csrf=test");
        let order = format!("action=order&package={id}&quote={id}&request={id}&_csrf=test");
        for (body, status) in [
            (quote.clone(), StatusCode::OK),
            (order.clone(), StatusCode::SEE_OTHER),
            (
                format!("{quote}&coins=500"),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                format!("{order}&character_id={id}"),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                order.replace(&format!("quote={id}"), "quote=invalid"),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::post("/")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(body))?,
                )
                .await?;
            assert_eq!(response.status(), status);
        }
        Ok(())
    }

    #[tokio::test]
    async fn checkout_requires_a_mounted_sign_in_for_anonymous_buyers()
    -> Result<(), Box<dyn std::error::Error>> {
        let (admin, pool, schema) = crate::property_tests::payment_test_pool().await?;
        let settings = crate::coin::CoinSettings::from_lookup(|key| match key {
            "PORTAL_COIN_PURCHASES_ENABLED" => Some("true".into()),
            "OTERYN_ENV" => Some("testing".into()),
            "OTERYN_PUBLIC_ORIGIN" => Some("https://portal.example".into()),
            _ => None,
        });
        let service = Arc::new(CoinPurchases::new(
            pool.clone(),
            settings,
            crate::TestProvider::new(&[9; 32])?,
            Arc::new(crate::property_tests::Host(pool.clone())),
        ));
        let router = router_with_login(pool.clone(), Some(service.clone()), false);
        let path = checkout_path(Uuid::now_v7());
        let response = router
            .clone()
            .oneshot(Request::get(&path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!response.headers().contains_key(header::LOCATION));
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        let invalid = router
            .clone()
            .oneshot(Request::get(format!("{path}?lang=invalid")).body(Body::empty())?)
            .await?;
        assert_eq!(invalid.status(), StatusCode::NOT_FOUND);
        let forged = router
            .oneshot(
                Request::post(&path)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("action=pay"))?,
            )
            .await?;
        assert_eq!(forged.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM web_sessions")
                .fetch_one(&pool)
                .await?,
            0
        );
        let enabled = router_with_login(pool.clone(), Some(service.clone()), true)
            .oneshot(Request::get(format!("{path}?lang=en")).body(Body::empty())?)
            .await?;
        assert_eq!(enabled.status(), StatusCode::SEE_OTHER);
        assert_eq!(enabled.headers()[header::LOCATION], "/en/login");
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT data->>'oauth_return' FROM web_sessions")
                .fetch_one(&pool)
                .await?,
            format!("{path}?lang=en")
        );
        // A guest POST returns to a fresh GET of the same checkout after sign-in.
        let guest = "a".repeat(64);
        let token = "b".repeat(64);
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at)
             VALUES (sha256($1::bytea),'test',$2,now()+interval '1 hour',now()+interval '1 day')",
        )
        .bind(guest.as_bytes())
        .bind(&token)
        .execute(&pool)
        .await?;
        let posted = router_with_login(pool.clone(), Some(service), true)
            .oneshot(
                Request::post(format!("{path}?lang=en"))
                    .header(
                        header::COOKIE,
                        format!("{}={guest}", oteryn_web::session::COOKIE_NAME),
                    )
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={token}&action=refund&coins=1")))?,
            )
            .await?;
        assert_eq!(posted.status(), StatusCode::SEE_OTHER);
        assert_eq!(posted.headers()[header::LOCATION], "/en/login");
        assert_eq!(
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT data->>'oauth_return' FROM web_sessions WHERE id_hash=sha256($1::bytea)"
            )
            .bind(guest.as_bytes())
            .fetch_one(&pool)
            .await?,
            Some(format!("{path}?lang=en"))
        );
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn qualification_checkout_refuses_when_disabled() -> Result<(), Box<dyn std::error::Error>>
    {
        let pool = oteryn_db::lazy_pool("postgres://unused@127.0.0.1:1/unused")?;
        let app = router(pool, None);
        let checkout = checkout_path(Uuid::now_v7());
        for locale in ["en", "pl"] {
            for path in [
                format!("/{locale}/panel/payments/coin-checkout"),
                format!("{checkout}?lang={locale}"),
            ] {
                for method in ["GET", "POST"] {
                    let response = app
                        .clone()
                        .oneshot(
                            Request::builder()
                                .method(method)
                                .uri(&path)
                                .body(Body::empty())?,
                        )
                        .await?;
                    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                    assert!(response.headers().get(header::LOCATION).is_none());
                    assert!(to_bytes(response.into_body(), 1024).await?.is_empty());
                }
            }
        }
        Ok(())
    }

    #[test]
    fn sandbox_checkout_navigation_follows_configuration() {
        let mut registry = oteryn_ui::Registry::default();
        crate::navigation::register(&mut registry);
        let sandbox_enabled = browser::enabled();
        let payments_enabled = std::env::var("PANEL_PREMIUM_PAYMENTS").as_deref() == Ok("true");
        for lang in ["en", "pl"] {
            let chrome = registry.chrome(
                lang,
                &format!("/{lang}/panel"),
                oteryn_ui::Account::SignedIn {
                    csrf: String::new(),
                    passkeys_eligible: false,
                },
            );
            for (suffix, enabled) in [
                ("panel/payments/coin-checkout", sandbox_enabled),
                ("panel/payments", payments_enabled),
                ("panel/premium", payments_enabled),
            ] {
                let url = format!("/{lang}/{suffix}");
                assert_eq!(chrome.entries.iter().any(|link| link.url == url), enabled);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn stripe_login_continuation_preserves_only_supported_return_values() -> Result<(), &'static str> {
    let order = Uuid::now_v7();
    let mut query = CheckoutQuery {
        lang: Some("pl".into()),
        stripe_return: Some("cancel".into()),
    };
    let locale = query
        .locale(&HeaderMap::new())
        .map_err(|_| "expected Polish locale")?;
    let path = checkout_path(order);
    let target = query.login_target(order, locale, true);
    assert_eq!(target, format!("{path}?lang=pl&stripe_return=cancel"));
    assert!(crate::coin::is_checkout_return(&target));
    assert_eq!(
        query.login_target(order, locale, false),
        format!("{path}?lang=pl")
    );
    query.stripe_return = Some("cancel&next=//example.com".into());
    assert_eq!(
        query.login_target(order, locale, true),
        format!("{path}?lang=pl")
    );
    assert!(!crate::coin::is_checkout_return(&format!(
        "{target}&lang=en"
    )));
    Ok(())
}

#[cfg(test)]
pub(crate) async fn post_during_lock_wait(
    pool: &PgPool,
    mut blocker: sqlx::Transaction<'_, sqlx::Postgres>,
    app: &Router,
    path: &str,
    cookie: &str,
    form: String,
    revoke: bool,
) -> Result<Response, Box<dyn std::error::Error>> {
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    let request = Request::post(path)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("sec-fetch-site", "same-origin")
        .body(Body::from(form))?;
    let task = tokio::spawn(app.clone().oneshot(request));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    if revoke {
        let (_, token) = cookie.split_once('=').ok_or("missing session token")?;
        let deleted = sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
            .bind(Sha256::digest(token.as_bytes()).to_vec())
            .execute(pool)
            .await?;
        assert_eq!(deleted.rows_affected(), 1);
    }
    blocker.rollback().await?;
    Ok(task.await??)
}
