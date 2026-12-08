//! Private, ownership-fenced view of the local Game achievement projection.
use super::Error;
use sqlx::PgConnection;
use std::{future::Future, pin::Pin};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarnedAchievement {
    pub achievement_id: String,
    pub name: String,
    pub featureable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedView {
    Complete {
        catalogue_revision: String,
        updated_at: i64,
        earned: Vec<EarnedAchievement>,
    },
    Partial {
        updated_at: i64,
        last_updated_at: Option<i64>,
    },
    Unavailable {
        last_updated_at: Option<i64>,
    },
}

/// The adapter uses the caller's transaction to verify current Game ownership,
/// the subject revision floor and the active catalogue. Earned entries belong
/// to the subject's current account. Last complete times are generation-scoped.
pub trait AchievementFeed: Send + Sync {
    fn read<'a>(
        &'a self,
        owner: Uuid,
        character: Uuid,
        ownership_generation: &'a str,
        connection: &'a mut PgConnection,
    ) -> Pin<Box<dyn Future<Output = Result<FeedView, Error>> + Send + 'a>>;
}
