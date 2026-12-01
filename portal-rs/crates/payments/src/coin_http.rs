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
use oteryn_web::session::{BrowserSession, SessionLayer};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::account::Locale;
use crate::coin::{
    CHECKOUT_PATH, CoinOrderRequest, MAX_REQUEST_BYTES, OrderState, canonical_id,
    checkout_login_query, checkout_path,
};
use crate::coin_store::{CoinError, CoinPurchases};

pub(crate) mod browser;

const API: &str = "/api/v1/native-account/coin-purchases";
type Service = Option<Arc<CoinPurchases>>;

pub fn router(pool: PgPool, service: Service) -> Router {
    router_with_login(
        pool,
        service,
        std::env::var("OTERYN_ACCOUNT_LOGIN").as_deref() == Ok("true"),
    )
}

#[derive(Clone, Copy)]
struct LoginAvailable(bool);

fn router_with_login(pool: PgPool, service: Service, login: bool) -> Router {
    let api = Router::new()
        .route(&format!("{API}/catalogue"), get(catalogue))
        .route(&format!("{API}/balance"), get(balance))
        .route(&format!("{API}/orders"), post(create))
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
    retry_credit: bool,
    csrf: String,
    order_id: Uuid,
    coins: i64,
    price: String,
    state: String,
    awaiting: bool,
    sandbox: bool,
    refundable_coins: i64,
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

    fn return_mode(&self, stripe: bool) -> Option<&str> {
        self.stripe_return
            .as_deref()
            .filter(|mode| stripe && matches!(*mode, "success" | "cancel"))
    }

    fn sign_in(
        &self,
        order: Uuid,
        locale: Locale,
        stripe: bool,
        login: LoginAvailable,
    ) -> Response {
        if !login.0 {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let language = self.lang.as_deref().unwrap_or("pl");
        let query = checkout_login_query(&self.login_target(order, locale, stripe));
        Redirect::to(&format!("/{language}/login{query}")).into_response()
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
) -> Response {
    let Ok(locale) = query.locale() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(order) = canonical_id(&order) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let stripe = !service.sandbox_enabled();
    let Some(account) = session.account_id().await else {
        return query.sign_in(order, locale, stripe, login);
    };
    let returned = query.return_mode(stripe).is_some();
    let (order, same_environment) =
        match service.checkout_for_browser(account, order, returned).await {
            Ok(order) => order,
            Err(error) => return refusal(error),
        };
    if stripe
        && !returned
        && let Some(url) = &order.checkout_url
    {
        // checkout() returns a validated Stripe URL only for an awaiting order.
        return Redirect::to(url).into_response();
    }
    let Ok(csrf) = session.csrf_token().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let sandbox = !stripe && same_environment;
    let refundable_coins = if same_environment {
        match service.refundable_coins(account, order.order_id).await {
            Ok(coins) => coins,
            Err(error) => return refusal(error),
        }
    } else {
        0
    };
    oteryn_web::render(&CheckoutPage {
        locale,
        browser: sandbox && order.character_id.is_none(),
        review: order.review_required,
        retry_credit: sandbox
            && order.state == OrderState::Processing
            && order.review_required
            && order.receipt_id.is_none(),
        csrf,
        order_id: order.order_id,
        coins: order.coins,
        price: order.price.display_in(locale.0),
        state: locale.text(order.display_state()),
        awaiting: sandbox && order.state == OrderState::AwaitingPayment,
        refundable_coins,
        refund_request: oteryn_core::new_id(),
        sandbox,
    })
}

/// CSRF is verified by the session layer before this runs.
async fn act(
    State(service): State<Arc<CoinPurchases>>,
    Extension(session): Extension<BrowserSession>,
    Extension(login): Extension<LoginAvailable>,
    Path(order): Path<String>,
    Query(query): Query<CheckoutQuery>,
    Form(decision): Form<Decision>,
) -> Response {
    let Ok(locale) = query.locale() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(order) = canonical_id(&order) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(account) = session.account_id().await else {
        return query.sign_in(order, locale, !service.sandbox_enabled(), login);
    };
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
    let result = match decision.action.as_str() {
        "pay" | "fail" => service
            .sandbox_complete(account, order, decision.action == "pay")
            .await
            .map(|_| ()),
        "retry_credit" => service.sandbox_reconcile(account, order).await,
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    match result {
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
        let enabled = router_with_login(pool.clone(), Some(service), true);
        let target = format!("{path}?lang=en");
        let response = enabled
            .clone()
            .oneshot(Request::get(&target).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/en/login{}", checkout_login_query(&target))
        );
        // A CSRF-admitted guest POST can only return to a fresh GET after login.
        let guest = "a".repeat(64);
        let token = "b".repeat(64);
        sqlx::query(
            "INSERT INTO web_sessions(id_hash, user_agent_summary, csrf_token, idle_expires_at, absolute_expires_at)
             VALUES (sha256($1::bytea), 'test', $2, now() + interval '1 hour', now() + interval '1 day')",
        ).bind(guest.as_bytes()).bind(&token).execute(&pool).await?;
        let response = enabled
            .oneshot(
                Request::post(&target)
                    .header(
                        header::COOKIE,
                        format!("{}={guest}", oteryn_web::session::COOKIE_NAME),
                    )
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={token}&action=refund&coins=1")))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/en/login{}", checkout_login_query(&target))
        );
        assert_eq!(
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT data->>'oauth_return' FROM web_sessions"
            )
            .fetch_one(&pool)
            .await?,
            None,
        );
        let stripe = crate::stripe::tests::provider_for_offer_fixture(pool.clone());
        let service = CoinPurchases::with_stripe(
            pool.clone(),
            crate::coin::CoinSettings {
                enabled: true,
                environment: "stripe:production".into(),
                ..Default::default()
            },
            stripe,
            Arc::new(crate::property_tests::Host(pool.clone())),
        );
        let stripe = router_with_login(pool.clone(), Some(Arc::new(service)), true);
        for (lang, mode) in [("en", "success"), ("pl", "cancel")] {
            let target = format!("{path}?lang={lang}&stripe_return={mode}");
            let response = stripe
                .clone()
                .oneshot(Request::get(&target).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(
                response.headers()[header::LOCATION],
                format!("/{lang}/login{}", checkout_login_query(&target))
            );
        }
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
        let hosted = checkout_path(Uuid::now_v7());
        for path in [
            hosted.as_str(),
            "/en/panel/payments/coin-checkout",
            "/pl/panel/payments/coin-checkout",
        ] {
            for method in ["GET", "POST"] {
                let response = router(pool.clone(), None)
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(path)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert!(!response.headers().contains_key(header::LOCATION));
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            }
        }
        Ok(())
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
    let locale = query.locale().map_err(|_| "expected Polish locale")?;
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
