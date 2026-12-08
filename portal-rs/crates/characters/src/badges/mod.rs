//! Explicit profile selections. Missing authority or source facts never imply eligibility.
use sqlx::{PgConnection, PgPool};
use std::{collections::BTreeSet, future::Future, pin::Pin};
use uuid::Uuid;

mod evidence;
pub use evidence::LocalEvidence;
pub mod feed;
pub mod http;
use feed::{AchievementFeed, FeedView};
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("feature disabled")]
    Disabled,
    #[error("invalid selection")]
    Invalid,
    #[error("selection denied")]
    Denied,
    #[error("selection changed")]
    Conflict,
    #[error("facts unavailable")]
    Unavailable,
}
impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    pub badges: Vec<String>,
    pub achievements: Vec<String>,
    pub profile: Option<Uuid>,
    pub loyalty: Option<Uuid>,
}
#[derive(Debug, Clone)]
pub struct Character {
    pub id: Uuid,
    pub owner: Uuid,
    pub name: String,
    /// Durable ownership generation, not a display name or family watermark.
    pub ownership: String,
    pub public: bool,
    /// Legacy roster field retained for callers inspecting roster availability.
    /// Achievement eligibility is established exclusively by the feed.
    pub earned: Option<BTreeSet<String>>,
}
pub const PREMIUM_BADGE: &str = "premium";
const BADGE_KEYS: [&str; 5] = [
    "account-age",
    "loyalty",
    "total-levels",
    "all-professions",
    PREMIUM_BADGE,
];

#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// Server-computed eligible badges; values are whole years, points, levels or a Premium status bit.
    pub badges: Vec<(String, i64)>,
    pub characters: Vec<Character>,
    /// An omitted character is definitive only when the adapter supplies a complete roster.
    pub roster_complete: bool,
}
impl Facts {
    fn badge_value(&self, key: &str) -> Option<i64> {
        let mut values = self.badges.iter().filter(|(badge, _)| badge == key);
        let (_, value) = values.next()?;
        (*value >= 0 && values.next().is_none()).then_some(*value)
    }

    fn premium_active(&self) -> Option<bool> {
        match self.badge_value(PREMIUM_BADGE)? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    fn badge_unavailable(&self, key: &str) -> bool {
        if key == PREMIUM_BADGE {
            self.premium_active().is_none()
        } else {
            self.badge_value(key).is_none()
        }
    }

    fn saved_badges_unavailable(&self, keys: &[String]) -> bool {
        keys.iter()
            .any(|key| BADGE_KEYS.contains(&key.as_str()) && self.badge_unavailable(key))
    }

    fn saved_character_unavailable(&self, id: Option<Uuid>) -> bool {
        id.filter(|id| valid_id(*id)).is_some_and(|id| {
            let mut rows = self.characters.iter().filter(|row| row.id == id);
            match rows.next() {
                Some(row) => row.ownership.is_empty() || rows.next().is_some(),
                None => !self.roster_complete,
            }
        })
    }
}
/// T45/G-4 adapter must lock current ownership and privacy through this connection.
/// It must refuse stale, ambiguous, transferred or incomplete data. Levels must cover
/// all owned characters/professions; loyalty must use consumed Premium ledger days.
/// No public projection or client-supplied fact can implement this authority.
pub trait Evidence: Send + Sync {
    fn achievement_feed(&self) -> Option<&dyn AchievementFeed> {
        None
    }

    fn load<'a>(
        &'a self,
        account: Uuid,
        connection: &'a mut PgConnection,
    ) -> Pin<Box<dyn Future<Output = Result<Facts, Error>> + Send + 'a>>;
}
fn valid_id(id: Uuid) -> bool {
    id.get_version_num() == 7 && id.get_variant() == uuid::Variant::RFC4122
}
fn character(facts: &Facts, id: Uuid) -> Result<&Character, Error> {
    let mut rows = facts.characters.iter().filter(|c| c.id == id);
    let row = rows.next().ok_or(Error::Denied)?;
    if rows.next().is_some() || !valid_id(id) || !row.public || row.ownership.is_empty() {
        return Err(Error::Denied);
    }
    Ok(row)
}
fn validate(
    selection: &Selection,
    facts: &Facts,
) -> Result<(Option<String>, Option<String>), Error> {
    let subjects = validate_structure(selection, facts)?;
    if selection
        .badges
        .iter()
        .any(|key| key != PREMIUM_BADGE && facts.badge_unavailable(key))
    {
        return Err(Error::Unavailable);
    }
    Ok(subjects)
}

