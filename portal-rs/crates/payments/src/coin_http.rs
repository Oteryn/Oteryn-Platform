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
use oteryn_web::session::{BrowserSession, SessionKey, SessionLayer};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::account::Locale;
use crate::coin::{
    CHECKOUT_PATH, CoinOrderRequest, MAX_REQUEST_BYTES, OrderState, canonical_id, checkout_path,
};
use crate::coin_store::{CheckoutStatus, CoinError, CoinPurchases};

pub(crate) mod browser;

const API: &str = "/api/v1/native-account/coin-purchases";
/// The session's post-login return target, shared with the OAuth authorize flow.
const RETURN_KEY: SessionKey<Option<String>> = SessionKey::new("oauth_return");
type Service = Option<Arc<CoinPurchases>>;

pub fn router(pool: PgPool, service: Service) -> Router {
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
            .with_state(service),
        None => Router::new()
            .route(&path, any(unavailable))
            .route(browser::PATH, get(unavailable).post(unavailable)),
    };
    api.merge(page).layer(middleware::from_fn(private))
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

async fn create(State(service): State<Service>, headers: HeaderMap, body: Body) -> Response {
    reply(
        async {
            let (service, payer) = payer(&service, &headers).await?;
            let body = to_bytes(body, MAX_REQUEST_BYTES)
                .await
                .map_err(|_| CoinError::Invalid)?;
            let request = CoinOrderRequest::decode(&body).ok_or(CoinError::Invalid)?;
            service.create_order(payer, &request).await
        }
        .await,
    )
}

async fn status(
    State(service): State<Service>,
    headers: HeaderMap,
    Path(request_id): Path<String>,
) -> Response {
    reply(
        async {
            let (service, payer) = payer(&service, &headers).await?;
            let request = canonical_id(&request_id).ok_or(CoinError::Invalid)?;
            service.order(payer, request).await
        }
        .await,
    )
}

async fn reconcile(
    State(service): State<Service>,
    headers: HeaderMap,
    Path(request_id): Path<String>,
) -> Response {
    reply(
        async {
            let (service, payer) = payer(&service, &headers).await?;
            let request = canonical_id(&request_id).ok_or(CoinError::Invalid)?;
            service.reconcile(payer, request).await
        }
        .await,
    )
}

#[derive(Template)]
#[template(path = "coin/checkout.html")]
struct CheckoutPage {
    locale: Locale,
    browser: bool,
    review: bool,
    csrf: String,
    order_id: Uuid,
    coins: i64,
    price: String,
    state: String,
    sandbox_actions: bool,
    sandbox: bool,
    start_stripe: bool,
    refundable: bool,
    refund_request: Uuid,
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
    fn locale(&self) -> Result<Locale, StatusCode> {
        Locale::parse(self.lang.as_deref().unwrap_or("en"))
    }
    fn target(&self, order: Uuid, locale: Locale) -> String {
        let path = checkout_path(order);
        if self.lang.is_some() {
            format!("{path}?lang={}", locale.0)
        } else {
            path
        }
    }
}

async fn page(
    State(service): State<Arc<CoinPurchases>>,
    Extension(session): Extension<BrowserSession>,
    Path(order): Path<String>,
    Query(query): Query<CheckoutQuery>,
) -> Response {
    let Ok(locale) = query.locale() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(order) = canonical_id(&order) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(account) = session.account_id().await else {
        // Return here after login. The stored target is a same-origin path built
        // from the canonical order ID only; the login hook accepts nothing else.
        let target = Some(checkout_path(order));
        if session.set(RETURN_KEY, &target).await.is_err() {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        return Redirect::to(&format!("/{}/login", query.lang.as_deref().unwrap_or("pl")))
            .into_response();
    };
    let CheckoutStatus {
        order,
        bound,
        payable,
    } = match service.checkout_status(account, order).await {
        Ok(status) => status,
        Err(error) => return refusal(error),
    };
    let Ok(csrf) = session.csrf_token().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let sandbox = bound && service.sandbox_enabled();
    let returned = matches!(query.stripe_return.as_deref(), Some("success" | "cancel"));
    oteryn_web::render(&CheckoutPage {
        locale,
        browser: sandbox && order.character_id.is_none(),
        review: order.review_required,
        csrf,
        order_id: order.order_id,
        coins: order.coins,
        price: order.price.display(),
        state: locale.text(order.display_state()),
        sandbox_actions: sandbox && payable,
        start_stripe: !sandbox && payable && !returned,
        refundable: service.refunds_enabled()
            && order.state == OrderState::Paid
            && order.code == OrderState::Paid.code()
            && !order.review_required,
        refund_request: oteryn_core::new_id(),
        sandbox,
    })
}

/// CSRF is verified by the session layer before this runs.
async fn act(
    State(service): State<Arc<CoinPurchases>>,
    Extension(session): Extension<BrowserSession>,
    Path(order): Path<String>,
    Query(query): Query<CheckoutQuery>,
    Form(decision): Form<Decision>,
) -> Response {
    let Ok(locale) = query.locale() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(account) = session.account_id().await else {
        return Redirect::to(&format!("/{}/login", query.lang.as_deref().unwrap_or("pl")))
            .into_response();
    };
    let Some(order) = canonical_id(&order) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if decision.action == "stripe" {
        return match service.start_stripe_checkout(account, order).await {
            Ok(ready) if ready.state == OrderState::AwaitingPayment => {
                ready.checkout_url.as_deref().map_or_else(
                    || refusal(CoinError::Unavailable),
                    |url| Redirect::to(url).into_response(),
                )
            }
            Ok(_) => Redirect::to(&query.target(order, locale)).into_response(),
            Err(error) => refusal(error),
        };
    }
    if decision.action == "refund" {
        let (Some(request_id), Some(coins)) = (decision.refund_request, decision.coins) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        return match service
            .refund_order(account, order, request_id, coins)
            .await
        {
            Ok(_) => Redirect::to(&query.target(order, locale)).into_response(),
            Err(error) => refund_refusal(locale, error),
        };
    }
    let paid = match decision.action.as_str() {
        "pay" => true,
        "fail" => false,
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    match service.sandbox_complete(account, order, paid).await {
        Ok(_) => Redirect::to(&query.target(order, locale)).into_response(),
        Err(error) => refusal(error),
    }
}

fn refund_refusal(locale: Locale, error: crate::refund_policy::Refusal) -> Response {
    use crate::refund_policy::Refusal;
    let (status, key) = match error {
        Refusal::ExceedsUnspent { .. } => (StatusCode::CONFLICT, "coin-refund-spent"),
        Refusal::AlreadyRequested => (StatusCode::CONFLICT, "coin-refund-already-requested"),
        Refusal::UnavailablePurchase | Refusal::Disabled => {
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
