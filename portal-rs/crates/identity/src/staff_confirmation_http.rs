//! Password confirmation on the separately guarded staff panel.
use super::{configured_service, rate_limited, show_sudo, sudo};
use axum::Router;
use oteryn_web::html::get;
use sqlx::PgPool;

/// Mount these routes through the admin host, MFA, and grant-permission guard.
pub fn routes(pool: PgPool) -> Router {
    let Some(service) = configured_service(pool) else {
        return Router::new();
    };
    rate_limited(
        Router::new()
            .route("/pl/admin/roles/confirm", get(show_sudo).post(sudo))
            .route("/en/admin/roles/confirm", get(show_sudo).post(sudo)),
        service,
    )
}
