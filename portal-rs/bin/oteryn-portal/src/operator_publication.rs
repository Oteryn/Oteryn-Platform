//! Mount the configured staff publication contributions for the server.

use axum::Router;
use oteryn_admin::rbac::Permission;
use sqlx::PgPool;

pub(crate) fn mount(app: Router, pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    let fixed_sets =
        oteryn_minigames::collection_pvp::fixed_sets::configured_operator_routes(pool.clone())
            .map(|routes| (routes, Permission::ActivateStoreCatalog));
    crate::operator_routes::mount_configured(app, pool, fixed_sets, &|key| std::env::var(key).ok())
}
