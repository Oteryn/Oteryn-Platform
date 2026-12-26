use std::collections::BTreeMap;

use axum::{
    Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};

use sqlx::PgPool;

use crate::{Channel, Downloads, Error, FeatureFlags, browser};

/// Static-like public GET surface. Staff uploads use a separate guarded router.
/// Trust roots are unnecessary here: only previously verified database publications can be read.
pub fn router(pool: PgPool, flags: FeatureFlags) -> Router {
    router_with_channel_policy(pool, flags, std::convert::identity)
}

/// Preserve the portal's localized response policy on the existing channel aliases.
pub fn router_with_channel_policy(
    pool: PgPool,
    flags: FeatureFlags,
    finish: fn(Router) -> Router,
) -> Router {
    let mut channels = Router::new();
    let mut router = Router::new()
        .route("/{lang}/download", get(browser::download))
        .route("/{lang}/start", get(browser::start))
        .route(
            "/{lang}/download/{channel}/{build}/{platform}/{architecture}",
            get(browser::package),
        )
        .route("/updates/{channel}/metadata/{filename}", get(metadata))
        .route("/updates/{channel}/policy-v1.json", get(policy))
        .route("/updates/{channel}/targets/{*target}", get(target));
    for lang in ["pl", "en"] {
        channels = channels.route(
            &format!("/{lang}/download/{{channel}}"),
            get(move |downloads, channel, chrome, selection| {
                browser::channel(downloads, channel, chrome, selection, lang)
            }),
        );
        if flags.downloads {
            for platform in ["windows", "macos", "linux"] {
                router = router.route(
                    &format!("/{lang}/download/{platform}"),
                    get(move |downloads, chrome, selection| {
                        browser::platform(downloads, chrome, selection, lang, platform)
                    }),
                );
            }
        }
    }
    let downloads = Downloads::new(pool, flags, BTreeMap::new());
    router
        .with_state(downloads.clone())
        .merge(finish(channels.with_state(downloads)))
}

async fn metadata(
    State(downloads): State<Downloads>,
    Path((channel, filename)): Path<(String, String)>,
) -> Response {
    let result = match Channel::parse(&channel) {
        Ok(channel) => downloads.metadata(channel, &filename).await,
        Err(error) => Err(error),
    };
    document(
        result,
        if filename
            .split('.')
            .next()
            .is_some_and(|v| v.parse::<u64>().is_ok())
        {
            IMMUTABLE
        } else {
            MUTABLE
        },
    )
}

async fn policy(State(downloads): State<Downloads>, Path(channel): Path<String>) -> Response {
    let result = match Channel::parse(&channel) {
        Ok(channel) => downloads.policy(channel, None).await,
        Err(error) => Err(error),
    };
    document(result, MUTABLE)
}

async fn target(
    State(downloads): State<Downloads>,
    Path((channel, target)): Path<(String, String)>,
) -> Response {
    let result = match Channel::parse(&channel) {
        Ok(channel) => downloads.policy(channel, Some(&target)).await,
        Err(error) => Err(error),
    };
    document(result, IMMUTABLE)
}

const IMMUTABLE: &str = "public, max-age=31536000, immutable, no-transform";
const MUTABLE: &str = "no-store, no-transform";

fn document(result: Result<Vec<u8>, Error>, cache: &'static str) -> Response {
    match result {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, cache),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            bytes,
        )
            .into_response(),
        Err(error) => {
            let status = match error {
                Error::Disabled | Error::NotFound => StatusCode::NOT_FOUND,
                Error::Invalid(_) => StatusCode::BAD_REQUEST,
                Error::Denied => StatusCode::FORBIDDEN,
                _ => StatusCode::SERVICE_UNAVAILABLE,
            };
            (status, [(header::CACHE_CONTROL, "no-store")]).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Extension;
    use oteryn_ui::{Account, Registry};

    #[tokio::test]
    async fn fallback_setup_guide_explains_when_login_is_off()
    -> Result<(), Box<dyn std::error::Error>> {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use tower::ServiceExt;

        let pool = oteryn_db::lazy_pool("postgres://localhost/unused")?;
        for login in [false, true] {
            let mut registry = Registry::default();
            registry.login = login;
            registry.registration = login;
            for lang in ["en", "pl"] {
                let path = format!("/{lang}/start");
                let chrome = registry.chrome(lang, &path, Account::Anonymous);
                let response = router(pool.clone(), FeatureFlags::default())
                    .layer(Extension(chrome))
                    .oneshot(Request::get(&path).body(Body::empty())?)
                    .await?;
                assert_eq!(response.status(), StatusCode::OK);
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 32768).await?.to_vec())?;
                assert_eq!(html.contains(&format!("href=\"/{lang}/login\"")), login);
                assert_eq!(
                    html.contains(&oteryn_ui::text(lang, "onboarding-login-paused")),
                    !login
                );
                assert_eq!(
                    html.contains(&oteryn_ui::text(lang, "onboarding-first-login")),
                    login
                );
                assert!(html.contains(&oteryn_ui::text(lang, "onboarding-check-package")));
            }
        }
        Ok(())
    }

    #[test]
    fn errors_are_unavailable_or_refused_and_never_cached() {
        for (error, status) in [
            (Error::Disabled, StatusCode::NOT_FOUND),
            (Error::NotFound, StatusCode::NOT_FOUND),
            (Error::Invalid("channel"), StatusCode::BAD_REQUEST),
            (Error::Verification, StatusCode::SERVICE_UNAVAILABLE),
            (
                Error::Storage(sqlx::Error::PoolClosed),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let response = document(Err(error), IMMUTABLE);
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
    }
}
