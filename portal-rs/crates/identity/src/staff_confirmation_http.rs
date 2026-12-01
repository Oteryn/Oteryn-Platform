//! Password confirmation on the separately guarded staff panel.
use super::{SudoReturn, configured_service, rate_limited, show_sudo, sudo};
use axum::Router;
use oteryn_web::html::get;
use sqlx::PgPool;

/// Mount these routes through the admin host, MFA, and grant-permission guard.
pub fn routes(pool: PgPool) -> Router {
    confirmation_routes(pool, SudoReturn::StaffRoles)
}

/// Mount through the staff host, MFA, and enforcement permission guard.
pub fn enforcement_routes(pool: PgPool) -> Router {
    confirmation_routes(pool, SudoReturn::StaffEnforcement)
}

fn confirmation_routes(pool: PgPool, target: SudoReturn) -> Router {
    let Some(service) = configured_service(pool) else {
        return Router::new();
    };
    rate_limited(
        Router::new()
            .route(&target.sudo_path("pl"), get(show_sudo).post(sudo))
            .route(&target.sudo_path("en"), get(show_sudo).post(sudo)),
        service,
    )
}
