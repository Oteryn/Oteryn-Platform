//! Localized SSR routes with server-side sessions and synchronizer-token CSRF.
use super::*;
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Path, Query, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_web::session::{BrowserSession, SessionKey, SessionLayer};
use serde::Serialize;

pub fn router(pool: PgPool, policy: Policy) -> Router {
    router_with_origin(pool, policy, std::env::var("OTERYN_PUBLIC_ORIGIN").ok())
}

// A Unicode scalar can require four UTF-8 bytes, each percent-encoded as three bytes.
// The remaining allowance covers the other fields and the CSRF token.
const FORM_LIMIT: usize = (MAX_TARGET_CHARS + MAX_EVIDENCE_CHARS) * 12 + 1024;

pub(super) fn router_with_origin(pool: PgPool, policy: Policy, origin: Option<String>) -> Router {
    if !policy.enabled || !policy.valid() {
        return Router::new();
    }
    let mut sessions = SessionLayer::new(pool.clone());
    sessions.csrf.trusted_origins = origin.into_iter().collect();
    Router::new()
        .route("/{lang}/support/reports", get(index).post(store))
        .route("/{lang}/support/reports/create", get(create))
        .route("/{lang}/support/reports/{id}", get(show))
        .route_layer(middleware::from_fn_with_state(
            sessions,
            oteryn_web::session::middleware,
        ))
        .layer(axum::extract::DefaultBodyLimit::max(FORM_LIMIT))
        .layer(middleware::from_fn(private_headers))
        .with_state(Reports::new(pool, policy))
}

/// Only the exact value `true` enables reporting. Invalid policy values deny routes.
pub fn configured_router(pool: PgPool) -> Router {
    let pending_limit =
        std::env::var("OTERYN_REPORTS_PENDING_LIMIT").map_or(5, |v| v.parse().unwrap_or(0));
    let unjustified_limit =
        std::env::var("OTERYN_REPORTS_UNJUSTIFIED_LIMIT").map_or(3, |v| v.parse().unwrap_or(0));
    router(
        pool,
        Policy {
            enabled: std::env::var("OTERYN_REPORTS_ENABLED").as_deref() == Ok("true"),
            pending_limit,
            unjustified_limit,
        },
    )
}

