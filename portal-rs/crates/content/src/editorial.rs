//! Publication windows shared by editorial news and pages.
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

pub(crate) fn reason(value: &str) -> Result<&str, axum::http::StatusCode> {
    let value = value.trim();
    if !(1..=500).contains(&value.chars().count()) || value.chars().any(char::is_control) {
        return Err(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    }
    Ok(value)
}

pub(crate) fn redact(record: &mut serde_json::Value, keys: &[&str]) {
    if let Some(object) = record.as_object_mut() {
        for key in keys {
            object.remove(*key);
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("invalid publication window")]
pub(crate) struct InvalidWindow;

#[derive(Debug)]
pub(crate) struct Window {
    pub(crate) start: OffsetDateTime,
    pub(crate) end: Option<OffsetDateTime>,
}

impl Window {
    pub(crate) fn parse(start: &str, end: &str) -> Result<Self, InvalidWindow> {
        let start = timestamp(start)?;
        let end = (!end.is_empty()).then(|| timestamp(end)).transpose()?;
        if end.is_some_and(|end| start >= end) {
            return Err(InvalidWindow);
        }
        Ok(Self { start, end })
    }
}

fn timestamp(value: &str) -> Result<OffsetDateTime, InvalidWindow> {
    // Use explicit offsets so an operator's time is independent of server time zone
    // and daylight-saving changes. RFC 3339 uses -00:00 for an unknown offset.
    if value.ends_with("-00:00") || value.len() > 35 {
        return Err(InvalidWindow);
    }
    let parsed = OffsetDateTime::parse(value, &Rfc3339)
        .map_err(|_| InvalidWindow)?
        .checked_to_offset(UtcOffset::UTC)
        .filter(|timestamp| timestamp.year() > 0)
        .ok_or(InvalidWindow)?;
    // PostgreSQL stores microseconds. Compare the same precision we persist.
    parsed
        .replace_nanosecond(parsed.nanosecond() / 1_000 * 1_000)
        .map_err(|_| InvalidWindow)
}

pub(crate) fn format_timestamp(value: Option<OffsetDateTime>) -> String {
    value
        .and_then(|value| value.format(&Rfc3339).ok())
        .unwrap_or_default()
}

pub(crate) fn normalize_audit_timestamps(record: &mut serde_json::Value, keys: &[&str]) {
    for &key in keys {
        if let Some(value) = record[key].as_str()
            && let Ok(timestamp) = OffsetDateTime::parse(value, &Rfc3339)
            && let Some(utc) = timestamp.checked_to_offset(UtcOffset::UTC)
        {
            record[key] = serde_json::Value::String(format_timestamp(Some(utc)));
        }
    }
}

pub(crate) fn status(starts: bool, pending: bool, expired: bool, current: bool) -> &'static str {
    match (starts, pending, expired, current) {
        (false, ..) => "publication-draft",
        (_, _, true, _) => "publication-expired",
        (_, _, _, false) => "publication-review",
        (_, true, _, _) => "publication-queued",
        _ => "publication-live",
    }
}

pub(crate) fn staff_language(
    chrome: Option<&oteryn_ui::Chrome>,
    headers: &axum::http::HeaderMap,
) -> &'static str {
    let english = chrome.map_or_else(
        || {
            headers
                .get(axum::http::header::ACCEPT_LANGUAGE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|lang| lang.starts_with("en"))
        },
        |chrome| chrome.lang == "en",
    );
    if english { "en" } else { "pl" }
}

pub(crate) fn validation_error(
    lang: &str,
    status: axum::http::StatusCode,
) -> Option<axum::response::Response> {
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;
    let key = match status {
        StatusCode::BAD_REQUEST => "error-400-description",
        StatusCode::UNPROCESSABLE_ENTITY => "error-422-description",
        _ => return None,
    };
    let lang = if lang == "en" { "en" } else { "pl" };
    Some(
        (
            status,
            [(header::CONTENT_LANGUAGE, lang)],
            oteryn_ui::text(lang, key),
        )
            .into_response(),
    )
}

pub(crate) async fn localized_validation(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::header;

    let write = !request.method().is_safe();
    let requested = request.uri().query().and_then(|query| {
        query.split('&').find_map(|parameter| match parameter {
            "lang=en" => Some("en"),
            "lang=pl" => Some("pl"),
            _ => None,
        })
    });
    let lang = requested.unwrap_or_else(|| oteryn_ui::preferred_language(request.headers()));
    let mut response = next.run(request).await;
    if !write
        || response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| !value.as_bytes().starts_with(b"text/plain"))
    {
        return response;
    }
    let Some(localized) = validation_error(lang, response.status()) else {
        return response;
    };
    response.headers_mut().remove(header::CONTENT_LENGTH);
    response.headers_mut().extend(localized.headers().clone());
    *response.body_mut() = localized.into_body();
    response
}

#[derive(askama::Template)]
#[template(
    path = "admin/pages/publication-error.html",
    config = "src/pages/askama.toml"
)]
struct PublicationError<'a> {
    lang: &'a str,
    message: String,
    back: String,
    url: &'a str,
}

pub(crate) fn form_error(
    lang: &str,
    status: axum::http::StatusCode,
    key: &str,
    url: &str,
) -> axum::response::Response {
    let mut response = oteryn_web::render(&PublicationError {
        lang,
        message: crate::pages::text(lang, key),
        back: crate::pages::text(lang, "publication-back"),
        url,
    });
    if response.status().is_success() {
        *response.status_mut() = status;
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn paired_offsets_resolve_to_a_single_window() -> Result<(), InvalidWindow> {
        let window = Window::parse("2030-10-27T02:30:00+02:00", "2030-10-27T02:30:00+01:00")?;
        assert_eq!(window.start, datetime!(2030-10-27 00:30 UTC));
        assert_eq!(window.end, Some(datetime!(2030-10-27 01:30 UTC)));
        assert!(Window::parse("2030-10-27T02:30:00Z", "")?.end.is_none());
        Ok(())
    }

    #[test]
    fn publication_requires_an_ordered_window_with_known_offsets() {
        for (start, end) in [
            ("", ""),
            ("2030-10-27T02:30:00", ""),
            ("2030-10-27T02:30:00 Europe/Warsaw", ""),
            ("2030-10-27T02:30:00-00:00", ""),
            ("2030-10-27T02:30:00+25:00", ""),
            ("0001-01-01T00:00:00+01:00", ""),
            ("9999-12-31T23:59:59-01:00", ""),
            ("2030-10-27T02:30:00+02:00", "2030-10-27T00:30:00Z"),
            ("2030-10-27T02:30:00+02:00", "2030-10-27T00:29:00Z"),
            (
                "2030-10-27T02:30:00.0000001Z",
                "2030-10-27T02:30:00.0000009Z",
            ),
        ] {
            assert!(Window::parse(start, end).is_err(), "{start}, {end}");
        }
    }

    #[test]
    fn queue_status_distinguishes_edition_states() {
        for (starts, pending, expired, current, expected) in [
            (false, false, false, true, "publication-draft"),
            (true, true, false, true, "publication-queued"),
            (true, false, false, true, "publication-live"),
            (true, false, false, false, "publication-review"),
            (true, false, true, true, "publication-expired"),
        ] {
            assert_eq!(status(starts, pending, expired, current), expected);
        }
    }
}