fn validate_structure(
    selection: &Selection,
    facts: &Facts,
) -> Result<(Option<String>, Option<String>), Error> {
    if selection.badges.len() > 4
        || selection.achievements.len() > 5
        || selection.badges.iter().collect::<BTreeSet<_>>().len() != selection.badges.len()
        || selection.achievements.iter().collect::<BTreeSet<_>>().len()
            != selection.achievements.len()
    {
        return Err(Error::Invalid);
    }
    for key in &selection.badges {
        if !BADGE_KEYS.contains(&key.as_str()) {
            return Err(Error::Invalid);
        }
    }
    for key in &selection.achievements {
        let slug = key
            .strip_prefix("oteryn:achievement/")
            .ok_or(Error::Invalid)?;
        if key.len() > 160
            || slug.split('_').any(|part| {
                part.is_empty()
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            })
        {
            return Err(Error::Invalid);
        }
    }
    let profile = selection
        .profile
        .map(|id| character(facts, id))
        .transpose()?;
    let loyalty = selection
        .loyalty
        .map(|id| character(facts, id))
        .transpose()?;
    Ok((
        profile.map(|c| c.ownership.clone()),
        loyalty.map(|c| c.ownership.clone()),
    ))
}

#[derive(Debug)]
pub struct Service<E> {
    pub pool: PgPool,
    pub enabled: bool,
    pub evidence: E,
}
#[derive(Debug, Clone)]
pub struct OwnerView {
    pub selection: Selection,
    pub facts: Facts,
    pub version: i64,
    pub editable: bool,
    pub achievements: Option<FeedView>,
}
/// Public achievement data contains display names and availability only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeaturedAchievements {
    Names(Vec<String>),
    Unavailable { last_updated_at: Option<i64> },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublicView {
    pub badges: Vec<(String, i64)>,
    pub achievements: Option<FeaturedAchievements>,
}

type Stored = (
    Vec<String>,
    Vec<String>,
    Option<Uuid>,
    Option<String>,
    Option<Uuid>,
    Option<String>,
    i64,
);
fn saved_achievement_subject<'a>(stored: &Stored, facts: &'a Facts) -> Option<&'a Character> {
    let subject = character(facts, stored.2.filter(|_| !stored.1.is_empty())?).ok()?;
    (stored.3.as_deref() == Some(subject.ownership.as_str())).then_some(subject)
}

type SessionCheck<'a> = Pin<Box<dyn Future<Output = Result<bool, sqlx::Error>> + Send + 'a>>;

enum SelectionRead {
    Owner,
    Public,
    LoyaltyRanking,
}

impl<E: Evidence> Service<E> {
    async fn begin(&self, account: Uuid) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        if !valid_id(account) {
            return Err(Error::Denied);
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(account)
                .fetch_optional(&mut *tx)
                .await?;
        if status.as_deref() != Some("active") {
            return Err(Error::Denied);
        }
        Ok(tx)
    }
    async fn stored(connection: &mut PgConnection, account: Uuid) -> Result<Stored, Error> {
        Ok(sqlx::query_as("SELECT badge_keys,achievement_keys,profile_id,profile_ownership,loyalty_id,loyalty_ownership,version FROM account_badge_selections WHERE account_id=$1")
            .bind(account).fetch_optional(connection).await?.unwrap_or_default())
    }
    pub async fn owner(&self, account: Uuid) -> Result<OwnerView, Error> {
        self.read_selection(account, SelectionRead::Owner).await
    }

