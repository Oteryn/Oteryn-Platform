//! Private SSR composition. No game-wide revocation capability is available.
use super::{Error, Flags, Logins, UnavailableAuthority};
use askama::Template;
use axum::{
    Extension, Json, Router,
    extract::{RawQuery, Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{Html, IntoResponse, Response},
    routing::get,
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_web::{
    Language,
    session::{self, BrowserSession, SessionLayer},
};
use sqlx::PgPool;
use std::sync::Arc;

pub fn configured_router(pool: PgPool) -> Router {
    let enabled = |name| std::env::var(name).is_ok_and(|v| v == "true");
    let service = Logins {
        pool: pool.clone(),
        flags: Flags {
            progress_ingest_enabled: false,
            progress_read_enabled: enabled("OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED"),
            game_login_history_enabled: enabled("OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED"),
        },
        // T72's ownership and watermark-baseline adapter, only for a configured
        // G-11 source; journal telemetry alone is never authority.
        authority: match std::env::var(crate::journal::PROGRESS_SOURCE) {
            Ok(source) if !source.is_empty() => {
                Arc::new(crate::authority::JournalLoginAuthority { source })
            }
            _ => Arc::new(UnavailableAuthority),
        },
    };
    let mut layer = SessionLayer::new(pool);
    layer.csrf.trusted_origins = std::env::var("OTERYN_PUBLIC_ORIGIN")
        .ok()
        .into_iter()
        .collect();
    router(service, layer)
}
pub fn router(service: Logins, layer: SessionLayer) -> Router {
    let actions = ActionLinks {
        sessions: std::env::var("OTERYN_ACCOUNT_SESSIONS").as_deref() == Ok("true"),
        password: oteryn_identity::navigation::sudo_enabled(),
    };
    let mut routes = Router::new();
    for prefix in ["", "/pl", "/en"] {
        routes = routes.route(&format!("{prefix}/account/game-logins"), get(show));
    }
    let routes = routes
        .route_layer(axum::middleware::from_fn_with_state(
            layer,
            session::middleware,
        ))
        .with_state(service)
        .layer(Extension(actions));
    oteryn_web::ratelimit::finish_routes(routes).layer(axum::middleware::from_fn(private_policy))
}
async fn private_policy(request: Request, next: Next) -> Response {
    private(next.run(request).await)
}
fn private(response: impl IntoResponse) -> Response {
    let mut response = response.into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    response
}
#[derive(Clone, Copy)]
struct ActionLinks {
    sessions: bool,
    password: bool,
}

#[derive(Template)]
#[template(
    source = "<!doctype html><html lang=\"{{ lang }}\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{{ title }}</title></head><body><main><h1>{{ title }}</h1><p>{{ status }}</p><ol>{% for entry in entries %}<li><p>{{ entry }}</p></li>{% endfor %}</ol><details><summary>{{ not_me }}</summary><p>{{ security }}</p>{% if actions.sessions %}<p><a href=\"/{{ lang }}/account/sessions\">{{ sessions }}</a></p>{% endif %}{% if actions.password %}<p><a href=\"/{{ lang }}/password/change\">{{ password }}</a></p>{% endif %}</details></main></body></html>",
    ext = "html"
)]
struct Page {
    lang: &'static str,
    title: String,
    status: String,
    entries: Vec<String>,
    not_me: String,
    security: String,
    actions: ActionLinks,
    sessions: String,
    password: String,
}
fn text(language: Language, key: &str) -> Result<String, StatusCode> {
    let source = if language == Language::En {
        include_str!("../logins_en.ftl")
    } else {
        include_str!("../logins_pl.ftl")
    };
    let resource =
        FluentResource::try_new(source.into()).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let locale = language
        .code()
        .parse::<unic_langid::LanguageIdentifier>()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut bundle = FluentBundle::new(vec![locale]);
    bundle
        .add_resource(resource)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let pattern = bundle
        .get_message(key)
        .and_then(|m| m.value())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(bundle
        .format_pattern(pattern, None, &mut Vec::new())
        .into_owned())
}
fn date(ms: i64) -> Result<String, StatusCode> {
    sqlx::types::time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .map(|value| value.to_string())
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}
async fn show(
    State(service): State<Logins>,
    Extension(language): Extension<Language>,
    Extension(actions): Extension<ActionLinks>,
    session: Option<Extension<BrowserSession>>,
    RawQuery(query): RawQuery,
) -> Response {
    let Some(Extension(session)) = session else {
        return private(StatusCode::FORBIDDEN);
    };
    let Some(actor) = session.account_id().await else {
        return private(StatusCode::FORBIDDEN);
    };
    let entries = match service.history(actor).await {
        Ok(entries) => entries,
        Err(Error::Denied) => return private(StatusCode::FORBIDDEN),
        Err(_) => return private(StatusCode::SERVICE_UNAVAILABLE),
    };
    if query.as_deref() == Some("view=latest") {
        return private(Json(
            serde_json::json!({"entered_at": latest_fresh(&entries)}),
        ));
    }
    let result = (|| {
        let mut lines = Vec::new();
        let mut stale = false;
        for entry in entries {
            stale |= entry.stale;
            let continuity = if entry.left_at.is_some() {
                "logins-closed"
            } else {
                "logins-unknown"
            };
            let entered = date(entry.entered_at)?;
            let left = entry
                .left_at
                .map(date)
                .transpose()?
                .unwrap_or(text(language, continuity)?);
            let character = entry
                .character
                .map_or(text(language, "logins-account")?, |id| id.to_string());
            lines.push(format!(
                "{}: {}. {}: {}. {}: {}",
                text(language, "logins-character")?,
                character,
                text(language, "logins-entered")?,
                entered,
                text(language, "logins-exit")?,
                left
            ));
        }
        let page = Page {
            lang: language.code(),
            title: text(language, "logins-title")?,
            status: text(
                language,
                if stale {
                    "logins-stale"
                } else if lines.is_empty() {
                    "logins-empty"
                } else {
                    "logins-retention"
                },
            )?,
            entries: lines,
            not_me: text(language, "logins-not-me")?,
            security: text(language, "logins-security")?,
            actions,
            sessions: text(language, "logins-sessions")?,
            password: text(language, "logins-password")?,
        };
        page.render()
            .map(Html)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    })();
    match result {
        Ok(html) => private(html),
        Err(status) => private(status),
    }
}

// History is ordered newest first. If that event is stale, the latest login is unknown.
fn latest_fresh(entries: &[super::Entry]) -> Option<i64> {
    entries
        .first()
        .filter(|entry| !entry.stale)
        .map(|entry| entry.entered_at)
}

#[cfg(test)]
#[path = "web_tests.rs"]
mod web_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_summary_requires_a_current_newest_entry() {
        let entry = |entered_at, stale| crate::logins::Entry {
            login_event_id: uuid::Uuid::now_v7(),
            character: None,
            entered_at,
            left_at: None,
            end_reason: None,
            stale,
        };
        assert_eq!(
            latest_fresh(&[entry(20, false), entry(10, false)]),
            Some(20)
        );
        assert_eq!(latest_fresh(&[entry(20, true), entry(10, false)]), None);
        assert_eq!(latest_fresh(&[]), None);
    }
}
