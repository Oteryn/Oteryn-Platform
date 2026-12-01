//! Composition boundary for the separate minigame publication routers.

use axum::{Router, http::Extensions};
use oteryn_admin::rbac::Permission;
use oteryn_admin::{
    audit::{self, AuditContext, Entry},
    rbac::{CheckContext, MutationAuthorization},
};
use oteryn_minigames::puzzles::{self, Publication, PublicationAuthority};
use sqlx::PgPool;

/// Mount the editorial routes under the staff host, MFA, RBAC and CSRF guard.
pub(crate) fn mount(app: Router, pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    let puzzles = puzzles::configured_publication_router(
        pool.clone(),
        PuzzleEditor::from_guard,
        |routes, _| Ok::<_, std::convert::Infallible>(routes),
    )?;
    let fixed_sets =
        oteryn_minigames::collection_pvp::fixed_sets::configured_operator_routes(pool.clone())
            .map(|routes| (routes, Permission::ActivateStoreCatalog));
    crate::operator_routes::mount(
        app,
        pool,
        Some((puzzles, Permission::PublishWiki)),
        fixed_sets,
        &|key| std::env::var(key).ok(),
    )
}

struct PuzzleEditor {
    context: CheckContext,
    authorization: MutationAuthorization,
}

impl PuzzleEditor {
    fn from_guard(extensions: &Extensions) -> Option<Self> {
        Some(Self {
            context: *extensions.get::<CheckContext>()?,
            authorization: extensions.get::<MutationAuthorization>()?.clone(),
        })
    }
}

impl PublicationAuthority for PuzzleEditor {
    fn account(&self) -> uuid::Uuid {
        self.context.account
    }

    async fn authorize_and_audit(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        publication: &Publication,
    ) -> Result<(), puzzles::Error> {
        self.authorization
            .check_in(tx, self.context, Permission::PublishWiki)
            .await
            .map_err(|error| match error {
                oteryn_admin::rbac::Error::Storage(error) => puzzles::Error::Database(error),
                _ => puzzles::Error::Forbidden,
            })?;
        audit::append(
            tx,
            Entry {
                context: AuditContext {
                    actor: Some(self.context.account),
                    request_id: oteryn_core::new_id(),
                },
                action: "puzzles.daily.published",
                target: &publication.id.to_string(),
                before: serde_json::Value::Null,
                after: serde_json::json!({
                    "date": publication.day.to_string(),
                    "kind": publication.kind.key(),
                    "world": publication.world_version,
                }),
            },
        )
        .await
        .map_err(|_| puzzles::Error::Unavailable)?;
        Ok(())
    }
}
