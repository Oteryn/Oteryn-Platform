//! Fixed legacy migration routes; unknown paths remain 404.
use axum::{
    Router,
    extract::OriginalUri,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get},
};
/// Old public GET routes from routes/web.php, plus migration aliases from plan §9.
/// Authenticated account/admin routes are deliberately excluded.
pub const MAPPINGS: &[(&str, &str)] = &[
    ("/support", "/support"),
    ("/support/report-a-bug", "/support/report-a-bug"),
    ("/legal/terms", "/legal/terms"),
    ("/legal/privacy", "/legal/privacy"),
    ("/legal/cookies", "/legal/cookies"),
    ("/today", "/today"),
    ("/server-information", "/server-information"),
    ("/rules", "/rules"),
    ("/guilds", "/guilds"),
    ("/deaths", "/deaths"),
    ("/events", "/events"),
    ("/events/{slug}", "/events/{slug}"),
    ("/download", "/download"),
    ("/download/{slug}", "/download/{slug}"),
    ("/wiki", "/wiki"),
    ("/wiki/search", "/wiki/search"),
    ("/wiki/items", "/wiki/items"),
    ("/wiki/creatures", "/wiki/creatures"),
    ("/register", "/register"),
    ("/login", "/login"),
    ("/mfa/challenge", "/mfa/challenge"),
    ("/forgot-password", "/forgot-password"),
    ("/reset-password/{token}", "/forgot-password"),
    ("/recovery-key", "/recovery-key"),
    ("/email-change/recover/{token}", "/account/security"),
    ("/news", "/news"),
    ("/news/{slug}", "/news/{slug}"),
    ("/pages/{slug}", "/pages/{slug}"),
    ("/highscores", "/rankings/level"),
    ("/characters", "/characters"),
    ("/characters/{name}", "/characters/{name}"),
    ("/guilds/{name}", "/guilds/{name}"),
    ("/online", "/online"),
    ("/servers", "/worlds"),
    ("/getting-started", "/start"),
    ("/start", "/start"),
    ("/wiki/{slug}", "/wiki/articles/{slug}"),
    ("/wiki/items/{slug}", "/wiki/items/{slug}"),
    ("/wiki/creatures/{slug}", "/wiki/creatures/{slug}"),
];
const EMAIL_CHANGE_LINKS: &[&str] = &["email-change/confirm/", "email-change/revert/"];

/// Site fallback for legacy aliases and temporarily unmounted mail links.
/// Concrete module routes take precedence.
pub async fn redirect(OriginalUri(uri): OriginalUri, headers: HeaderMap) -> Response {
    // Concrete identity routes take precedence. During a pause, preserve the
    // issued URL and prevent browsers from caching its temporary failure.
    let path = uri.path();
    let path = path
        .strip_prefix("/pl/")
        .or_else(|| path.strip_prefix("/en/"))
        .unwrap_or_else(|| path.strip_prefix('/').unwrap_or(path));
    if EMAIL_CHANGE_LINKS.iter().any(|&prefix| {
        path.strip_prefix(prefix)
            .is_some_and(|token| !token.is_empty() && !token.contains('/'))
    }) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::REFERRER_POLICY, "no-referrer"),
            ],
        )
            .into_response();
    }
    for (old, new) in MAPPINGS {
        let mut target = new.to_string();
        let matched = if let Some((prefix, parameter)) = old.split_once('{') {
            let value = uri.path().strip_prefix(prefix).unwrap_or_default();
            let valid = if *old == "/characters/{name}" {
                valid_character_segment(value)
            } else {
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            };
            if valid {
                target = target.replace(&format!("{{{parameter}"), value);
            }
            valid
        } else {
            uri.path() == *old
        };
        if matched {
            let localized = *old == "/forgot-password";
            let lang = if localized {
                crate::negotiate(&headers).code()
            } else {
                "pl"
            };
            let mut location = format!("/{lang}{target}");
            // Preserve only non-sensitive pagination/search parameters, never redirect controls.
            if let Some(query) = uri.query() {
                let query: Vec<_> = query
                    .split('&')
                    .filter(|pair| {
                        pair.split_once('=').is_some_and(|(key, _)| {
                            matches!(key, "page" | "q" | "world" | "vocation")
                        })
                    })
                    .collect();
                if !query.is_empty() {
                    location.push('?');
                    location.push_str(&query.join("&"));
                }
            }
            let mut response = (
                StatusCode::MOVED_PERMANENTLY,
                [(header::LOCATION, location)],
            )
                .into_response();
            if localized {
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            }
            return response;
        }
    }
    StatusCode::NOT_FOUND.into_response()
}
// Forward the encoded spelling so the profile route decodes the name once.
fn valid_character_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    if !bytes.iter().enumerate().all(|(i, byte)| match byte {
        b'%' => bytes
            .get(i + 1..i + 3)
            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)),
        byte => byte.is_ascii_alphanumeric() || b"-._~".contains(byte),
    }) {
        return false;
    }
    percent_encoding::percent_decode_str(segment)
        .decode_utf8()
        .is_ok_and(|name| {
            !name.is_empty()
                && !matches!(name.as_ref(), "." | "..")
                && !name.contains(['/', '\\', '"'])
                && !name.chars().any(char::is_control)
        })
}

pub fn router() -> Router {
    let aliases = MAPPINGS.iter().fold(Router::new(), |router, (old, _)| {
        router.route(old, get(redirect))
    });
    EMAIL_CHANGE_LINKS.iter().fold(aliases, |router, prefix| {
        router.route(&format!("/{prefix}{{token}}"), any(redirect))
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    #[tokio::test]
    async fn legacy_character_names_preserve_safe_percent_encoding()
    -> Result<(), Box<dyn std::error::Error>> {
        let app = router().fallback(redirect);
        for name in ["Sir%20Aldric", "%C5%BBe%C5%9B", "D%27Arcy"] {
            let response = app
                .clone()
                .oneshot(Request::get(format!("/characters/{name}")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY, "{name}");
            assert_eq!(
                response.headers()[header::LOCATION],
                format!("/pl/characters/{name}")
            );
        }
        for name in [
            "A%2fB", "A%5CB", "A%00B", "%2E%2e", "A%FF", "A%2", "A%ZZ", "A/B",
        ] {
            let response = app
                .clone()
                .oneshot(Request::get(format!("/characters/{name}")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{name}");
            assert!(!response.headers().contains_key(header::LOCATION));
        }
        Ok(())
    }

    #[tokio::test]
    async fn all_mappings_and_refusals() -> Result<(), Box<dyn std::error::Error>> {
        for (old, new) in MAPPINGS {
            let old = old
                .replace("{slug}", "sample")
                .replace("{name}", "sample")
                .replace("{token}", "sample");
            let new = new.replace("{slug}", "sample").replace("{name}", "sample");
            let response = router()
                .oneshot(Request::get(old).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
            assert_eq!(response.headers()[header::LOCATION], format!("/pl{new}"));
        }
        for uri in ["/unknown", "/news/%2f%2fevil.example"] {
            assert_eq!(
                router()
                    .oneshot(Request::get(uri).body(Body::empty())?)
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
        }
        let response = router()
            .oneshot(
                Request::get("/highscores?target=https://evil.example&page=2")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(
            response.headers()[header::LOCATION],
            "/pl/rankings/level?page=2"
        );
        Ok(())
    }
}