#[derive(Clone, Copy)]
pub(crate) struct Locale(pub(super) &'static str);
impl From<oteryn_notify::Locale> for Locale {
    fn from(locale: oteryn_notify::Locale) -> Self {
        match locale {
            oteryn_notify::Locale::Pl => Self("pl"),
            oteryn_notify::Locale::En => Self("en"),
        }
    }
}
impl Locale {
    fn parse(lang: &str) -> Result<Self, StatusCode> {
        match lang {
            "pl" => Ok(Self("pl")),
            "en" => Ok(Self("en")),
            _ => Err(StatusCode::NOT_FOUND),
        }
    }
    pub(crate) fn text(self, key: &str) -> String {
        let source = if self.0 == "pl" {
            include_str!("pl.ftl")
        } else {
            include_str!("en.ftl")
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
            .map(|p| bundle.format_pattern(p, None, &mut vec![]).into_owned())
            .unwrap_or_default()
    }
}

pub(super) fn moderation_notice(lang: &str, status: &str, outcome: &str) -> String {
    let status = Locale::parse(lang).unwrap_or(Locale("en")).text(status);
    let outcome = outcome.trim();
    if outcome.is_empty() {
        status
    } else {
        format!("{status}\n{outcome}")
    }
}

#[cfg(test)]
#[test]
fn moderation_notices_use_the_report_owners_language() {
    assert_eq!(
        moderation_notice("pl", "rejected", "  Brak podstaw  "),
        "Odrzucone\nBrak podstaw"
    );
    assert_eq!(moderation_notice("en", "reviewing", ""), "Under review");
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct Input {
    request_key: String,
    report_type: String,
    category: String,
    target_reference: String,
    evidence_summary: Option<String>,
}
#[derive(Clone, Deserialize, Serialize)]
struct Flash {
    input: Input,
    error: String,
}
const FLASH_KEY: &str = "support.reports.flash";
const FLASH: SessionKey<Option<Flash>> = SessionKey::new(FLASH_KEY);

#[derive(Template)]
#[template(
    source = r#"<!doctype html><html lang="{{ locale.0 }}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{{ self.text("title") }} · Oteryn</title><link rel="stylesheet" href="/static/css/tokens.css"><link rel="stylesheet" href="/static/css/components.css"></head>
<body class="op-theme"><main class="op-stack"><h1>{{ self.text("title") }}</h1>
<nav class="op-row" aria-label="{{ self.text("navigation") }}"><a class="op-button op-button--secondary" href="/{{ locale.0 }}/support/reports">{{ self.text("history") }}</a><a class="op-button" href="/{{ locale.0 }}/support/reports/create">{{ self.text("new") }}</a></nav>
{% if !error.is_empty() %}<p class="op-alert op-alert--danger" role="alert">{{ self.text(error) }}</p>{% endif %}
{% if form %}<form class="op-panel op-stack" method="post" action="/{{ locale.0 }}/support/reports">
<input type="hidden" name="_csrf" value="{{ csrf }}"><input type="hidden" name="request_key" value="{{ input.request_key }}">
<div class="op-field"><label for="report_type">{{ self.text("type") }}</label><select class="op-input" id="report_type" name="report_type" required>{% for kind in kinds %}<option value="{{ kind }}" {% if input.report_type == *kind %}selected{% endif %}>{{ self.text(kind) }}</option>{% endfor %}</select></div>
<div class="op-field"><label for="category">{{ self.text("category") }}</label><select class="op-input" id="category" name="category" aria-describedby="category-help" required>{% for kind in kinds %}<optgroup label="{{ self.text(kind) }}">{% for category in self.categories(kind) %}<option value="{{ category }}" {% if input.category == *category && input.report_type == *kind %}selected{% endif %}>{{ self.text(category) }}</option>{% endfor %}</optgroup>{% endfor %}</select><p id="category-help" class="op-hint">{{ self.text("category-help") }}</p></div>
<div class="op-field"><label for="target_reference">{{ self.text("target") }}</label><input class="op-input" id="target_reference" name="target_reference" maxlength="160" required value="{{ input.target_reference }}"></div>
<div class="op-field"><label for="evidence_summary">{{ self.text("evidence") }}</label><textarea class="op-input" id="evidence_summary" name="evidence_summary" maxlength="4000" rows="8">{{ input.evidence_summary.as_deref().unwrap_or_default() }}</textarea></div>
<button class="op-button" type="submit">{{ self.text("submit") }}</button></form>{% else %}
{% if reports.is_empty() %}<p class="op-empty">{{ self.text("empty") }}</p>{% endif %}
{% for report in reports %}<article class="op-panel op-stack"><h2><a href="/{{ locale.0 }}/support/reports/{{ report.id }}">{{ report.target_reference }}</a></h2><p>{{ self.text(&report.report_type) }} · {{ self.text(&report.category) }}</p><p>{{ self.text("status") }}: {{ self.status_text(report) }}</p><p>{{ self.text("date") }}: {{ report.created_at.date() }}</p>
{% if report.report_type == "atlas" %}<p>{{ self.text("map-publication") }}: {% if let Some(publication) = report.world_version_id %}{{ publication }}{% else %}{{ self.text("unknown-publication") }}{% endif %}</p>{% endif %}
{% if detail %}<p>{{ report.evidence_summary.as_deref().unwrap_or_default() }}</p>{% endif %}
{% if detail || report.report_type == "atlas" %}{% if let Some(outcome) = report.public_outcome %}{% if detail %}<h3>{{ self.text("outcome") }}</h3>{% else %}<p><strong>{{ self.text("outcome") }}</strong></p>{% endif %}<p>{{ outcome }}</p>{% endif %}{% endif %}
{% if detail && matches!(report.status.as_str(), "actioned" | "rejected" | "closed") %}
<p>{{ self.text("sanctions-handoff") }} <a href="/{{ locale.0 }}/account/sanctions">{{ self.text("sanctions-title") }}</a></p>
{% endif %}</article>{% endfor %}
{% if !detail && (page > 1 || has_next) %}<nav class="op-row" aria-label="{{ self.text("pagination") }}">{% if page > 1 %}<a class="op-button op-button--secondary" href="?page={{ page - 1 }}">{{ self.text("previous") }}</a>{% endif %}{% if has_next %}<a class="op-button op-button--secondary" href="?page={{ page + 1 }}">{{ self.text("next") }}</a>{% endif %}</nav>{% endif %}
{% endif %}</main></body></html>"#,
    ext = "html"
)]
struct Page {
    locale: Locale,
    kinds: &'static [&'static str],
    csrf: String,
    input: Input,
    error: String,
    reports: Vec<Report>,
    form: bool,
    detail: bool,
    page: u32,
    has_next: bool,
}
impl Page {
    fn new(locale: Locale) -> Self {
        Self {
            locale,
            kinds: TYPES,
            csrf: String::new(),
            input: Input::default(),
            error: String::new(),
            reports: vec![],
            form: false,
            detail: false,
            page: 1,
            has_next: false,
        }
    }
    fn text(&self, key: &str) -> String {
        self.locale.text(key)
    }
    fn status_text(&self, report: &Report) -> String {
        self.text(status_key(&report.report_type, &report.status))
    }
    fn categories(&self, kind: &str) -> &'static [&'static str] {
        categories(kind)
    }
    fn render(&self) -> Result<Response, StatusCode> {
        self.render_html()
            .map(axum::response::Html)
            .map(IntoResponse::into_response)
    }
    fn render_html(&self) -> Result<String, StatusCode> {
        Template::render(self).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }
}
fn redirect(location: &str) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
}

