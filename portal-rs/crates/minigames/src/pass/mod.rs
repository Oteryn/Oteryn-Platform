//! Season passes use verified journal/portal facts. Rewards are Premium days, or
//! cosmetics once the Game contract can deliver them.
//! Definitions are immutable; browser requests cannot submit progress or prices.
mod operator;
mod platform;
mod repository;
pub mod web;
pub use repository::Passes;

const PUZZLES_SOLVED: &str = "daily_puzzles.solved";
use oteryn_store::premium::{PASS_REWARD_MAX_DAYS, PASS_SEASON_MAX_DAYS};
use sqlx::{Postgres, Transaction};
use std::future::Future;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Default)]
pub struct Flags {
    pub enabled: bool,
    pub paid: bool,
    pub rewards: bool,
}
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("season pass is disabled")]
    Disabled,
    #[error("invalid season pass input")]
    Invalid,
    #[error("season pass access denied")]
    Denied,
    #[error("season pass operation conflicts")]
    Conflict,
    #[error("a season pass reward cannot be delivered now")]
    RewardsUnavailable,
    #[error("the reward would exceed the account's Premium time limit")]
    PremiumLimit,
    #[error("publishing Premium rewards needs the Premium permission")]
    PremiumPermission,
    #[error("season pass dependency is unavailable")]
    Unavailable,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}
pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Journal,
    Portal,
}
impl Source {
    pub fn key(self) -> &'static str {
        match self {
            Self::Journal => "journal",
            Self::Portal => "portal",
        }
    }
}
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Challenge {
    pub id: Uuid,
    pub source: Source,
    pub metric: String,
    pub target: i64,
    pub xp: i64,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RewardKind {
    #[default]
    Cosmetic,
    PremiumTime,
}
impl RewardKind {
    pub fn key(self) -> &'static str {
        match self {
            Self::Cosmetic => "COSMETIC",
            Self::PremiumTime => "PREMIUM_TIME",
        }
    }
    /// Cosmetics wait for the Game contract, so only Premium days arrive.
    pub fn has_delivery(self) -> bool {
        self == Self::PremiumTime
    }
}
const PREMIUM_KEY: &str = "premium_time";
const PREMIUM_REVISION: &str = "1";
fn premium_key() -> String {
    PREMIUM_KEY.into()
}
fn premium_revision() -> String {
    PREMIUM_REVISION.into()
}
/// A Premium reward may leave out the grant fields, because they are fixed. A
/// cosmetic that leaves them out is refused by [`Season::validate`].
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reward {
    pub id: Uuid,
    pub paid: bool,
    pub xp: i64,
    #[serde(default)]
    pub kind: RewardKind,
    #[serde(default = "premium_key")]
    pub grant_key: String,
    #[serde(default = "premium_revision")]
    pub grant_revision: String,
    #[serde(default)]
    pub premium_days: Option<i32>,
}
impl Reward {
    fn valid_grant(&self) -> bool {
        match self.kind {
            RewardKind::Cosmetic => {
                self.premium_days.is_none()
                    && self.grant_key != PREMIUM_KEY
                    && key(&self.grant_key)
                    && wire_revision(&self.grant_revision)
            }
            RewardKind::PremiumTime => {
                self.premium_days
                    .is_some_and(|days| (1..=PASS_REWARD_MAX_DAYS).contains(&days))
                    && self.grant_key == PREMIUM_KEY
                    && self.grant_revision == PREMIUM_REVISION
            }
        }
    }
}
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Season {
    pub id: Uuid,
    #[serde(deserialize_with = "parse_timestamp")]
    pub starts_at: OffsetDateTime,
    #[serde(deserialize_with = "parse_timestamp")]
    pub ends_at: OffsetDateTime,
    pub price: i64,
    pub challenges: Vec<Challenge>,
    pub rewards: Vec<Reward>,
}
fn parse_timestamp<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<OffsetDateTime, D::Error> {
    let value = <String as serde::Deserialize>::deserialize(deserializer)?;
    OffsetDateTime::parse(&value, &time::format_description::well_known::Rfc3339)
        .map_err(serde::de::Error::custom)
}

