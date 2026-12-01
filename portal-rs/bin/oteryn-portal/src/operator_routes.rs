//! Composition boundary for the separate minigame publication routers.

use axum::{Router, http::Extensions};
use oteryn_admin::{
    audit::{self, AuditContext, Entry},
    rbac::{CheckContext, Error as RbacError, MutationAuthorization, Permission},
    web::configured_guard_from,
};
use oteryn_minigames::puzzles::{self, Publication, PublicationAuthority, PublicationDirectories};
use sqlx::{PgPool, Postgres, Transaction};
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
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let enabled = |key| lookup(key).as_deref() == Some("true");
    let directory = |key| {
        lookup(key)
            .filter(|value| !value.is_empty())
            .map(Into::into)
    };
    let world = lookup("OTERYN_WORLD_ENABLED");
    let legacy_world = lookup("PORTAL_WORLD_ENABLED");
    let world_enabled = (world.is_some() || legacy_world.is_some())
        && world.as_deref().is_none_or(|value| value == "true")
        && legacy_world.as_deref().is_none_or(|value| value == "1");
    let puzzles = (enabled("OTERYN_DAILY_PUZZLES_ENABLED") && world_enabled).then(|| {
        let world = oteryn_world::WorldStore::new(
            pool.clone(),
            oteryn_world::WorldOptions { enabled: true },
        );
        (
            puzzles::publication_router(
                pool.clone(),
                world,
                puzzles::Flags {
                    daily_puzzles: true,
                },
                PublicationDirectories {
                    atlas: directory("OTERYN_ATLAS_DIRECTORY"),
                    sprites: directory("OTERYN_PUZZLE_SPRITES_DIRECTORY"),
                },
                PuzzlePublisher::from_guard,
            ),
            PUZZLE_PERMISSION,
        )
    });
    let fixed_sets = enabled("OTERYN_COLLECTION_SETS_ENABLED")
        .then(|| {
            oteryn_minigames::collection_pvp::fixed_sets::configured_operator_routes(pool.clone())
        })
        .flatten()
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
