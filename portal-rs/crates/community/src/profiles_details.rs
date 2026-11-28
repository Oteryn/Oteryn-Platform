//! Narrow read interface for accepted G-4 families. No identity is a public URL.
use super::Unavailable;
use oteryn_characters::badges::{Evidence, Service};
use sqlx::{PgConnection, PgPool};
use std::{future::Future, pin::Pin, time::Duration};
use uuid::Uuid;

#[derive(Debug, Clone, Default)]
pub struct Visibility {
    pub guild: bool,
    pub house: bool,
    pub skills: bool,
    pub deaths: bool,
    /// Plain text from the current Platform preference, never HTML.
    pub comment: Option<String>,
}
#[derive(Debug, Clone)]
pub struct Subject {
    pub character_id: String,
    pub world_id: String,
    pub epoch: String,
}
#[derive(Debug, Clone, Default)]
pub struct Details {
    pub guild: Option<(String, String)>,
    pub house: Option<String>,
    /// Magic, fist, club, sword, axe, distance, shielding, fishing, in that order.
    pub skills: Option<[u16; 8]>,
    pub deaths: Option<Vec<Death>>,
}
#[derive(Debug, Clone)]
pub struct Death {
    pub occurred_at: i64,
    pub level: u32,
}
pub type DetailsFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Details, Unavailable>> + Send + 'a>>;
/// The adapter must use accepted G-4 facts at the subject's current epoch, with a
/// complete watermark at most 29 seconds old (at most 1 second in the future).
/// It must recheck the global epoch fence, World and name-handoff barrier.
/// None means unavailable, not an authoritative empty record. Deaths require
/// occurrence IDs internally, descending (time, id), unique and bounded to 20.
/// Historical killer names cannot prove current identity and are never rendered.
/// House owner names cannot establish a persistent ownership join.
/// Equipment, outfit and achievements have no public representation here.
pub trait PublicDetails: Send + Sync {
    fn current<'a>(&'a self, subject: &'a Subject) -> DetailsFuture<'a>;
}
#[derive(Debug)]
pub struct MissingDetails;
impl PublicDetails for MissingDetails {
    fn current<'a>(&'a self, _: &'a Subject) -> DetailsFuture<'a> {
        Box::pin(async { Err(Unavailable) })
    }
}

type BadgeValues = Vec<(String, i64)>;

/// The account id is resolved internally. The concrete reader is also used by
/// the account badges page, so serving follows its current evidence policy.
pub(super) trait Selections: Send + Sync {
    fn public_badges(&self, owner: Uuid, profile: Uuid) -> SelectionFuture<'_, BadgeValues>;
    fn loyalty_character(&self, owner: Uuid) -> SelectionFuture<'_, Option<Uuid>>;
}
type SelectionFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

impl<E: Evidence> Selections for Service<E> {
    fn public_badges(&self, owner: Uuid, profile: Uuid) -> SelectionFuture<'_, BadgeValues> {
        Box::pin(async move {
            self.public(owner, profile)
                .await
                .map(|public| public.badges)
                .unwrap_or_default()
        })
    }

    fn loyalty_character(&self, owner: Uuid) -> SelectionFuture<'_, Option<Uuid>> {
        Box::pin(async move { Service::loyalty_character(self, owner).await.ok().flatten() })
    }
}

/// A candidate selection is never itself permission to publish. Its row
/// version lets the final profile fence discard changes during revalidation.
pub(super) type BadgeCandidate = (Uuid, String, String);

pub(super) async fn badge_candidate(
    db: &mut PgConnection,
    profile: Uuid,
    world: &str,
    name: &str,
) -> Result<Option<BadgeCandidate>, sqlx::Error> {
    let rows = sqlx::query_as(
        "SELECT s.account_id,s.xmin::text,owner_snapshot.xmin::text
         FROM account_characters c
         JOIN account_badge_selections s ON s.account_id=c.account_id AND s.profile_id=c.character_id
         JOIN account_character_snapshots owner_snapshot ON owner_snapshot.account_id=c.account_id
             AND NOT owner_snapshot.invalid
         JOIN account_character_feed f ON f.id=1 AND f.highest_epoch=f.watermark_epoch
             AND f.highest_epoch=owner_snapshot.projection_epoch AND f.source_authority=owner_snapshot.source_authority
             AND f.complete_through BETWEEN floor(extract(epoch FROM statement_timestamp()))::bigint-29
                                       AND floor(extract(epoch FROM statement_timestamp()))::bigint+1
         WHERE c.character_id=$1 AND c.world_id::text=$2 AND c.name=$3
           AND c.availability='AVAILABLE' AND cardinality(s.badge_keys)>0
         LIMIT 2",
    )
    .bind(profile)
    .bind(world)
    .bind(name)
    .fetch_all(db)
    .await?;
    let mut rows = rows.into_iter();
    let first = rows.next();
    Ok(first.filter(|_| rows.next().is_none()))
}

pub(super) async fn profile_badges(
    db: &PgPool,
    selections: &dyn Selections,
    id: &str,
    world: &str,
    name: &str,
) -> Option<(Uuid, BadgeCandidate, BadgeValues)> {
    let profile = Uuid::parse_str(id).ok()?;
    tokio::time::timeout(Duration::from_secs(1), async {
        let candidate = {
            let mut connection = db.acquire().await.ok()?;
            badge_candidate(&mut connection, profile, world, name)
                .await
                .ok()??
        };
        let values = selections.public_badges(candidate.0, profile).await;
        (!values.is_empty()).then_some((profile, candidate, values))
    })
    .await
    .ok()
    .flatten()
}
