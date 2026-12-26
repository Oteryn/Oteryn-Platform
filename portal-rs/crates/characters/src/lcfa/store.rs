use super::{
    AccountId, Availability, CharacterId, CharacterSummary, Error, Outcome, Settings, Snapshot,
    Watermark, WorldId,
};
use sqlx::{PgPool, Postgres, Row, Transaction, postgres::PgRow};
use std::{future::Future, pin::Pin, sync::Arc};
use subtle::ConstantTimeEq;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountState {
    Active,
    Denied,
    Unknown,
    Ambiguous,
    Unavailable,
}

/// Implement using authoritative identity state. Projection data never grants
/// account permission. Only an explicit Active result permits a read.
pub trait AccountStateLookup: std::fmt::Debug + Send + Sync {
    fn state(&self, account: AccountId) -> Pin<Box<dyn Future<Output = AccountState> + Send + '_>>;
}
#[derive(Debug)]
pub struct DenyAccounts;
impl AccountStateLookup for DenyAccounts {
    fn state(&self, _: AccountId) -> Pin<Box<dyn Future<Output = AccountState> + Send + '_>> {
        Box::pin(async { AccountState::Unknown })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadState {
    Ready,
    Missing,
    Invalid,
    Stale,
    Unavailable,
    Denied,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountView {
    pub state: ReadState,
    pub characters: Vec<CharacterSummary>,
    pub verified_through_utc: Option<String>,
}
impl AccountView {
    fn empty(state: ReadState) -> Self {
        Self {
            state,
            characters: Vec::new(),
            verified_through_utc: None,
        }
    }
}

enum FeedEpoch {
    Unavailable,
    Stale,
    Live {
        epoch: String,
        complete_through: i64,
    },
}

#[derive(Debug, Clone)]
pub struct Projection {
    pub(super) pool: PgPool,
    pub(super) settings: Settings,
    accounts: Arc<dyn AccountStateLookup>,
}
impl Projection {
    pub fn new(pool: PgPool, settings: Settings, accounts: Arc<dyn AccountStateLookup>) -> Self {
        Self {
            pool,
            settings,
            accounts,
        }
    }
    /// Optional display metadata only. Never used to authorize a character.
    /// The caller supplies the authenticated owner and their already checked roster.
    pub async fn roster_details(
        &self,
        account: AccountId,
        roster: &[super::CharacterSummary],
        authority: &str,
    ) -> std::collections::HashMap<super::CharacterId, (Option<u32>, Option<&'static str>)> {
        use crate::overview::game;
        if roster.is_empty()
            || !self.settings.available()
            || self.accounts.state(account).await != AccountState::Active
        {
            return Default::default();
        }
        let Ok(profiles) =
            game::profiles(&self.pool, account.as_uuid(), &self.settings, authority).await
        else {
            return Default::default();
        };
        roster
            .iter()
            .filter_map(|row| {
                let profile = profiles.get(&row.character_id.as_uuid())?;
                if !profile.fresh
                    || profile.name != row.name
                    || profile.world_id != row.world_id.as_uuid()
                    || row.availability != super::Availability::Available
                {
                    return None;
                }
                let level = profile
                    .level
                    .as_deref()
                    .and_then(|v| v.parse::<u32>().ok())
                    .filter(|v| *v > 0);
                let vocation = profile.vocation.as_deref().and_then(game::vocation_key);
                Some((row.character_id, (level, vocation)))
            })
            .collect()
    }
    fn publication(&self, authority: &str, observed: i64, now: i64) -> Result<(), Error> {
        if !self.settings.available() {
            return Err(Error::Unavailable);
        }
        if !bool::from(
            authority
                .as_bytes()
                .ct_eq(self.settings.source_authority.as_bytes()),
        ) {
            return Err(Error::Unauthorized);
        }
        if now < 0
            || observed > now.saturating_add(i64::from(self.settings.clock_uncertainty_seconds))
        {
            return Err(Error::BadInput);
        }
        Ok(())
    }
    pub(super) async fn snapshot(&self, snapshot: Snapshot, now: i64) -> Result<Outcome, Error> {
        self.publication(&snapshot.authority, snapshot.observed, now)?;
        let mut tx = self.pool.begin().await?;
        if !advance_epoch(&mut tx, snapshot.epoch).await? {
            return Ok(Outcome::Superseded);
        }
        let current = sqlx::query("SELECT projection_epoch, projection_revision, content_digest, invalid FROM account_character_snapshots WHERE account_id = $1 FOR UPDATE")
            .bind(snapshot.account.0).fetch_optional(&mut *tx).await?;
        if let Some(row) = current {
            let pair = (
                number(row.try_get("projection_epoch")?)?,
                number(row.try_get("projection_revision")?)?,
            );
            match (snapshot.epoch, snapshot.revision).cmp(&pair) {
                std::cmp::Ordering::Less => return Ok(Outcome::Superseded),
                std::cmp::Ordering::Equal => {
                    let digest: Vec<u8> = row.try_get("content_digest")?;
                    if row.try_get::<bool, _>("invalid")?
                        || !bool::from(digest.ct_eq(&snapshot.digest))
                    {
                        sqlx::query("UPDATE account_character_snapshots SET invalid = true, updated_at = now() WHERE account_id = $1")
                            .bind(snapshot.account.0).execute(&mut *tx).await?;
                        tx.commit().await?;
                        return Err(Error::Conflict);
                    }
                    tx.commit().await?;
                    return Ok(Outcome::Accepted);
                }
                std::cmp::Ordering::Greater => {}
            }
        }
        sqlx::query("INSERT INTO account_character_snapshots (account_id, source_authority, projection_epoch, projection_revision, source_observed_at, content_digest) VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (account_id) DO UPDATE SET source_authority = EXCLUDED.source_authority, projection_epoch = EXCLUDED.projection_epoch, projection_revision = EXCLUDED.projection_revision, source_observed_at = EXCLUDED.source_observed_at, content_digest = EXCLUDED.content_digest, invalid = false, updated_at = now()")
            .bind(snapshot.account.0).bind(snapshot.authority).bind(snapshot.epoch.to_string())
            .bind(snapshot.revision.to_string()).bind(snapshot.observed).bind(snapshot.digest).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM account_characters WHERE account_id = $1")
            .bind(snapshot.account.0)
            .execute(&mut *tx)
            .await?;
        for character in snapshot.characters {
            sqlx::query("INSERT INTO account_characters (account_id, character_id, world_id, name, availability) VALUES ($1,$2,$3,$4,$5)")
                .bind(snapshot.account.0).bind(character.character_id.0).bind(character.world_id.0)
                .bind(character.name).bind(character.availability.as_str()).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(Outcome::Accepted)
    }
    pub(super) async fn watermark(&self, watermark: Watermark, now: i64) -> Result<Outcome, Error> {
        self.publication(&watermark.authority, watermark.observed, now)?;
        let mut tx = self.pool.begin().await?;
        if !advance_epoch(&mut tx, watermark.epoch).await? {
            return Ok(Outcome::Superseded);
        }
        let current: Option<i64> =
            sqlx::query_scalar("SELECT complete_through FROM account_character_feed WHERE id = 1")
                .fetch_one(&mut *tx)
                .await?;
        if current.is_some_and(|complete| watermark.complete <= complete) {
            return Ok(Outcome::Superseded);
        }
        sqlx::query("UPDATE account_character_feed SET watermark_epoch = $1, source_authority = $2, complete_through = $3, observed_at = $4, updated_at = now() WHERE id = 1")
            .bind(watermark.epoch.to_string()).bind(watermark.authority).bind(watermark.complete).bind(watermark.observed).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(Outcome::Accepted)
    }
    async fn feed_epoch(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        now: Option<i64>,
    ) -> Result<FeedEpoch, Error> {
        // A shared feed lock spans metadata and rows, excluding epoch changes,
        // snapshot replacement and watermark updates until the read completes.
        let Some(feed) = sqlx::query("SELECT highest_epoch, watermark_epoch, source_authority, complete_through FROM account_character_feed WHERE id = 1 FOR SHARE")
            .fetch_optional(&mut **tx).await? else { return Ok(FeedEpoch::Unavailable); };
        let Some(highest) = feed.try_get::<Option<String>, _>("highest_epoch")? else {
            return Ok(FeedEpoch::Stale);
        };
        let watermark: Option<String> = feed.try_get("watermark_epoch")?;
        let authority: Option<String> = feed.try_get("source_authority")?;
        let complete: Option<i64> = feed.try_get("complete_through")?;
        let now = match now {
            Some(now) => now,
            // Read the database clock in a separate statement after the lock
            // wait. A timestamp from before the wait can admit a stale feed.
            None => {
                sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                    .fetch_one(&mut **tx)
                    .await?
            }
        };
        let uncertainty = i64::from(self.settings.clock_uncertainty_seconds);
        Ok(
            if watermark.as_deref() == Some(highest.as_str())
                && authority.as_deref() == Some(&self.settings.source_authority)
                && let Some(complete_through) = complete
                && complete_through <= now.saturating_add(uncertainty)
                && now
                    .saturating_sub(complete_through)
                    .saturating_add(uncertainty)
                    <= i64::from(self.settings.freshness_seconds)
            {
                FeedEpoch::Live {
                    epoch: highest,
                    complete_through,
                }
            } else {
                FeedEpoch::Stale
            },
        )
    }

    /// Corroborate ownership for an authorized staff read, including suspended accounts.
    /// The watermark must cover the result's completion, rounded up to a
    /// whole second, plus the configured clock uncertainty.
    pub async fn staff_character_owner(
        &self,
        character: CharacterId,
        completed_at: i64,
    ) -> Result<Option<AccountId>, Error> {
        if !self.settings.available() || completed_at < 0 {
            return Ok(None);
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let FeedEpoch::Live {
            epoch,
            complete_through,
        } = self.feed_epoch(&mut tx, None).await?
        else {
            return Ok(None);
        };
        if complete_through
            < completed_at.saturating_add(i64::from(self.settings.clock_uncertainty_seconds))
        {
            return Ok(None);
        }
        let owners = sqlx::query_as::<_, (uuid::Uuid, bool)>(
            "SELECT c.account_id, s.invalid
             FROM account_characters c JOIN account_character_snapshots s USING (account_id)
             WHERE c.character_id=$1 AND s.projection_epoch=$2 AND s.source_authority=$3
             LIMIT 2",
        )
        .bind(character.0)
        .bind(epoch)
        .bind(&self.settings.source_authority)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(match owners.as_slice() {
            [(account, false)] => Some(AccountId(*account)),
            _ => None,
        })
    }

    /// An internal API for an already authenticated caller. The caller must bind
    /// the requested account to its authenticated principal before invoking this.
    pub async fn list_characters(
        &self,
        account: AccountId,
        now: i64,
    ) -> Result<AccountView, Error> {
        self.read(account, now, false).await
    }

    /// Owner-facing rosters require unambiguous character claims in the live feed.
    /// The caller must bind the account to its authenticated principal.
    pub async fn list_unique_characters(
        &self,
        account: AccountId,
        now: i64,
    ) -> Result<AccountView, Error> {
        self.read(account, now, true).await
    }

    async fn read(
        &self,
        account: AccountId,
        now: i64,
        require_unique: bool,
    ) -> Result<AccountView, Error> {
        if !self.settings.available() || now < 0 {
            return Ok(AccountView::empty(ReadState::Unavailable));
        }
        let started_at = super::unix_seconds()?;
        if self.accounts.state(account).await != AccountState::Active {
            return Ok(AccountView::empty(ReadState::Denied));
        }
        let mut tx = oteryn_db::transaction::begin_lock_only(&self.pool).await?;
        // A shared feed lock spans metadata and rows, excluding epoch changes,
        // snapshot replacement and watermark updates until the read completes.
        let Some(feed) = locked_feed(&mut tx).await? else {
            return Ok(AccountView::empty(ReadState::Unavailable));
        };
        // Advance the caller's time by the seconds crossed during account and feed lookup.
        let now = now.saturating_add(super::unix_seconds()?.saturating_sub(started_at).max(0));
        let cut = self.verified_cut(&feed, now)?;
        let Some((highest, _)) = cut
            .as_ref()
            .filter(|(_, complete)| self.is_fresh(*complete, now))
        else {
            let mut view = AccountView::empty(ReadState::Stale);
            if require_unique && cut.is_some() {
                view.verified_through_utc = feed.try_get("verified_through_utc")?;
                tx.commit().await?;
                if self.accounts.state(account).await != AccountState::Active {
                    return Ok(AccountView::empty(ReadState::Denied));
                }
            }
            return Ok(view);
        };
        let Some(snapshot) = sqlx::query("SELECT projection_epoch, invalid, source_authority FROM account_character_snapshots WHERE account_id = $1")
            .bind(account.0).fetch_optional(&mut *tx).await? else { return Ok(AccountView::empty(ReadState::Missing)); };
        if snapshot.try_get::<bool, _>("invalid")?
            || snapshot.try_get::<String, _>("projection_epoch")? != *highest
            || snapshot.try_get::<String, _>("source_authority")? != self.settings.source_authority
        {
            return Ok(AccountView::empty(ReadState::Invalid));
        }
        if require_unique {
            let ambiguous: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                   SELECT FROM account_characters c
                   JOIN account_characters other ON other.character_id=c.character_id AND other.account_id<>c.account_id
                   JOIN accounts owner ON owner.id=other.account_id AND owner.status='active'
                   JOIN account_character_snapshots other_snapshot ON other_snapshot.account_id=other.account_id
                   WHERE c.account_id=$1 AND NOT other_snapshot.invalid
                     AND other_snapshot.projection_epoch=$2 AND other_snapshot.source_authority=$3
                 )",
            )
            .bind(account.0)
            .bind(highest)
            .bind(&self.settings.source_authority)
            .fetch_one(&mut *tx)
            .await?;
            if ambiguous {
                return Ok(AccountView::empty(ReadState::Invalid));
            }
        }
        // A committed transfer can arrive before either account republishes.
        // Keep the row only once the current buyer's snapshot covers the receipt.
        let roster_sql = if require_unique {
            "SELECT c.character_id,c.world_id,c.name,c.availability
             FROM account_characters c JOIN account_character_snapshots s USING(account_id)
             LEFT JOIN LATERAL (
                 SELECT t.id,t.target_account_id,
                        (t.receipt_json::jsonb->>'projection_epoch')::numeric AS epoch,
                        (t.receipt_json::jsonb->>'to_projection_revision')::numeric AS revision
                 FROM character_commands t
                 WHERE t.command='TransferCharacterOwnership' AND t.state='TERMINAL'
                   AND t.binding_json::jsonb->>'character_id'=c.character_id::text
                   AND t.receipt_json::jsonb->>'character_id'=c.character_id::text
                   AND t.receipt_json::jsonb->>'outcome'='COMMITTED'
                 ORDER BY epoch DESC,(t.receipt_json::jsonb->>'character_revision')::numeric DESC,
                          t.source_revision DESC
                 LIMIT 1
             ) transfer ON true
             WHERE c.account_id=$1 AND (
                 transfer.id IS NULL OR (
                     transfer.target_account_id=c.account_id
                     AND (s.projection_epoch::numeric,s.projection_revision::numeric)
                         >= (transfer.epoch,transfer.revision)
                 )
             ) ORDER BY c.character_id"
        } else {
            "SELECT character_id,world_id,name,availability
             FROM account_characters WHERE account_id=$1 ORDER BY character_id"
        };
        let rows = sqlx::query(roster_sql)
            .bind(account.0)
            .fetch_all(&mut *tx)
            .await?;
        let mut characters = Vec::with_capacity(rows.len());
        for row in rows {
            characters.push(CharacterSummary {
                character_id: CharacterId(row.try_get("character_id")?),
                world_id: WorldId(row.try_get("world_id")?),
                name: row.try_get("name")?,
                availability: Availability::parse(row.try_get("availability")?)
                    .map_err(|_| Error::Unavailable)?,
            });
        }
        let verified_through_utc = feed.try_get("verified_through_utc")?;
        tx.commit().await?;
        // Recheck current state after potentially waiting on projection locks.
        if self.accounts.state(account).await != AccountState::Active {
            return Ok(AccountView::empty(ReadState::Denied));
        }
        Ok(AccountView {
            state: ReadState::Ready,
            characters,
            verified_through_utc,
        })
    }

    /// Find accounts in the same fresh cut used by account-character reads.
    /// The caller must authorize the cross-account search before invoking it.
    pub async fn search_accounts(
        &self,
        name: &str,
        prefix: bool,
        now: i64,
    ) -> Result<Vec<AccountId>, Error> {
        if !self.settings.available() || now < 0 {
            return Err(Error::Unavailable);
        }
        let started_at = super::unix_seconds()?;
        if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
            return Err(Error::BadInput);
        }
        let mut pattern = name
            .replace('!', "!!")
            .replace('%', "!%")
            .replace('_', "!_");
        if prefix {
            pattern.push('%');
        }
        let mut tx = self.pool.begin().await?;
        sqlx::raw_sql("SET LOCAL lock_timeout='2s'; SET LOCAL statement_timeout='3s'")
            .execute(&mut *tx)
            .await?;
        let feed = locked_feed(&mut tx).await?.ok_or(Error::Unavailable)?;
        let now = now.saturating_add(super::unix_seconds()?.saturating_sub(started_at).max(0));
        let epoch = self.live_epoch(&feed, now)?.ok_or(Error::Unavailable)?;
        let candidates: Vec<uuid::Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT c.account_id FROM account_characters c
             JOIN account_character_snapshots s USING (account_id)
             JOIN accounts a ON a.id=c.account_id
             WHERE s.projection_epoch=$1 AND s.source_authority=$2 AND NOT s.invalid
               AND a.status='active' AND a.email_verified_at IS NOT NULL
               AND lower(c.name) LIKE lower($3) ESCAPE '!'
             ORDER BY c.account_id LIMIT 51",
        )
        .bind(epoch)
        .bind(&self.settings.source_authority)
        .bind(pattern)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        if candidates.len() > 50 {
            return Err(Error::Conflict);
        }
        let mut accounts = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            let account = AccountId(candidate);
            match self.accounts.state(account).await {
                AccountState::Active => accounts.push(account),
                AccountState::Denied | AccountState::Unknown => continue,
                AccountState::Ambiguous | AccountState::Unavailable => {
                    return Err(Error::Unavailable);
                }
            }
        }
        Ok(accounts)
    }

    fn live_epoch(&self, feed: &PgRow, now: i64) -> Result<Option<String>, Error> {
        Ok(self
            .verified_cut(feed, now)?
            .filter(|(_, complete)| self.is_fresh(*complete, now))
            .map(|(epoch, _)| epoch))
    }

    fn verified_cut(&self, feed: &PgRow, now: i64) -> Result<Option<(String, i64)>, Error> {
        let highest: Option<String> = feed.try_get("highest_epoch")?;
        let watermark: Option<String> = feed.try_get("watermark_epoch")?;
        let authority: Option<String> = feed.try_get("source_authority")?;
        let complete: Option<i64> = feed.try_get("complete_through")?;
        let clock_uncertainty = i64::from(self.settings.clock_uncertainty_seconds);
        Ok(highest.zip(complete).filter(|(epoch, complete)| {
            watermark.as_ref() == Some(epoch)
                && authority.as_deref() == Some(&self.settings.source_authority)
                && *complete <= now.saturating_add(clock_uncertainty)
        }))
    }

    fn is_fresh(&self, complete: i64, now: i64) -> bool {
        now.saturating_sub(complete)
            .saturating_add(i64::from(self.settings.clock_uncertainty_seconds))
            <= i64::from(self.settings.freshness_seconds)
    }
}
async fn locked_feed(tx: &mut Transaction<'_, Postgres>) -> Result<Option<PgRow>, sqlx::Error> {
    sqlx::query(
        "SELECT highest_epoch, watermark_epoch, source_authority, complete_through,
                CASE WHEN complete_through BETWEEN 1 AND 253402300799 THEN
                    to_char(to_timestamp(complete_through) AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS') || ' UTC'
                END AS verified_through_utc
         FROM account_character_feed WHERE id=1 FOR SHARE",
    )
    .fetch_optional(&mut **tx)
    .await
}

fn number(raw: &str) -> Result<u64, Error> {
    raw.parse().map_err(|_| Error::Unavailable)
}
async fn advance_epoch(tx: &mut Transaction<'_, Postgres>, epoch: u64) -> Result<bool, Error> {
    let current: Option<String> = sqlx::query_scalar(
        "SELECT highest_epoch FROM account_character_feed WHERE id = 1 FOR UPDATE",
    )
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::Unavailable)?;
    if let Some(current) = current {
        match epoch.cmp(&number(&current)?) {
            std::cmp::Ordering::Less => return Ok(false),
            std::cmp::Ordering::Equal => return Ok(true),
            std::cmp::Ordering::Greater => {}
        }
    }
    // Epoch comparison on every read invalidates all old accounts immediately,
    // without rewriting the entire projection during a producer resync.
    sqlx::query("UPDATE account_character_feed SET highest_epoch = $1, watermark_epoch = NULL, source_authority = NULL, complete_through = NULL, observed_at = NULL, updated_at = now() WHERE id = 1")
        .bind(epoch.to_string()).execute(&mut **tx).await?;
    Ok(true)
}