impl Season {
    pub fn validate(&self) -> Result<()> {
        let duration = self.ends_at - self.starts_at;
        if !valid_id(self.id)
            || !(time::Duration::days(42)..=time::Duration::days(56)).contains(&duration)
            || self.price <= 0
            || self.challenges.is_empty()
            || self.challenges.len() > 200
            || self.rewards.is_empty()
            || self.rewards.len() > 200
        {
            return Err(Error::Invalid);
        }
        let mut ids = std::collections::HashSet::new();
        let mut total = 0_i64;
        for c in &self.challenges {
            if !valid_id(c.id) || !ids.insert(c.id) || !key(&c.metric) || c.target <= 0 || c.xp <= 0
            {
                return Err(Error::Invalid);
            }
            total = total.checked_add(c.xp).ok_or(Error::Invalid)?;
        }
        let mut days = 0;
        for r in &self.rewards {
            if !valid_id(r.id) || !ids.insert(r.id) || r.xp <= 0 || r.xp > total || !r.valid_grant()
            {
                return Err(Error::Invalid);
            }
            // At most 200 rewards of 30 days each, so this cannot overflow.
            days += r.premium_days.unwrap_or(0);
        }
        if days > PASS_SEASON_MAX_DAYS {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}
fn valid_id(id: Uuid) -> bool {
    id.get_version_num() == 7 && id.get_variant() == uuid::Variant::RFC4122
}
/// Store receipts use UUIDv7. A Premium grant uses its fixed UUIDv8 request.
fn delivery_id(id: Uuid) -> bool {
    matches!(id.get_version_num(), 7 | 8) && id.get_variant() == uuid::Variant::RFC4122
}
fn key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && (s.as_bytes()[0].is_ascii_lowercase() || s.as_bytes()[0].is_ascii_digit())
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._:-".contains(&c))
}
fn wire_revision(s: &str) -> bool {
    s.parse::<u64>()
        .is_ok_and(|value| value > 0 && value.to_string() == s)
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub id: Uuid,
    pub account: Uuid,
    pub season: Uuid,
    pub challenge: Uuid,
    pub source: Source,
    pub metric: String,
    pub amount: i64,
    pub occurred_at: OffsetDateTime,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub xp: i64,
    pub paid: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claim {
    pub operation: Uuid,
    pub delivery: Uuid,
}

/// Trusted adapters validate account eligibility. Mutations must hold the
/// ownership/erasure/restore fence until the caller transaction ends. Unknown
/// authority denies. Progress adapters verify immutable source bytes, custody,
/// completion, catalog revision and event identity, never browser assertions.
pub trait Authority: Send + Sync {
    fn account(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Apply account eligibility to the overview's read-only snapshot.
    fn account_snapshot(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Whether this person may publish. A season with Premium rewards also needs
    /// `products.premium.manage`, and this call does not see the season, so an
    /// implementation must require it unless its seasons never give Premium.
    fn publish(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        actor: Uuid,
    ) -> impl Future<Output = Result<()>> + Send;
    fn event(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        event: &Event,
    ) -> impl Future<Output = Result<()>> + Send;
}
/// The adapter issues a nontransferable entitlement in the caller's transaction.
/// Premium days go to the Premium ledger that the Game snapshot reads. A cosmetic
/// also needs its DELIVER outbox on the store wire; until the Store has that API,
/// the production adapter refuses cosmetics. The operation is idempotent and its
/// ID is not a Game delivery receipt. No local item or direct Game writes.
pub trait Rewards: Send + Sync {
    /// Whether `enqueue` can deliver this kind at all.
    fn delivers(&self, kind: RewardKind) -> bool;
    fn enqueue(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        season: Uuid,
        operation: Uuid,
        reward: &Reward,
    ) -> impl Future<Output = Result<Uuid>> + Send;
}
pub trait Payment: Send + Sync {
    fn debit(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        operation: Uuid,
        amount: i64,
    ) -> impl Future<Output = Result<()>> + Send;
}
#[derive(Debug)]
pub struct Wallet<A, B, H>(oteryn_wallet::Ledger<A, B, H>);
impl<
    A: oteryn_wallet::AccountStateReader,
    B: oteryn_wallet::TransferBlockCheck,
    H: oteryn_wallet::AuditHook,
> Wallet<A, B, H>
{
    pub fn new(ledger: oteryn_wallet::Ledger<A, B, H>) -> Self {
        Self(ledger.with_adjustment_kind(oteryn_wallet::AdjustmentKind::PassPurchase))
    }
}
impl<
    A: oteryn_wallet::AccountStateReader,
    B: oteryn_wallet::TransferBlockCheck,
    H: oteryn_wallet::AuditHook,
> Payment for Wallet<A, B, H>
{
    async fn debit(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        operation: Uuid,
        amount: i64,
    ) -> Result<()> {
        if amount <= 0 {
            return Err(Error::Invalid);
        }
        let receipt = self
            .0
            .adjust_in(
                tx,
                operation,
                account,
                -amount,
                account,
                &format!("store-purchase:{operation}"),
            )
            .await
            .map_err(|error| match error {
                oteryn_wallet::Error::Refused(oteryn_wallet::Refusal::IdempotencyConflict) => {
                    Error::Conflict
                }
                oteryn_wallet::Error::Storage(error) => Error::Database(error),
                _ => Error::Denied,
            })?;
        if receipt.replayed {
            return Err(Error::Conflict);
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Copy)]
pub struct Unavailable;
impl Authority for Unavailable {
    async fn account(&self, _: &mut Transaction<'_, Postgres>, _: Uuid) -> Result<()> {
        Err(Error::Unavailable)
    }
    async fn account_snapshot(&self, _: &mut Transaction<'_, Postgres>, _: Uuid) -> Result<()> {
        Err(Error::Unavailable)
    }
    async fn publish(&self, _: &mut Transaction<'_, Postgres>, _: Uuid) -> Result<()> {
        Err(Error::Unavailable)
    }
    async fn event(&self, _: &mut Transaction<'_, Postgres>, _: &Event) -> Result<()> {
        Err(Error::Unavailable)
    }
}
impl Rewards for Unavailable {
    fn delivers(&self, _: RewardKind) -> bool {
        false
    }
    async fn enqueue(
        &self,
        _: &mut Transaction<'_, Postgres>,
        _: Uuid,
        _: Uuid,
        _: Uuid,
        _: &Reward,
    ) -> Result<Uuid> {
        Err(Error::Unavailable)
    }
}
impl Payment for Unavailable {
    async fn debit(
        &self,
        _: &mut Transaction<'_, Postgres>,
        _: Uuid,
        _: Uuid,
        _: i64,
    ) -> Result<()> {
        Err(Error::Unavailable)
    }
}
#[cfg(test)]
mod tests;

#[derive(Debug, Clone)]
pub struct ChallengeView {
    pub definition: Challenge,
    pub amount: i64,
}
impl ChallengeView {
    fn is_puzzle_progress(&self) -> bool {
        self.definition.source == Source::Portal && self.definition.metric == PUZZLES_SOLVED
    }
}

#[derive(Debug, Clone)]
pub struct RewardView {
    pub operation: Uuid,
    pub definition: Reward,
    pub claim: Option<Claim>,
    pub eligible: bool,
}
impl RewardView {
    fn premium_days(&self) -> Option<i32> {
        self.definition.premium_days
    }
}
/// An earned Premium reward of a season that has ended.
#[derive(Debug, Clone)]
pub struct PastReward {
    pub season: Uuid,
    pub reward: RewardView,
}
#[derive(Debug, Clone)]
pub struct Overview {
    pub can_buy: bool,
    /// Every reward of this season can be delivered now.
    pub deliverable: bool,
    pub season: Uuid,
    pub ends_at: OffsetDateTime,
    pub price: i64,
    pub progress: Progress,
    pub challenges: Vec<ChallengeView>,
    pub rewards: Vec<RewardView>,
}
