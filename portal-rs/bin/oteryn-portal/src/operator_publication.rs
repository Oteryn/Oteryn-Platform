//! Composition boundary for the separate minigame publication routers.

use axum::Router;
use oteryn_admin::rbac::Permission;
use sqlx::PgPool;

/// Mount the editorial routes under the staff host, MFA, RBAC and CSRF guard.
pub(crate) fn mount(app: Router, pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    let lookup = |key: &str| std::env::var(key).ok();
    let app = crate::operator_routes::mount_configured(app, pool.clone(), &lookup)?;
    let fixed_sets =
        oteryn_minigames::collection_pvp::fixed_sets::configured_operator_routes(pool.clone())
            .map(|routes| (routes, Permission::ActivateStoreCatalog));
    crate::operator_routes::mount(app, pool, None, fixed_sets, &lookup)
}
