//! Password confirmation on the separately guarded staff panel.
use super::{Credentials, configured_service, rate_limited, show_sudo, sudo};
use axum::{Extension, Router};
use oteryn_identity::login::BrowserLogin;
use oteryn_web::html::get;
use sqlx::PgPool;

/// Mount these routes through the admin host, MFA, and grant-permission guard.
pub fn routes(pool: PgPool) -> Router {
    confirmation_routes(
        pool,
        Router::new()
            .route("/pl/admin/roles/confirm", get(show_sudo).post(sudo))
            .route("/en/admin/roles/confirm", get(show_sudo).post(sudo)),
    )
}

/// Mount through the staff host, MFA, and enforcement permission guard.
pub fn enforcement_routes(pool: PgPool) -> Router {
    confirmation_routes(
        pool,
        Router::new()
            .route(
                "/pl/admin/moderation/enforcement/confirm",
                get(show_sudo).post(sudo),
            )
            .route(
                "/en/admin/moderation/enforcement/confirm",
                get(show_sudo).post(sudo),
            ),
    )
}

fn confirmation_routes(pool: PgPool, routes: Router<Credentials>) -> Router {
    let Some(service) = configured_service(pool) else {
        return Router::new();
    };
    rate_limited(routes.layer(Extension(BrowserLogin::configured())), service)
}
