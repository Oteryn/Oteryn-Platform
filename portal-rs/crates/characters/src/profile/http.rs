use super::{Error, Preferences, SaveConditions, Service};
use askama::Template;
use axum::{
    body::Bytes,
    http::{StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use fluent_bundle::{FluentBundle, FluentResource};
use sqlx::PgPool;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;
#[derive(Template)]
#[template(path = "profile/settings.html", config = "src/profile/askama.toml")]
struct Page<'a> {
    lang: &'a str,
    title: String,
    name: String,
    csrf: &'a str,
    guild: String,
    main: String,
    save: String,
    value: Preferences,
    baseline: String,
    conflict: Option<String>,
    labels: Vec<String>,
}
fn labels(lang: &str) -> Vec<String> {
    [
        "hidden",
        "hide-all",
        "account",
        "status",
        "house",
        "skills",
        "deaths",
        "kills",
        "online-time",
        "comment",
    ]
    .iter()
    .map(|key| text(lang, key))
    .collect()
}
fn text(lang: &str, key: &str) -> String {
    let source = if lang == "en" {
        include_str!("../../../../templates/profile/en.ftl")
    } else {
        include_str!("../../../../templates/profile/pl.ftl")
    };
    let Ok(locale) = lang.parse() else {
        return String::new();
    };
    let mut bundle = FluentBundle::new(vec![locale]);
    if let Ok(resource) = FluentResource::try_new(source.into()) {
        let _ = bundle.add_resource(resource);
    }
    bundle
        .get_message(key)
        .and_then(|m| m.value())
        .map(|p| bundle.format_pattern(p, None, &mut vec![]).into_owned())
        .unwrap_or_default()
}
fn now() -> Result<i64, Error> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .ok_or(Error::Unavailable)
}
fn service(pool: &PgPool) -> Service {
    Service::new(
        pool.clone(),
        crate::overview::configured_projection(),
        std::env::var("OTERYN_CHARACTER_PROFILES_ENABLED").as_deref() == Ok("true"),
    )
}
fn failure(error: Error, lang: &str) -> Response {
    let (status, key) = match error {
        Error::NotFound => (StatusCode::NOT_FOUND, "missing"),
        Error::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        Error::Conflict => (StatusCode::CONFLICT, "conflict"),
        Error::BadInput => (StatusCode::UNPROCESSABLE_ENTITY, "invalid"),
        Error::RateLimited => {
            let chrome =
                oteryn_ui::Registry::default().chrome(lang, "/", oteryn_ui::Account::Anonymous);
            let mut response = oteryn_ui::error(&chrome, StatusCode::TOO_MANY_REQUESTS);
            // The rolling mutation cap only counts saves from the preceding minute.
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, header::HeaderValue::from_static("60"));
            response.headers_mut().insert(
                header::CONTENT_LANGUAGE,
                header::HeaderValue::from_static(if lang == "en" { "en" } else { "pl" }),
            );
            return response;
        }
    };
    (status, text(lang, key)).into_response()
}
fn private(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("x-robots-tag"),
        header::HeaderValue::from_static("noindex, nofollow"),
    );
    response
}
fn preflight<T>(browser: Option<T>, lang: &str) -> Result<T, Box<Response>> {
    if !matches!(lang, "pl" | "en") {
        return Err(Box::new(StatusCode::BAD_REQUEST.into_response()));
    }
    if std::env::var("OTERYN_CHARACTER_PROFILES_ENABLED").as_deref() != Ok("true") {
        return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
    }
    browser.ok_or_else(|| Box::new(Redirect::to(&format!("/{lang}/login")).into_response()))
}
/// The mounting router supplies the session account and CSRF token, never form fields.
pub async fn edit(
    pool: &PgPool,
    account: Option<Uuid>,
    lang: &str,
    name: &str,
    csrf: &str,
) -> Response {
    private(edit_inner(pool, account, lang, name, csrf, false).await)
}
async fn edit_inner(
    pool: &PgPool,
    account: Option<Uuid>,
    lang: &str,
    name: &str,
    csrf: &str,
    conflict: bool,
) -> Response {
    let account = match preflight(account, lang) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let result = match now() {
        Ok(now) => service(pool).edit(account, name, now).await,
        Err(e) => Err(e),
    };
    match result {
        Ok((name, value)) => match (Page {
            lang,
            title: text(lang, "title"),
            name,
            csrf,
            guild: text(lang, "guild"),
            main: text(lang, "main"),
            save: text(lang, "save"),
            baseline: value.baseline(),
            conflict: conflict.then(|| text(lang, "conflict")),
            value,
            labels: labels(lang),
        })
        .render()
        {
            Ok(html) => (
                if conflict {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::OK
                },
                Html(html),
            )
                .into_response(),
            Err(_) => failure(Error::Unavailable, lang),
        },
        Err(e) => failure(e, lang),
    }
}
struct Form {
    preferences: Preferences,
    rendered_hide_all: Option<bool>,
    baseline: Option<String>,
}

