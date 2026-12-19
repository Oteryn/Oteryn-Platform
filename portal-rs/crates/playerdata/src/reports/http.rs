//! Browser-only adapters. Account IDs are resolved from server-side sessions.
use super::*;
use crate::quota::Action;
use axum::{
    Extension, Form, Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use oteryn_web::session::{BrowserSession, SessionKey};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    #[serde(default = "previous_week")]
    week: i64,
    format: Option<String>,
    dataset: Option<String>,
}
/// Header navigation selects the most recent closed UTC week without inventing data.
fn previous_week() -> i64 {
    let at = time::OffsetDateTime::now_utc();
    at.unix_timestamp().div_euclid(86400) * 86400
        - (i64::from(at.weekday().number_days_from_monday()) + 7) * 86400
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteForm {
    #[serde(rename = "_csrf", alias = "csrf")]
    csrf: String,
    revision: Option<i64>,
    body: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreferenceForm {
    #[serde(rename = "_csrf", alias = "csrf")]
    csrf: String,
    revision: Option<i64>,
    enabled: Option<String>,
    week: Option<i64>,
}

fn status(error: Error) -> StatusCode {
    match error {
        Error::Disabled => StatusCode::SERVICE_UNAVAILABLE,
        Error::Denied => StatusCode::NOT_FOUND,
        Error::Conflict => StatusCode::CONFLICT,
        Error::Invalid => StatusCode::UNPROCESSABLE_ENTITY,
        Error::Unavailable | Error::UnconfirmedHandoff => StatusCode::SERVICE_UNAVAILABLE,
    }
}
fn cookie(headers: &HeaderMap) -> Option<&str> {
    let mut found = None;
    for header in headers.get_all(header::COOKIE) {
        for part in header.to_str().ok()?.split(';') {
            if let Some(("__Host-oteryn_session", value)) = part.trim().split_once('=') {
                if found.is_some() {
                    return None;
                }
                found = Some(value);
            }
        }
    }
    found.filter(|v| {
        v.len() == 64
            && v.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
async fn actor(
    service: &Reports,
    headers: &HeaderMap,
) -> std::result::Result<(Uuid, String), StatusCode> {
    service.enabled().map_err(status)?;
    browser_actor(service, headers).await
}

async fn browser_actor(
    service: &Reports,
    headers: &HeaderMap,
) -> std::result::Result<(Uuid, String), StatusCode> {
    let token = cookie(headers).ok_or(StatusCode::FORBIDDEN)?;
    sqlx::query_as("SELECT a.id,s.csrf_token FROM web_sessions s JOIN accounts a ON a.id=s.account_id WHERE s.id_hash=$1 AND s.idle_expires_at>now() AND s.absolute_expires_at>now() AND a.status='active' AND a.email_verified_at IS NOT NULL")
        .bind(Sha256::digest(token.as_bytes()).to_vec()).fetch_optional(&service.pool).await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?.ok_or(StatusCode::FORBIDDEN)
}
fn csrf(expected: &str, received: &str) -> std::result::Result<(), StatusCode> {
    if expected.len() < 32 || !bool::from(expected.as_bytes().ct_eq(received.as_bytes())) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}
fn now() -> std::result::Result<i64, StatusCode> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}
const LOGIN_RETURN: SessionKey<Option<String>> =
    SessionKey::new(oteryn_identity::login::RETURN_KEY);

fn report_path(locale: Locale, week: i64) -> String {
    format!("/{}/account/journal/reports?week={week}", locale.code())
}

async fn report(
    State(service): State<Reports>,
    Path(lang): Path<String>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    Query(query): Query<Selection>,
) -> std::result::Result<Response, StatusCode> {
    let locale = Locale::parse(&lang).map_err(status)?;
    let format = query.format.as_deref().unwrap_or("html");
    let dataset = query.dataset.as_deref().unwrap_or("sessions");
    if !matches!(
        (format, dataset),
        ("html", "sessions") | ("json" | "csv", "sessions" | "drops")
    ) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let clock = now()?;
    Week::closed(query.week, clock).map_err(status)?;
    let html = format == "html";
    if !html {
        service.enabled().map_err(status)?;
    }
    let (account, token) = match browser_actor(&service, &headers).await {
        Ok(actor) => actor,
        Err(StatusCode::FORBIDDEN)
            if html && service.flags.enabled && session.account_id().await.is_none() =>
        {
            let target = report_path(locale, query.week);
            session
                .set(LOGIN_RETURN, &Some(target))
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            return Ok(Redirect::to(&format!("/{}/login", locale.code())).into_response());
        }
        Err(StatusCode::FORBIDDEN) if !service.flags.enabled => {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        Err(error) => return Err(error),
    };
    let preference = if html {
        let state = service.email_state(account).await.map_err(status)?;
        let delivery = weekly::delivery_message(&service.pool, account, query.week, locale)
            .await
            .map_err(status)?;
        render::email_settings(
            locale,
            query.week,
            &token,
            &state,
            service.can_opt_in().await.map_err(status)?,
            delivery,
        )
        .map_err(status)?
    } else {
        String::new()
    };
    let report = match service.weekly(account, query.week, clock).await {
        Ok(report) => report,
        Err(error) if html => {
            return Ok(report_page(
                locale,
                status(error),
                render::unavailable(locale, query.week, &preference).map_err(status)?,
                &format!("?week={}", query.week),
            ));
        }
        Err(error) => return Err(status(error)),
    };
    match (format, dataset) {
        ("html", "sessions") => Ok(report_page(
            locale,
            StatusCode::OK,
            render::weekly(locale, &report, &preference).map_err(status)?,
            &format!("?week={}", report.week.start),
        )),
        ("json", "sessions" | "drops") => Ok((
            [(
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"journal.json\"",
            )],
            Json(report),
        )
            .into_response()),
        ("csv", dataset @ ("sessions" | "drops")) => Ok((
            [
                (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
                (
                    header::CONTENT_DISPOSITION,
                    if dataset == "drops" {
                        "attachment; filename=\"drops.csv\""
                    } else {
                        "attachment; filename=\"sessions.csv\""
                    },
                ),
            ],
            csv(&report, dataset == "drops"),
        )
            .into_response()),
        _ => Err(StatusCode::UNPROCESSABLE_ENTITY),
    }
}
async fn note(
    State(service): State<Reports>,
    Path(lang): Path<String>,
    headers: HeaderMap,
    Query(target): Query<Target>,
) -> std::result::Result<Response, StatusCode> {
    let (account, token) = actor(&service, &headers).await?;
    let locale = Locale::parse(&lang).map_err(status)?;
    let selection = format!("/notes?kind={}&id={}", target.kind(), target.id);
    let (revision, body) = service.note_editor(account, target).await.map_err(status)?;
    let html = render::note(
        locale,
        &token,
        revision,
        body.as_deref().unwrap_or_default(),
    )
    .map_err(status)?;
    Ok(report_page(locale, StatusCode::OK, html, &selection))
}
async fn save_note(
    State(service): State<Reports>,
    Path(lang): Path<String>,
    headers: HeaderMap,
    Query(target): Query<Target>,
    Form(form): Form<NoteForm>,
) -> std::result::Result<Response, StatusCode> {
    Locale::parse(&lang).map_err(status)?;
    let (account, token) = actor(&service, &headers).await?;
    csrf(&token, &form.csrf)?;
    let hash = Sha256::digest(cookie(&headers).ok_or(StatusCode::FORBIDDEN)?.as_bytes());
    service
        .save_note_with_session(
            account,
            target,
            form.revision.ok_or(StatusCode::UNPROCESSABLE_ENTITY)?,
            &form.body.replace("\r\n", "\n"),
            Some(&hash),
        )
        .await
        .map_err(status)?;
    Ok(saved(&headers, || {
        format!(
            "/{lang}/account/journal/reports/notes?kind={}&id={}",
            target.kind(),
            target.id
        )
    }))
}
async fn preference(
    State(service): State<Reports>,
    Path(lang): Path<String>,
    headers: HeaderMap,
    Query(query): Query<NoteWeek>,
    Form(form): Form<PreferenceForm>,
) -> std::result::Result<Response, StatusCode> {
    let locale = Locale::parse(&lang).map_err(status)?;
    let (account, token) = browser_actor(&service, &headers).await?;
    csrf(&token, &form.csrf)?;
    let hash = Sha256::digest(cookie(&headers).ok_or(StatusCode::FORBIDDEN)?.as_bytes());
    if form.enabled.as_deref().is_some_and(|v| v != "true") {
        return preference_error(locale);
    }
    let week = form.week.unwrap_or(query.week);
    Week::closed(week, now()?).map_err(status)?;
    service
        .email_preference_with_session(
            account,
            form.revision.ok_or(StatusCode::UNPROCESSABLE_ENTITY)?,
            form.enabled.is_some(),
            Some(&hash),
        )
        .await
        .map_err(status)?;
    Ok(match form.week {
        Some(_) => Redirect::to(&report_path(locale, week)).into_response(),
        None => saved(&headers, || report_path(locale, week)),
    })
}

fn saved(headers: &HeaderMap, location: impl FnOnce() -> String) -> Response {
    if headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/html"))
    {
        Redirect::to(&location()).into_response()
    } else {
        StatusCode::NO_CONTENT.into_response()
    }
}
async fn notes_export(
    State(service): State<Reports>,
    Path(lang): Path<String>,
    headers: HeaderMap,
) -> std::result::Result<Response, StatusCode> {
    Locale::parse(&lang).map_err(status)?;
    let (account, _) = actor(&service, &headers).await?;
    let notes = service.export_notes(account).await.map_err(status)?;
    Ok((
        [(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"journal-notes.json\"",
        )],
        Json(notes),
    )
        .into_response())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteWeek {
    #[serde(default = "previous_week")]
    week: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteExport {
    id: Option<Uuid>,
    format: Option<String>,
}

async fn weekly_note(
    State(service): State<Reports>,
    Path(lang): Path<String>,
    headers: HeaderMap,
    Query(query): Query<NoteWeek>,
) -> std::result::Result<Response, StatusCode> {
    let locale = Locale::parse(&lang).map_err(status)?;
    let (account, token) = browser_actor(&service, &headers).await?;
    let clock = now()?;
    let week = Week::closed(query.week, clock).map_err(status)?;
    let (revision, body) = service.weekly_note(account, week).await.map_err(status)?;
    let reports_available = service.flags.enabled && Week::new(week.start, clock).is_ok();
    let html = render::weekly_note(
        locale,
        week,
        clock,
        &token,
        (revision, body.as_deref().unwrap_or_default()),
        reports_available,
        false,
    )
    .map_err(status)?;
    Ok(weekly_note_response(
        locale,
        week,
        StatusCode::OK,
        html,
        reports_available,
    ))
}

fn weekly_note_response(
    locale: Locale,
    week: Week,
    status: StatusCode,
    html: String,
    reports_available: bool,
) -> Response {
    let mut response = report_page(
        locale,
        status,
        html,
        &format!("/weekly-note?week={}", week.start),
    );
    if !reports_available {
        response
            .extensions_mut()
            .insert(oteryn_web::chrome::HiddenNavigationSection("reports"));
    }
    response
}

/// The shared footer needs the page's validated selection in the alternate locale.
fn report_page(locale: Locale, status: StatusCode, html: String, suffix: &str) -> Response {
    let mut response = (status, Html(html)).into_response();
    response
        .extensions_mut()
        .insert(oteryn_web::chrome::AlternateUrl::localized(
            locale.code(),
            "/account/journal/reports",
            suffix,
        ));
    response
}

async fn save_weekly_note(
    State(service): State<Reports>,
    Path(lang): Path<String>,
    (Extension(session), headers): (Extension<BrowserSession>, HeaderMap),
    Query(query): Query<NoteWeek>,
    Form(form): Form<NoteForm>,
) -> std::result::Result<Response, StatusCode> {
    let locale = Locale::parse(&lang).map_err(status)?;
    let (account, token) = browser_actor(&service, &headers).await?;
    csrf(&token, &form.csrf)?;
    let hash = Sha256::digest(cookie(&headers).ok_or(StatusCode::FORBIDDEN)?.as_bytes());
    let clock = now()?;
    let week = Week::closed(query.week, clock).map_err(status)?;
    Action::WeeklyNoteSave
        .charge(&service.pool, account, &session)
        .await?;
    let revision = form.revision.ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let body = form.body.replace("\r\n", "\n");
    if let Err(error) = service
        .save_weekly_note_with_session(account, week, revision, &body, Some(&hash))
        .await
    {
        if error == Error::Invalid {
            let reports_available = service.flags.enabled && Week::new(week.start, clock).is_ok();
            let html = render::weekly_note(
                locale,
                week,
                clock,
                &token,
                (revision, &body),
                reports_available,
                true,
            )
            .map_err(status)?;
            return Ok(weekly_note_response(
                locale,
                week,
                StatusCode::UNPROCESSABLE_ENTITY,
                html,
                reports_available,
            ));
        }
        return Err(status(error));
    }
    Ok(Redirect::to(&format!(
        "/{}/account/journal/reports/weekly-note?week={}",
        locale.code(),
        week.start
    ))
    .into_response())
}

async fn weekly_note_export(
    State(service): State<Reports>,
    Path(lang): Path<String>,
    (Extension(session), headers): (Extension<BrowserSession>, HeaderMap),
    Query(query): Query<NoteExport>,
) -> std::result::Result<Response, StatusCode> {
    Locale::parse(&lang).map_err(status)?;
    let (account, _) = browser_actor(&service, &headers).await?;
    if query
        .format
        .as_deref()
        .is_some_and(|format| format != "json")
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    Action::WeeklyNoteExport
        .charge(&service.pool, account, &session)
        .await?;
    Ok((
        [(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"weekly-journal-notes.json\"",
        )],
        Json(
            service
                .export_weekly_notes(account, query.id)
                .await
                .map_err(status)?,
        ),
    )
        .into_response())
}

/// Applies even to extractor failures, preventing accidental caching of errors.
async fn private(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(header::CONTENT_SECURITY_POLICY,HeaderValue::from_static("default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"));
    response
}
pub fn router(service: Reports) -> Router {
    let mut sessions = oteryn_web::session::SessionLayer::new(service.pool.clone());
    sessions.csrf.trusted_origins = std::env::var("OTERYN_PUBLIC_ORIGIN")
        .ok()
        .into_iter()
        .collect();
    Router::new()
        .route("/{locale}/account/journal/reports", get(report))
        .route(
            "/{locale}/account/journal/reports/notes",
            get(note).post(save_note),
        )
        .route(
            "/{locale}/account/journal/reports/notes/export",
            get(notes_export),
        )
        .route("/{locale}/account/journal/reports/email", post(preference))
        .route(
            "/{locale}/account/journal/reports/weekly-note",
            // URL encoding can use nine bytes per UTF-16 code unit in the textarea.
            get(weekly_note)
                .post(save_weekly_note)
                .layer(DefaultBodyLimit::max(36 * 1024)),
        )
        .route(
            "/{locale}/account/journal/reports/weekly-note/export",
            get(weekly_note_export),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            sessions,
            oteryn_web::session::middleware,
        ))
        .layer(DefaultBodyLimit::max(16384))
        .layer(axum::middleware::from_fn(private))
        .with_state(service)
}
pub fn configured_router(pool: PgPool) -> Router {
    configured_router_from(pool, |key| std::env::var(key).ok())
}

pub(super) fn configured_router_from(pool: PgPool, get: impl Fn(&str) -> Option<String>) -> Router {
    let flags = Flags::from_lookup(&get);
    router(Reports::with_session_source(pool, flags, get))
}

fn preference_error(locale: Locale) -> std::result::Result<Response, StatusCode> {
    let message = render::message(locale, "invalid-preference").map_err(status)?;
    Ok((StatusCode::UNPROCESSABLE_ENTITY, message).into_response())
}

#[cfg(test)]
mod navigation_tests {
    use super::*;
    #[test]
    fn missing_week_selects_a_closed_monday_and_bad_input_stays_refused()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let selection =
            Query::<Selection>::try_from_uri(&"/en/account/journal/reports".parse()?)?.0;
        let start = time::OffsetDateTime::from_unix_timestamp(selection.week)?;
        assert_eq!(start.weekday(), time::Weekday::Monday);
        assert_eq!(start.time(), time::Time::MIDNIGHT);
        assert!(selection.week + 7 * 86400 <= time::OffsetDateTime::now_utc().unix_timestamp());
        assert!(
            Query::<Selection>::try_from_uri(&"/en/account/journal/reports?week=invalid".parse()?)
                .is_err()
        );
        assert!(
            Query::<Selection>::try_from_uri(&"/en/account/journal/reports?unknown=value".parse()?)
                .is_err()
        );
        Ok(())
    }
}
