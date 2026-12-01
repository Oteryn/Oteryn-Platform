//! Password confirmation on the separately guarded staff panel.
use super::{SudoReturn, configured_service, rate_limited, show_sudo, sudo};
use axum::{Extension, Router};
use oteryn_admin::console::SANCTION_REVIEW_CONFIRMATION_PATH;
use oteryn_admin::support::web::{GAME_SANCTION_FORM_PATH, game_sanction_confirmation_path};
use oteryn_admin::web::StaffPasswordReturn;
use oteryn_web::html::get;
use sqlx::PgPool;

/// Mount these routes through the admin host, MFA, and grant-permission guard.
pub fn roles(pool: PgPool) -> Router {
    routes(
        pool,
        |lang| SudoReturn::StaffRoles.sudo_path(lang),
        "/admin/roles",
    )
}

/// Mount these routes through the game sanction issuance guard.
pub fn game_sanctions(pool: PgPool) -> Router {
    routes(
        pool,
        game_sanction_confirmation_path,
        GAME_SANCTION_FORM_PATH,
    )
}

/// The review router supplies the checked, case-specific return destination.
pub fn sanction_reviews(pool: PgPool) -> Router {
    let Some(service) = configured_service(pool) else {
        return Router::new();
    };
    rate_limited(
        Router::new().route(SANCTION_REVIEW_CONFIRMATION_PATH, get(show_sudo).post(sudo)),
        service,
    )
}

fn routes(pool: PgPool, path: impl Fn(&str) -> String, destination: &'static str) -> Router {
    let Some(service) = configured_service(pool) else {
        return Router::new();
    };
    rate_limited(
        Router::new()
            .route(&path("pl"), get(show_sudo).post(sudo))
            .route(&path("en"), get(show_sudo).post(sudo))
            .layer(Extension(StaffPasswordReturn {
                destination: destination.to_owned(),
                retry: None,
                language: None,
            })),
        service,
    )
}