fn parse(body: &[u8]) -> Result<Form, Error> {
    // A 500-character comment can use four UTF-8 bytes per character and
    // three URL-encoded bytes per UTF-8 byte. Allow room for the other fields.
    const MAX_FORM_BYTES: usize = 6400;
    if body.len() > MAX_FORM_BYTES {
        return Err(Error::BadInput);
    }
    let fields: Vec<(String, String)> =
        serde_urlencoded::from_bytes(body).map_err(|_| Error::BadInput)?;
    let mut p = Preferences {
        show_guild: false,
        hidden: false,
        ..Preferences::default()
    };
    let mut rendered_hide_all = None;
    let mut baseline = None;
    let mut seen = std::collections::HashSet::new();
    for (key, value) in fields {
        if !seen.insert(key.clone()) {
            return Err(Error::BadInput);
        }
        match key.as_str() {
            "_csrf" => {}
            "baseline" => {
                if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Err(Error::BadInput);
                }
                baseline = Some(value);
            }
            "comment" => {
                p.comment = value.replace("\r\n", "\n");
            }
            "show_guild"
            | "is_main_character"
            | "hidden"
            | "hide_all_characters"
            | "rendered_hide_all_characters"
            | "show_account"
            | "show_status"
            | "show_house"
            | "show_skills"
            | "show_deaths"
            | "show_kills"
            | "show_online_time" => {
                let value = match value.as_str() {
                    "1" | "true" => true,
                    "0" | "false" => false,
                    _ => return Err(Error::BadInput),
                };
                match key.as_str() {
                    "show_guild" => p.show_guild = value,
                    "is_main_character" => p.is_main_character = value,
                    "hidden" => p.hidden = value,
                    "hide_all_characters" => p.hide_all_characters = value,
                    "rendered_hide_all_characters" => rendered_hide_all = Some(value),
                    "show_account" => p.show_account = value,
                    "show_status" => p.show_status = value,
                    "show_house" => p.show_house = value,
                    "show_skills" => p.show_skills = value,
                    "show_deaths" => p.show_deaths = value,
                    "show_kills" => p.show_kills = value,
                    "show_online_time" => p.show_online_time = value,
                    _ => return Err(Error::BadInput),
                }
            }
            _ => return Err(Error::BadInput),
        }
    }
    if p.comment.chars().count() > 500 || p.comment.chars().any(|c| c.is_control() && c != '\n') {
        return Err(Error::BadInput);
    }
    Ok(Form {
        preferences: p,
        rendered_hide_all,
        baseline,
    })
}

pub(super) async fn save_form(
    service: &Service,
    account: Uuid,
    name: &str,
    body: &[u8],
    now: i64,
    session_hash: &[u8],
) -> Result<(), Error> {
    let form = parse(body)?;
    let submitted = form.preferences.hide_all_characters;
    let account_hide = form
        .rendered_hide_all
        .filter(|&rendered| rendered != submitted)
        .map(|_| submitted);
    service
        .update_with_account_hide(
            account,
            name,
            form.preferences,
            now,
            SaveConditions {
                account_hide,
                baseline: Some(form.baseline.as_deref().unwrap_or_default()),
                session_hash: Some(session_hash),
            },
        )
        .await
}
/// Verify ownership before spending a shared HTTP quota. The save transaction
/// checks ownership again after the quota admission has completed.
pub async fn authorize_update(
    pool: &PgPool,
    account: Uuid,
    lang: &str,
    name: &str,
) -> Result<(), Box<Response>> {
    let result = async {
        let now = now()?;
        service(pool).authorize_update(account, name, now).await
    }
    .await;
    result.map_err(|error| Box::new(private(failure(error, lang))))
}