    async fn read_selection(&self, account: Uuid, read: SelectionRead) -> Result<OwnerView, Error> {
        let mut tx = self.begin(account).await?;
        let facts = self.evidence.load(account, &mut tx).await?;
        if facts
            .characters
            .iter()
            .any(|character| character.owner != account)
        {
            return Err(Error::Denied);
        }
        let stored = Self::stored(&mut tx, account).await?;
        // The editor must not render a default selection when ownership is
        // unverified. Public consumers suppress it via validation below.
        if matches!(read, SelectionRead::Owner)
            && (facts.saved_character_unavailable(stored.2)
                || facts.saved_character_unavailable(stored.4))
        {
            return Err(Error::Unavailable);
        }
        let saved_badges_unavailable = facts.saved_badges_unavailable(&stored.0);
        let saved_subject = saved_achievement_subject(&stored, &facts);
        let selection = Selection {
            badges: stored.0,
            achievements: stored.1,
            profile: stored.2,
            loyalty: stored.4,
        };
        let selection = match validate_structure(&selection, &facts) {
            Ok((p, l)) if p == stored.3 && l == stored.5 => selection,
            _ => Selection::default(),
        };
        let include_achievements = !matches!(read, SelectionRead::LoyaltyRanking);
        let achievements = if include_achievements {
            let subject = saved_subject
                .or_else(|| selection.profile.and_then(|id| character(&facts, id).ok()));
            match (self.evidence.achievement_feed(), subject) {
                (Some(feed), Some(subject)) => Some(
                    feed.read(account, subject.id, &subject.ownership, &mut tx)
                        .await
                        .unwrap_or(FeedView::Unavailable {
                            last_updated_at: None,
                        }),
                ),
                _ => None,
            }
        } else {
            None
        };
        let saved_achievements_unavailable = include_achievements
            && saved_subject.is_some()
            && !matches!(achievements, Some(FeedView::Complete { .. }));
        let editable = !saved_badges_unavailable && !saved_achievements_unavailable;
        tx.commit().await?;
        Ok(OwnerView {
            selection,
            facts,
            version: stored.6,
            editable,
            achievements,
        })
    }

