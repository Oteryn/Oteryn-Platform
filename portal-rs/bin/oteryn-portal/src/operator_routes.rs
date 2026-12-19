//! Composition boundary for the separate minigame publication routers.

use axum::{Router, http::Extensions};
use oteryn_admin::{
    audit::{self, AuditContext, Entry},
    rbac::{CheckContext, Error as RbacError, MutationAuthorization, Permission},
    web::configured_guard_from,
};
use oteryn_minigames::puzzles::{self, Publication, PublicationAuthority, PublicationDirectories};
use sqlx::{PgPool, Postgres, Transaction};
use std::ffi::OsString;
use uuid::Uuid;

type StaffRoutes = (Router, Permission);
const PUZZLE_PERMISSION: Permission = Permission::PublishWiki;

struct PuzzlePublisher {
    context: CheckContext,
    authority: MutationAuthorization,
}

impl PuzzlePublisher {
    fn from_guard(extensions: &Extensions) -> Option<Self> {
        Some(Self {
            context: *extensions.get::<CheckContext>()?,
            authority: extensions.get::<MutationAuthorization>()?.clone(),
        })
    }

    async fn authorize(&self, tx: &mut Transaction<'_, Postgres>) -> Result<(), puzzles::Error> {
        self.authority
            .check_in(tx, self.context, PUZZLE_PERMISSION)
            .await
            .map_err(|error| match error {
                RbacError::Storage(error) => puzzles::Error::Database(error),
                _ => puzzles::Error::Forbidden,
            })
    }
}

impl PublicationAuthority for PuzzlePublisher {
    fn account(&self) -> Uuid {
        self.context.account
    }

    async fn authorize_and_audit(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        publication: &Publication,
    ) -> Result<(), puzzles::Error> {
        self.authorize(tx).await?;
        audit::append(
            tx,
            Entry {
                context: AuditContext {
                    actor: Some(self.context.account),
                    request_id: Uuid::now_v7(),
                },
                action: "puzzles.daily.published",
                target: &publication.id.to_string(),
                before: serde_json::Value::Null,
                after: serde_json::json!({
                    "day": publication.day.to_string(),
                    "kind": publication.kind,
                    "world_version": publication.world_version,
                }),
            },
        )
        .await
        .map_err(|_| puzzles::Error::Unavailable)?;
        // The audit insert can wait past the grant's expiry even with its row locked.
        self.authorize(tx).await
    }
}

pub(crate) fn mount_configured(
    app: Router,
    pool: PgPool,
    lookup_os: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let lookup = &|key: &str| lookup_os(key).and_then(|value| value.into_string().ok());
    let directory = |key| {
        lookup_os(key)
            .filter(|value| !value.is_empty())
            .map(Into::into)
    };
    let puzzle_flags = puzzles::configured_flags_from(lookup);
    let puzzles = puzzle_flags.daily_puzzles.then(|| {
        let world = oteryn_world::WorldStore::new(
            pool.clone(),
            oteryn_world::WorldOptions {
                enabled: puzzle_flags.daily_puzzles,
            },
        );
        (
            puzzles::publication_router(
                pool.clone(),
                world,
                puzzle_flags,
                PublicationDirectories {
                    atlas: directory("OTERYN_ATLAS_DIRECTORY"),
                    sprites: directory("OTERYN_PUZZLE_SPRITES_DIRECTORY"),
                },
                PuzzlePublisher::from_guard,
            ),
            PUZZLE_PERMISSION,
        )
    });
    let fixed_sets = oteryn_minigames::collection_pvp::fixed_sets::configured_operator_routes(
        pool.clone(),
        lookup,
    )
    .map(|routes| (routes, Permission::ActivateStoreCatalog));
    mount(app, pool, puzzles, fixed_sets, lookup)
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn configured_staff_puzzle_route_requires_effective_world()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPool::connect_lazy("postgres://localhost/unused")?;
        for (primary, legacy, expected) in [
            (Some("true"), Some("0"), StatusCode::NOT_FOUND),
            (None, None, StatusCode::NOT_FOUND),
            // The enabled route still refuses an unauthenticated POST without CSRF.
            (None, Some("1"), StatusCode::FORBIDDEN),
        ] {
            let app = mount_configured(Router::new(), pool.clone(), &|key| match key {
                "OTERYN_ADMIN_PANEL" | "OTERYN_DAILY_PUZZLES_ENABLED" => Some("true".into()),
                "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
                "OTERYN_WORLD_ENABLED" => primary.map(Into::into),
                "PORTAL_WORLD_ENABLED" => legacy.map(Into::into),
                _ => None,
            })?;
            let response = app
                .oneshot(
                    Request::post("/admin/puzzles/publish")
                        .header("host", "staff.test")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), expected);
        }
        Ok(())
    }
    #[tokio::test]
    async fn configured_fixed_sets_use_the_supplied_operator_settings()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPool::connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
        for (world, expected) in [
            (None, StatusCode::NOT_FOUND),
            (Some("invalid"), StatusCode::NOT_FOUND),
            (Some("true"), StatusCode::FORBIDDEN),
        ] {
            let app = mount_configured(Router::new(), pool.clone(), &|key| match key {
                "OTERYN_ADMIN_PANEL" | "OTERYN_COLLECTION_SETS_ENABLED" => Some("true".into()),
                "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
                "OTERYN_WORLD_ENABLED" => world.map(Into::into),
                "OTERYN_MFA_KEY" => Some("01".repeat(32).into()),
                _ => None,
            })?;
            let response = app
                .oneshot(
                    Request::post("/admin/collection/fixed-sets")
                        .header("host", "staff.test")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), expected);
        }
        Ok(())
    }
}