/// The mounting router must enforce session CSRF before this browser mutation.
pub async fn update(
    pool: &PgPool,
    browser: Option<(Uuid, Vec<u8>)>,
    lang: &str,
    name: &str,
    body: Bytes,
    csrf: &str,
) -> Response {
    let result = async {
        let (account, hash) = preflight(browser, lang).map_err(|r| *r)?;
        let time = now().map_err(|e| failure(e, lang))?;
        match save_form(&service(pool), account, name, &body, time, &hash).await {
            Ok(()) => {}
            Err(Error::Conflict) => {
                return Ok(edit_inner(pool, Some(account), lang, name, csrf, true).await);
            }
            Err(error) => return Err(failure(error, lang)),
        }
        let segment: String = name
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        Ok::<_, Response>(
            Redirect::to(&format!("/{lang}/account/characters/{segment}/profile")).into_response(),
        )
    }
    .await;
    private(match result {
        Ok(r) | Err(r) => r,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn form_validation_and_translations() {
        assert_eq!(
            parse(b"show_guild=1&is_main_character=true")
                .ok()
                .map(|form| form.preferences),
            Some(Preferences {
                show_guild: true,
                is_main_character: true,
                hidden: false,
                ..Preferences::default()
            })
        );
        assert!(parse(b"show_guild=banana").is_err());
        assert!(parse(format!("comment={}", "a".repeat(501)).as_bytes()).is_err());
        assert!(parse(b"hidden=true&hidden=false").is_err());
        assert!(parse(b"comment=%00").is_err());
        assert_eq!(
            parse(b"comment=first%0D%0Asecond")
                .ok()
                .map(|form| form.preferences.comment),
            Some("first\nsecond".into())
        );
        assert!(parse("comment=żółć".as_bytes()).is_ok());
        assert!(parse(b"show_guild=1&show_guild=0").is_err());
        assert!(parse(b"account_id=foreign").is_err());
        assert_eq!(
            parse(b"").ok().map(|form| form.preferences),
            Some(Preferences {
                show_guild: false,
                is_main_character: false,
                hidden: false,
                ..Preferences::default()
            })
        );
        for lang in ["pl", "en"] {
            for key in [
                "title",
                "guild",
                "main",
                "save",
                "missing",
                "unavailable",
                "invalid",
                "updated",
            ] {
                assert!(!text(lang, key).is_empty());
            }
        }
    }
    #[test]
    fn form_accepts_maximum_utf8_comment_with_encoded_fields()
    -> Result<(), Box<dyn std::error::Error>> {
        for length in [500, 501] {
            let comment = "🌍".repeat(length);
            let raw = serde_urlencoded::to_string([
                ("_csrf", "a".repeat(64)),
                ("show_guild", "true".into()),
                ("is_main_character", "false".into()),
                ("hidden", "false".into()),
                ("hide_all_characters", "false".into()),
                ("rendered_hide_all_characters", "false".into()),
                ("show_account", "true".into()),
                ("show_status", "true".into()),
                ("show_house", "true".into()),
                ("show_skills", "true".into()),
                ("show_deaths", "true".into()),
                ("show_kills", "true".into()),
                ("show_online_time", "true".into()),
                ("comment", comment.clone()),
            ])?;
            if length == 500 {
                assert_eq!(
                    parse(raw.as_bytes()).map(|form| form.preferences.comment),
                    Ok(comment)
                );
            } else {
                assert!(matches!(parse(raw.as_bytes()), Err(Error::BadInput)));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn rolling_cap_refusal_renders_a_localized_retry_page()
    -> Result<(), Box<dyn std::error::Error>> {
        for (language, heading) in [("en", "Too many requests"), ("pl", "Zbyt wiele żądań")] {
            let response = private(failure(Error::RateLimited, language));
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(response.headers()[header::RETRY_AFTER], "60");
            assert_eq!(response.headers()[header::CONTENT_LANGUAGE], language);
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "private, no-store"
            );
            let body = axum::body::to_bytes(response.into_body(), 65_536).await?;
            assert!(std::str::from_utf8(&body)?.contains(heading));
        }
        Ok(())
    }

    #[test]
    fn escaped_accessible_form() -> Result<(), Box<dyn std::error::Error>> {
        let html = Page {
            lang: "en",
            title: text("en", "title"),
            name: "<script>".into(),
            csrf: "secret",
            baseline: Preferences::default().baseline(),
            conflict: None,
            guild: text("en", "guild"),
            main: text("en", "main"),
            save: text("en", "save"),
            value: Preferences {
                comment: "<script>comment</script>".into(),
                ..Preferences::default()
            },
            labels: labels("en"),
        }
        .render()?;
        assert!(!html.contains("<script>"));
        assert!(html.contains("script"));
        assert!(html.contains("name=\"_csrf\""));
        assert!(html.contains(r#"name="rendered_hide_all_characters" value="0""#));
        assert!(html.contains("for=\"show_guild\""));
        assert!(html.contains("width=device-width"));
        Ok(())
    }
}
