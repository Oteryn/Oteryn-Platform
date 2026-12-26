//! Fixed legacy migration routes; unknown paths remain 404.
use axum::{
    Router,
    extract::{OriginalUri, Request},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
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
            append_public_query(&uri, &mut location);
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
/// Canonicalize entity detail aliases after the wiki has checked publication and visibility.
pub fn with_wiki_entity_aliases(app: Router) -> Router {
    app.layer(middleware::from_fn(wiki_entity_alias))
}

async fn wiki_entity_alias(request: Request, next: Next) -> Response {
    let uri = request.uri();
    let entity = uri
        .path()
        .strip_prefix("/wiki/")
        .and_then(|tail| tail.split_once('/'))
        .filter(|(kind, key)| {
            matches!(*kind, "items" | "creatures") && !key.is_empty() && !key.contains('/')
        });
    let Some((kind, key)) =
        entity.filter(|_| matches!(*request.method(), Method::GET | Method::HEAD))
    else {
        return next.run(request).await;
    };
    let Ok(key) = percent_encoding::percent_decode_str(key).decode_utf8() else {
        return next.run(request).await;
    };
    let lang = oteryn_ui::preferred_language(request.headers());
    let mut location = format!("/{lang}/wiki/{kind}/{}", crate::search::segment(&key));
    append_public_query(uri, &mut location);
    let mut response = next.run(request).await;
    if response.status() == StatusCode::OK
        && let Ok(location) = HeaderValue::from_str(&location)
    {
        *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
        *response.body_mut() = axum::body::Body::empty();
        let headers = response.headers_mut();
        headers.remove(header::CONTENT_LENGTH);
        headers.insert(header::LOCATION, location);
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(
            header::VARY,
            HeaderValue::from_static("Accept-Language, Cookie"),
        );
    }
    response
}

/// Preserve only public legacy pagination and search parameters.
pub fn append_public_query(uri: &axum::http::Uri, location: &mut String) {
    if let Some(query) = uri.query() {
        let query: Vec<_> = query
            .split('&')
            .filter(|pair| {
                pair.split_once('=')
                    .is_some_and(|(key, _)| matches!(key, "page" | "q" | "world" | "vocation"))
            })
            .collect();
        if !query.is_empty() {
            location.push('?');
            location.push_str(&query.join("&"));
        }
    }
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

/// Entry routes are merged only by the mounted viewer. Deserialize with the
/// viewer's own allowlist, leaving publication-specific bounds to the viewer.
pub fn atlas_entries<C: serde::de::DeserializeOwned + serde::Serialize + Send + 'static>() -> Router
{
    Router::new()
        .route("/atlas", get(atlas_entry::<C>))
        .route("/atlas/{floor}/{x}/{y}", get(atlas_entry::<C>))
}

async fn atlas_entry<C: serde::de::DeserializeOwned + serde::Serialize>(
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let raw = uri.query().unwrap_or_default();
    let bad = StatusCode::BAD_REQUEST;
    if raw.len() > 4096
        || percent_encoding::percent_decode_str(raw)
            .decode_utf8()
            .is_err()
    {
        return Err(bad);
    }
    let coordinates: C = serde_urlencoded::from_str(raw).map_err(|_| bad)?;
    let suffix = crate::chrome::query_suffix(coordinates);
    let mut x = false;
    let mut y = false;
    let mut z = false;
    for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
        match key.as_ref() {
            "x" => x = true,
            "y" => y = true,
            "z" => z = true,
            "q" if value.chars().count() > 256 || value.chars().any(char::is_control) => {
                return Err(bad);
            }
            _ => {}
        }
    }
    if x != y {
        return Err(bad);
    }
    let path = if let Some(tail) = uri.path().strip_prefix("/atlas/") {
        if x || y || z {
            return Err(bad);
        }
        let mut parts = tail.split('/');
        let floor = parts.next().ok_or(bad)?.parse::<u8>().map_err(|_| bad)?;
        let x = parts.next().ok_or(bad)?.parse::<u32>().map_err(|_| bad)?;
        let y = parts.next().ok_or(bad)?.parse::<u32>().map_err(|_| bad)?;
        format!("/atlas/{floor}/{x}/{y}")
    } else {
        "/atlas".into()
    };
    Ok(localized_entry(&headers, &path, &suffix))
}

pub fn localized_entry(headers: &HeaderMap, path: &str, suffix: &str) -> Response {
    let lang = oteryn_ui::preferred_language(headers);
    (
        StatusCode::TEMPORARY_REDIRECT,
        [
            (header::LOCATION, format!("/{lang}{path}{suffix}")),
            (header::CACHE_CONTROL, "no-store".into()),
            (header::VARY, "Accept-Language, Cookie".into()),
        ],
    )
        .into_response()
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
    async fn atlas_entry_locales_and_coordinates() -> Result<(), Box<dyn std::error::Error>> {
        #[derive(serde::Serialize, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct View {
            x: Option<u32>,
            y: Option<u32>,
            z: Option<u8>,
            zoom: Option<u32>,
            q: Option<String>,
        }
        let app = router().merge(atlas_entries::<View>());
        for (lang, path) in [
            ("en", "/atlas/7/100/200?zoom=3&q=East+Gate"),
            ("pl", "/atlas?x=12&y=34&z=7"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(path)
                        .header("cookie", format!("portal_language={lang}"))
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
            assert_eq!(
                response.headers()[header::LOCATION],
                format!("/{lang}{path}")
            );
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
        for path in [
            "/atlas/256/0/0",
            "/atlas/7/-1/2",
            "/atlas/1/2/3?z=1",
            "/atlas?x=3",
            "/atlas?q=%00",
            "/atlas?other=3",
        ] {
            let response = app
                .clone()
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        }
        assert_eq!(
            router()
                .fallback(redirect)
                .oneshot(Request::get("/atlas").body(Body::empty())?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        Ok(())
    }

    #[tokio::test]
    async fn wiki_entity_aliases_preserve_public_route_decisions()
    -> Result<(), Box<dyn std::error::Error>> {
        let app = with_wiki_entity_aliases(
            Router::new()
                .route(
                    "/wiki/{kind}/{key}",
                    get(
                        async |axum::extract::Path((_, key)): axum::extract::Path<(
                            String,
                            String,
                        )>| {
                            if key == "hidden" {
                                StatusCode::NOT_FOUND
                            } else {
                                StatusCode::OK
                            }
                        },
                    ),
                )
                .fallback(redirect),
        );
        for (kind, alias, key) in [
            ("items", "steel%2dsword", "steel-sword"),
            ("creatures", "forest-dragon", "forest-dragon"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(format!("/wiki/{kind}/{alias}?page=2&private=value"))
                        .header(header::ACCEPT_LANGUAGE, "en")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
            assert_eq!(
                response.headers()[header::LOCATION],
                format!("/en/wiki/{kind}/{key}?page=2")
            );
        }
        let response = app
            .oneshot(Request::get("/wiki/items/hidden").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!response.headers().contains_key(header::LOCATION));
        Ok(())
    }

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
