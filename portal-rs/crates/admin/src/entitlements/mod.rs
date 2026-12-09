//! Staff inspection of account-held rights in the generic entitlement ledger.

mod http;
#[cfg(test)]
mod tests;

use axum::Router;
use oteryn_store::entitlement_config::EntitlementLedgerFlags;
use sqlx::PgPool;

const PERMISSION: crate::rbac::Permission = crate::rbac::Permission::InspectEntitlements;

pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    let flags = EntitlementLedgerFlags::from_lookup(|key| std::env::var(key).ok());
    let routes = http::routes(pool.clone(), flags);
    if !routes.has_routes() {
        return Ok(routes);
    }
    crate::web::configured_guard(routes, pool, PERMISSION)
}