struct Rejection(Box<Response>);

impl Rejection {
    fn new(response: impl IntoResponse) -> Self {
        Self(Box::new(response.into_response()))
    }
}

impl IntoResponse for Rejection {
    fn into_response(self) -> Response {
        *self.0
    }
}

async fn owner(session: &BrowserSession, locale: Locale) -> Result<AccountId, Rejection> {
    session
        .account_id()
        .await
        .ok_or_else(|| Rejection::new(redirect(&format!("/{}/login", locale.0))))
}
fn status(error: Error) -> StatusCode {
    match error {
        Error::Disabled | Error::NotFound => StatusCode::NOT_FOUND,
        Error::Invalid => StatusCode::UNPROCESSABLE_ENTITY,
        Error::Forbidden | Error::UnjustifiedLimit => StatusCode::FORBIDDEN,
        Error::PendingLimit | Error::Conflict => StatusCode::CONFLICT,
        Error::RateLimited => StatusCode::TOO_MANY_REQUESTS,
        Error::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}
#[derive(Deserialize)]
struct Paging {
    #[serde(default = "first_page")]
    page: u32,
}
fn first_page() -> u32 {
    1
}
async fn index(
    State(service): State<Reports>,
    Path(lang): Path<String>,
    Extension(session): Extension<BrowserSession>,
    Query(paging): Query<Paging>,
) -> Result<Response, Rejection> {
    let locale = Locale::parse(&lang).map_err(Rejection::new)?;
    let owner = owner(&session, locale).await?;
    let mut page = Page::new(locale);
    page.page = paging.page;
    (page.reports, page.has_next) = service
        .history_page(owner, paging.page)
        .await
        .map_err(|e| Rejection::new(status(e)))?;
    page.render().map_err(Rejection::new)
}
async fn create(
    State(service): State<Reports>,
    Path(lang): Path<String>,
    Extension(session): Extension<BrowserSession>,
) -> Result<Response, Rejection> {
    let locale = Locale::parse(&lang).map_err(Rejection::new)?;
    let owner = owner(&session, locale).await?;
    service
        .list(owner, 1)
        .await
        .map_err(|e| Rejection::new(status(e)))?;
    let mut page = Page::new(locale);
    page.form = true;
    page.csrf = session
        .csrf_token()
        .await
        .map_err(|_| Rejection::new(StatusCode::INTERNAL_SERVER_ERROR))?;
    if let Some(flash) = session
        .get(FLASH)
        .await
        .map_err(|_| Rejection::new(StatusCode::INTERNAL_SERVER_ERROR))?
        .flatten()
    {
        page.input = flash.input;
        page.error = flash.error;
    } else {
        page.input.request_key = oteryn_core::new_id().to_string();
        page.input.report_type = "player".to_owned();
        page.input.category = "harassment".to_owned();
    }
    page.render().map_err(Rejection::new)
}
async fn store(
    State(service): State<Reports>,
    Path(lang): Path<String>,
    Extension(session): Extension<BrowserSession>,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
    input: Result<Form<Input>, axum::extract::rejection::FormRejection>,
) -> Result<Response, Rejection> {
    let locale = Locale::parse(&lang).map_err(Rejection::new)?;
    let owner = owner(&session, locale).await?;
    let Form(input) = input.map_err(Rejection::new)?;
    let request_key = input.request_key.parse().unwrap_or(Uuid::nil());
    let result = {
        service
            .submit(
                owner,
                Submission {
                    request_key,
                    report_type: input.report_type.clone(),
                    category: input.category.clone(),
                    target_reference: input.target_reference.clone(),
                    evidence_summary: input.evidence_summary.clone(),
                },
            )
            .await
    };
    match result {
        Ok(report) => {
            sqlx::query("UPDATE web_sessions SET data=data-'support.reports.flash' WHERE id_hash=$1 AND data #>> '{support.reports.flash,input,request_key}'=$2")
                .bind(session.identity_hash().await)
                .bind(&input.request_key)
                .execute(&service.pool)
                .await
                .map_err(|_| Rejection::new(StatusCode::SERVICE_UNAVAILABLE))?;
            Ok(redirect(&format!(
                "/{}/support/reports/{}",
                locale.0, report.id
            )))
        }
        Err(Error::RateLimited) => {
            let chrome = chrome.map_or_else(
                || {
                    oteryn_ui::Registry::default().chrome(
                        locale.0,
                        &format!("/{}/support/reports", locale.0),
                        oteryn_ui::Account::Anonymous,
                    )
                },
                |Extension(chrome)| chrome,
            );
            let message = locale.text("rate-limited");
            let mut response =
                oteryn_ui::error_with_message(&chrome, StatusCode::TOO_MANY_REQUESTS, &message);
            response
                .extensions_mut()
                .insert(oteryn_ui::RefusalMessage(message));
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, header::HeaderValue::from_static("60"));
            Ok(response)
        }
        Err(error @ (Error::Invalid | Error::PendingLimit | Error::UnjustifiedLimit)) => {
            let key = match error {
                Error::PendingLimit => "pending-limit",
                Error::UnjustifiedLimit => "unjustified-limit",
                _ => "invalid",
            };
            // Invalid oversized input must never become unbounded session data.
            let mut input = input;
            let bounded =
                |text: &str, limit| text.chars().filter(|&ch| ch != '\0').take(limit).collect();
            input.target_reference = bounded(&input.target_reference, MAX_TARGET_CHARS);
            input.evidence_summary = input
                .evidence_summary
                .map(|s| bounded(&s, MAX_EVIDENCE_CHARS));
            input.report_type = bounded(&input.report_type, 16);
            input.category = bounded(&input.category, 32);
            // The hidden key must remain usable when the owner retries the saved form.
            input.request_key = if request_key.is_nil() {
                oteryn_core::new_id().to_string()
            } else {
                request_key.to_string()
            };
            crate::form_draft::save(
                &service.pool,
                &session,
                owner,
                FLASH_KEY,
                Flash {
                    input,
                    error: key.to_owned(),
                },
            )
            .await
            .map_err(|_| Rejection::new(StatusCode::INTERNAL_SERVER_ERROR))?;
            Ok(redirect(&format!("/{}/support/reports/create", locale.0)))
        }
        Err(e) => Err(Rejection::new(status(e))),
    }
}
async fn show(
    State(service): State<Reports>,
    Path((lang, id)): Path<(String, String)>,
    Extension(session): Extension<BrowserSession>,
) -> Result<Response, Rejection> {
    let locale = Locale::parse(&lang).map_err(Rejection::new)?;
    let owner = owner(&session, locale).await?;
    let id = id
        .parse()
        .map_err(|_| Rejection::new(StatusCode::NOT_FOUND))?;
    let mut page = Page::new(locale);
    page.detail = true;
    page.reports = vec![
        service
            .get(owner, id)
            .await
            .map_err(|e| Rejection::new(status(e)))?,
    ];
    page.render().map_err(Rejection::new)
}
async fn private_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    for (name, value) in [
        (header::CACHE_CONTROL, "private, no-store"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "same-origin"),
        (
            header::STRICT_TRANSPORT_SECURITY,
            "max-age=63072000; includeSubDomains",
        ),
    ] {
        response
            .headers_mut()
            .insert(name, axum::http::HeaderValue::from_static(value));
    }
    response
}
