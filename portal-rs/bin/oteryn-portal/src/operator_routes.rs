//! Composition boundary for the separate minigame publication routers.

use axum::Router;
use oteryn_admin::{rbac::Permission, web::configured_guard_from};
use sqlx::PgPool;

type StaffRoutes = (Router, Permission);

/// Each contribution supplies its staff-only routes and required permission.
/// The panel guard supplies the session proof and mutation authorization that
/// the domain handler rechecks within its write transaction.
pub(crate) fn mount(
    mut app: Router,
    pool: PgPool,
    puzzles: Option<StaffRoutes>,
    fixed_sets: Option<StaffRoutes>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    for (flag, contribution) in [
        ("OTERYN_DAILY_PUZZLES_ENABLED", puzzles),
        ("OTERYN_COLLECTION_SETS_ENABLED", fixed_sets),
    ] {
        if let Some((routes, permission)) = contribution
            && lookup(flag).as_deref() == Some("true")
        {
            app = app.merge(configured_guard_from(
                routes,
                pool.clone(),
                permission,
                lookup,
            )?);
        }
    }
    Ok(app)
}
