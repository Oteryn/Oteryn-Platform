//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};
use std::ffi::OsString;

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry) {
    register_from(registry, &|key| std::env::var_os(key));
}

fn register_from(registry: &mut Registry, lookup: &dyn Fn(&str) -> Option<OsString>) {
    let on = |key| lookup(key).is_some_and(|value| value == "true");
    registry.section(
        on("OTERYN_LEAGUE_ENABLED"),
        "league",
        "shell-league",
        "league",
        Group::Play,
        false,
    );
    registry.section(
        crate::puzzles::configured_flags_from(lookup).daily_puzzles,
        "puzzles",
        "shell-puzzles",
        "puzzles",
        Group::Play,
        false,
    );
    registry.section(
        on("OTERYN_COLLECTION_ENABLED"),
        "collection",
        "shell-collection",
        "collection",
        Group::Play,
        false,
    );
    registry.section(
        on("OTERYN_SEASON_PASS_ENABLED"),
        "pass",
        "shell-pass",
        "pass",
        Group::Play,
        false,
    );
    let collection_pvp = crate::collection_pvp::http::configured_flags();
    registry.section(
        collection_pvp.pvp || collection_pvp.sets,
        "collection-pvp",
        "shell-collection-pvp",
        "collection-pvp",
        Group::Play,
        false,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Extension,
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn configured_puzzles_routes_and_navigation_require_effective_world()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = sqlx::PgPool::connect_lazy("postgres://localhost/unused")?;
        for (puzzles, world, legacy, enabled) in [
            ("true", None, None, false),
            ("true", Some("true"), Some("0"), false),
            ("true", Some("false"), Some("1"), false),
            ("true", None, Some("1"), true),
            ("true", Some("true"), None, true),
            ("false", Some("true"), Some("1"), false),
        ] {
            let lookup = |key: &str| match key {
                "OTERYN_DAILY_PUZZLES_ENABLED" => Some(puzzles.into()),
                "OTERYN_WORLD_ENABLED" => world.map(Into::into),
                "PORTAL_WORLD_ENABLED" => legacy.map(Into::into),
                _ => None,
            };
            // Anonymous puzzle links require the login route to be mounted.
            let mut registry = Registry::default();
            registry.login = true;
            register_from(&mut registry, &lookup);
            for lang in ["en", "pl"] {
                let path = format!("/{lang}/puzzles");
                let chrome = registry.chrome(lang, &path, oteryn_ui::Account::Anonymous);
                assert_eq!(chrome.entries.iter().any(|link| link.url == path), enabled);
                let response = crate::puzzles::configured_router_from(pool.clone(), &lookup)
                    .layer(Extension(chrome))
                    .oneshot(Request::get(&path).body(Body::empty())?)
                    .await?;
                assert_eq!(
                    response.status(),
                    if enabled {
                        StatusCode::SEE_OTHER
                    } else {
                        StatusCode::NOT_FOUND
                    }
                );
            }
        }
        Ok(())
    }
}
