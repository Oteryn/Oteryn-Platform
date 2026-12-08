use axum::{Extension, Router};
use oteryn_characters::badges::{
    self, Error,
    feed::{AchievementFeed, EarnedAchievement, FeedView},
};
use oteryn_community::{
    families::{
        self, ServingConfig,
        achievement_feed::{ReadContract, Refusal, ViewerScope, read_on},
    },
    privacy, profiles,
};
use sqlx::{PgConnection, PgPool};
use std::{future::Future, pin::Pin, sync::Arc};
use uuid::Uuid;

struct CommunityFeed(ServingConfig);

impl AchievementFeed for CommunityFeed {
    fn read<'a>(
        &'a self,
        owner: Uuid,
        character: Uuid,
        // LocalEvidence has already checked this stored selection fence while
        // holding the restore, account, issuance and roster locks. The feed
        // independently proves this subject's current Game ownership cut.
        _ownership_generation: &'a str,
        connection: &'a mut PgConnection,
    ) -> Pin<Box<dyn Future<Output = Result<FeedView, Error>> + Send + 'a>> {
        Box::pin(async move {
            let evidence = read_on(
                connection,
                ViewerScope {
                    account: owner,
                    config: &self.0,
                },
                character,
            )
            .await
            .map_err(|error| match error {
                Refusal::OutsideScope => Error::Denied,
                Refusal::Unavailable => Error::Unavailable,
            })?;
            let last_updated_at = evidence.last_complete_at;
            let seconds = |value: String| value.parse().map_err(|_| Error::Unavailable);
            Ok(match evidence.contract {
                ReadContract::Complete {
                    catalogue_revision,
                    updated_at,
                    ..
                } => FeedView::Complete {
                    catalogue_revision,
                    updated_at: seconds(updated_at)?,
                    earned: evidence
                        .catalogue
                        .into_iter()
                        .map(|row| EarnedAchievement {
                            achievement_id: row.achievement_id,
                            name: row.name,
                            featureable: row.featureable,
                        })
                        .collect(),
                },
                ReadContract::Partial { updated_at, .. } => FeedView::Partial {
                    updated_at: seconds(updated_at)?,
                    last_updated_at,
                },
                ReadContract::Unavailable { .. } => FeedView::Unavailable { last_updated_at },
            })
        })
    }
}

pub fn mount(app: Router, db: PgPool) -> Router {
    let service = badges::http::configured(db.clone());
    mount_with_service(app, db, service)
}

pub(crate) fn mount_with_service(
    app: Router,
    db: PgPool,
    mut service: badges::Service<badges::LocalEvidence>,
) -> Router {
    // The existing badge master switch defaults off and gates both owner routes.
    if service.enabled {
        service.evidence = service
            .evidence
            .with_achievement_feed(Arc::new(CommunityFeed(families::configured_serving())));
    }
    let service = Arc::new(service);
    app.layer(Extension(service.clone()))
        .merge(profiles::router_with_badges(
            db.clone(),
            profiles::enabled(),
            Arc::new(privacy::Authority::configured(db)),
            service,
            std::env::var("PORTAL_PUBLIC_RANKINGS_ENABLED").as_deref() == Ok("true"),
        ))
}