    /// Compatibility for badge-only callers. Achievement edits require a version.
    pub async fn save(
        &self,
        account: Uuid,
        selection: &Selection,
        live_in: impl for<'a> FnOnce(&'a mut PgConnection) -> SessionCheck<'a> + Send,
    ) -> Result<(), Error> {
        self.save_selection(account, selection, None, live_in).await
    }

    /// Caller must authenticate the browser session and verify synchronizer CSRF.
    pub async fn save_versioned(
        &self,
        account: Uuid,
        selection: &Selection,
        version: i64,
        live_in: impl for<'a> FnOnce(&'a mut PgConnection) -> SessionCheck<'a> + Send,
    ) -> Result<(), Error> {
        self.save_selection(account, selection, Some(version), live_in)
            .await
    }

    async fn save_selection(
        &self,
        account: Uuid,
        selection: &Selection,
        version: Option<i64>,
        live_in: impl for<'a> FnOnce(&'a mut PgConnection) -> SessionCheck<'a> + Send,
    ) -> Result<(), Error> {
        let mut tx = self.begin(account).await?;
        let facts = self.evidence.load(account, &mut tx).await?;
        if facts
            .characters
            .iter()
            .any(|character| character.owner != account)
        {
            return Err(Error::Denied);
        }
        let stored = Self::stored(&mut tx, account).await?;
        if facts.saved_badges_unavailable(&stored.0)
            || facts.saved_character_unavailable(stored.2)
            || facts.saved_character_unavailable(stored.4)
        {
            return Err(Error::Unavailable);
        }
        let (profile, loyalty) = validate(selection, &facts)?;
        if selection.badges.iter().any(|key| key == PREMIUM_BADGE)
            && !stored.0.iter().any(|key| key == PREMIUM_BADGE)
        {
            match facts.premium_active() {
                Some(true) => {}
                Some(false) => return Err(Error::Denied),
                None => return Err(Error::Unavailable),
            }
        }
        // A stale form that resubmits the stored selection changes nothing, so it
        // is a no-op after the usual checks; any other stale save is a conflict.
        let unchanged = stored.0 == selection.badges
            && stored.1 == selection.achievements
            && stored.2 == selection.profile
            && stored.3 == profile
            && stored.4 == selection.loyalty
            && stored.5 == loyalty;
        let stale = version.is_some_and(|version| version != stored.6);
        if stale && !unchanged {
            return Err(Error::Conflict);
        }
        if version.is_none() && (!selection.achievements.is_empty() || !stored.1.is_empty()) {
            return Err(Error::Conflict);
        }
        let subject = if selection.achievements.is_empty() {
            None
        } else {
            Some(character(&facts, selection.profile.ok_or(Error::Denied)?)?)
        };
        // Moving a selection also replaces the old subject's achievements.
        // Require its feed unless the same subject is checked below.
        if let Some(previous) = saved_achievement_subject(&stored, &facts)
            .filter(|previous| subject.is_none_or(|next| next.id != previous.id))
        {
            self.complete_achievements(account, previous, &mut tx)
                .await?;
        }
        if let Some(subject) = subject {
            let earned = self
                .complete_achievements(account, subject, &mut tx)
                .await?;
            if selection.achievements.iter().any(|key| {
                !earned
                    .iter()
                    .any(|row| row.featureable && row.achievement_id == *key)
            }) {
                return Err(Error::Denied);
            }
        }
        if !stale {
            sqlx::query("INSERT INTO account_badge_selections(account_id,badge_keys,achievement_keys,profile_id,profile_ownership,loyalty_id,loyalty_ownership,version) VALUES($1,$2,$3,$4,$5,$6,$7,1) ON CONFLICT(account_id) DO UPDATE SET badge_keys=$2,achievement_keys=$3,profile_id=$4,profile_ownership=$5,loyalty_id=$6,loyalty_ownership=$7,updated_at=now(),version=account_badge_selections.version+1")
                .bind(account).bind(&selection.badges).bind(&selection.achievements).bind(selection.profile).bind(profile).bind(selection.loyalty).bind(loyalty).execute(&mut *tx).await?;
        }
        if !live_in(&mut tx).await? {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(())
    }
    async fn complete_achievements(
        &self,
        account: Uuid,
        subject: &Character,
        connection: &mut PgConnection,
    ) -> Result<Vec<feed::EarnedAchievement>, Error> {
        let feed = self.evidence.achievement_feed().ok_or(Error::Unavailable)?;
        match feed
            .read(account, subject.id, &subject.ownership, connection)
            .await?
        {
            FeedView::Complete { earned, .. } => Ok(earned),
            _ => Err(Error::Unavailable),
        }
    }

    /// Trusted profile resolver supplies the owner; callers never accept it from public input.
    pub async fn public(&self, owner: Uuid, profile: Uuid) -> Result<PublicView, Error> {
        let view = self.read_selection(owner, SelectionRead::Public).await?;
        if view.selection.profile != Some(profile) {
            return Ok(PublicView::default());
        }
        let featured_feed = view
            .achievements
            .filter(|_| !view.selection.achievements.is_empty());
        let achievements = featured_feed.map(|feed| match feed {
            FeedView::Complete { earned, .. } => FeaturedAchievements::Names(
                view.selection
                    .achievements
                    .iter()
                    .take(5)
                    .filter_map(|key| {
                        earned
                            .iter()
                            .find(|row| row.featureable && row.achievement_id == *key)
                            .map(|row| row.name.clone())
                    })
                    .collect(),
            ),
            FeedView::Partial {
                last_updated_at, ..
            }
            | FeedView::Unavailable { last_updated_at } => {
                FeaturedAchievements::Unavailable { last_updated_at }
            }
        });
        let premium_active = view.facts.premium_active() == Some(true);
        Ok(PublicView {
            achievements,
            badges: view
                .facts
                .badges
                .iter()
                .filter(|(key, _)| {
                    view.selection.badges.contains(key)
                        && view.facts.badge_value(key).is_some()
                        && (key != PREMIUM_BADGE || premium_active)
                })
                .cloned()
                .collect(),
        })
    }
    /// Ranking consumers revalidate this before each materialization/serve.
    pub async fn loyalty_character(&self, owner: Uuid) -> Result<Option<Uuid>, Error> {
        Ok(self
            .read_selection(owner, SelectionRead::LoyaltyRanking)
            .await?
            .selection
            .loyalty)
    }
}
