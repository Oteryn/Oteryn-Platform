use super::*;
use sqlx::{PgPool, Row, postgres::PgRow};

#[derive(Debug)]
pub struct Passes<A, P, R> {
    pool: PgPool,
    flags: Flags,
    authority: A,
    payment: P,
    rewards: R,
}
impl<A: Authority, P: Payment, R: Rewards> Passes<A, P, R> {
    pub fn new(pool: PgPool, flags: Flags, authority: A, payment: P, rewards: R) -> Self {
        Self {
            pool,
            flags,
            authority,
            payment,
            rewards,
        }
    }
    fn enabled(&self) -> Result<()> {
        if self.flags.enabled {
            Ok(())
        } else {
            Err(Error::Disabled)
        }
    }
    /// A season that gives nothing cannot be published or sold.
    fn deliverable<'a>(&self, rewards: impl Iterator<Item = &'a Reward>) -> bool {
        let mut rewards = rewards.peekable();
        self.flags.rewards
            && rewards.peek().is_some()
            && rewards.all(|r| self.rewards.delivers(r.kind))
    }
    /// Staff authority is checked inside the same transaction. Published
    /// definitions cannot be updated through this service.
    pub async fn publish(&self, actor: Uuid, season: &Season) -> Result<()> {
        self.enabled()?;
        season.validate()?;
        if !valid_id(actor) {
            return Err(Error::Invalid);
        }
        let mut tx = crate::browser::begin(&self.pool).await?;
        self.authority.publish(&mut tx, actor).await?;
        if !self.deliverable(season.rewards.iter()) {
            return Err(Error::RewardsUnavailable);
        }
        publish_definition(&mut tx, season).await?;
        tx.commit().await?;
        Ok(())
    }
    async fn lock(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        season: Uuid,
    ) -> Result<(Progress, i64)> {
        if !valid_id(account) || !valid_id(season) {
            return Err(Error::Invalid);
        }
        self.authority.account(tx, account).await?;
        Self::lock_progress(tx, account, season).await
    }
    async fn lock_progress(
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        season: Uuid,
    ) -> Result<(Progress, i64)> {
        let price: Option<i64> =
            sqlx::query_scalar("SELECT price FROM pass_seasons WHERE id=$1 FOR SHARE")
                .bind(season)
                .fetch_optional(&mut **tx)
                .await?;
        let price = price.ok_or(Error::Denied)?;
        sqlx::query("INSERT INTO pass_progress (account_id,season_id) VALUES ($1,$2) ON CONFLICT DO NOTHING")
            .bind(account).bind(season).execute(&mut **tx).await?;
        let row = sqlx::query(
            "SELECT xp,paid FROM pass_progress WHERE account_id=$1 AND season_id=$2 FOR UPDATE",
        )
        .bind(account)
        .bind(season)
        .fetch_one(&mut **tx)
        .await?;
        Ok((
            Progress {
                xp: row.try_get("xp")?,
                paid: row.try_get("paid")?,
            },
            price,
        ))
    }
    async fn read_progress(
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        season: Uuid,
    ) -> Result<Progress> {
        let (xp, paid) = sqlx::query_as(
            "SELECT xp,paid FROM pass_progress WHERE account_id=$1 AND season_id=$2",
        )
        .bind(account)
        .bind(season)
        .fetch_optional(&mut **tx)
        .await?
        .unwrap_or((0, false));
        Ok(Progress { xp, paid })
    }
    async fn live(&self, tx: &mut Transaction<'_, Postgres>, season: Uuid) -> Result<()> {
        let live: Option<bool> = sqlx::query_scalar("SELECT starts_at<=clock_timestamp() AND ends_at>clock_timestamp() FROM pass_seasons WHERE id=$1")
            .bind(season).fetch_optional(&mut **tx).await?;
        if live == Some(true) {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }
    pub async fn progress(&self, account: Uuid, season: Uuid) -> Result<Progress> {
        self.enabled()?;
        if !valid_id(account) || !valid_id(season) {
            return Err(Error::Invalid);
        }
        let mut tx = crate::browser::begin(&self.pool).await?;
        self.authority.account(&mut tx, account).await?;
        let progress = Self::read_progress(&mut tx, account, season).await?;
        self.live(&mut tx, season).await?;
        tx.commit().await?;
        Ok(progress)
    }
    /// The account comes from the browser session, never a form field.
    pub async fn overview(&self, account: Uuid) -> Result<Overview> {
        self.enabled()?;
        if !valid_id(account) {
            return Err(Error::Invalid);
        }
        // Progress, challenge amounts and claims must reflect the same snapshot,
        // including when the first progress row is inserted concurrently.
        let mut tx = crate::browser::begin_read_snapshot(&self.pool).await?;
        self.authority.account_snapshot(&mut tx, account).await?;
        let row = sqlx::query("SELECT id,ends_at,price FROM pass_seasons WHERE starts_at<=clock_timestamp() AND ends_at>clock_timestamp()")
            .fetch_optional(&mut *tx).await?.ok_or(Error::Unavailable)?;
        let season: Uuid = row.try_get("id")?;
        if !valid_id(season) {
            return Err(Error::Invalid);
        }
        let progress = Self::read_progress(&mut tx, account, season).await?;
        self.live(&mut tx, season).await?;
        let mut challenges = Vec::new();
        for row in sqlx::query("SELECT c.id,c.source,c.metric,c.target,c.xp,COALESCE(p.amount,0) AS amount FROM pass_challenges c LEFT JOIN pass_challenge_progress p ON p.challenge_id=c.id AND p.account_id=$2 AND p.season_id=c.season_id WHERE c.season_id=$1 ORDER BY c.id")
            .bind(season).bind(account).fetch_all(&mut *tx).await? {
            let source = match row.try_get::<String,_>("source")?.as_str() { "journal"=>Source::Journal, "portal"=>Source::Portal, _=>return Err(Error::Denied) };
            challenges.push(ChallengeView { definition: Challenge { id:row.try_get("id")?, source, metric:row.try_get("metric")?, target:row.try_get("target")?, xp:row.try_get("xp")? }, amount:row.try_get("amount")? });
        }
        let mut rewards = Vec::new();
        for row in sqlx::query("SELECT r.id,r.track,r.xp,r.kind,r.grant_key,r.grant_revision,r.premium_days,c.id AS operation,c.delivery_id AS delivery FROM pass_rewards r LEFT JOIN pass_claims c ON c.reward_id=r.id AND c.season_id=r.season_id AND c.account_id=$2 WHERE r.season_id=$1 ORDER BY r.xp,r.track,r.id")
            .bind(season).bind(account).fetch_all(&mut *tx).await? {
            rewards.push(self.reward_view(&row, progress)?);
        }
        let deliverable = self.deliverable(rewards.iter().map(|view| &view.definition));
        let result = Overview {
            can_buy: self.flags.paid && !progress.paid && deliverable,
            deliverable,
            season,
            ends_at: row.try_get("ends_at")?,
            price: row.try_get("price")?,
            progress,
            challenges,
            rewards,
        };
        tx.commit().await?;
        Ok(result)
    }
    /// A purchase already recorded keeps its paid rewards, whatever the sales
    /// flag says now.
    fn reward_view(&self, row: &PgRow, progress: Progress) -> Result<RewardView> {
        let definition = stored_reward(row)?;
        let claim = row
            .try_get::<Option<Uuid>, _>("operation")?
            .map(|operation| {
                row.try_get("delivery").map(|delivery| Claim {
                    operation,
                    delivery,
                })
            })
            .transpose()?;
        let eligible = self.flags.rewards
            && self.rewards.delivers(definition.kind)
            && claim.is_none()
            && progress.xp >= definition.xp
            && (!definition.paid || progress.paid);
        Ok(RewardView {
            operation: Uuid::now_v7(),
            definition,
            claim,
            eligible,
        })
    }
    /// Premium rewards the account earned in seasons that have ended. They stay
    /// claimable, so an outage at the end of a season cannot cost earned days.
    /// Unclaimed rewards come first, so the limit drops only old receipts.
    pub async fn past_rewards(&self, account: Uuid) -> Result<Vec<PastReward>> {
        self.enabled()?;
        if !valid_id(account) {
            return Err(Error::Invalid);
        }
        let mut tx = crate::browser::begin_read_snapshot(&self.pool).await?;
        self.authority.account_snapshot(&mut tx, account).await?;
        let mut past = Vec::new();
        for row in sqlx::query("SELECT p.season_id,p.xp AS earned,p.paid,r.id,r.track,r.xp,r.kind,r.grant_key,r.grant_revision,r.premium_days,c.id AS operation,c.delivery_id AS delivery FROM pass_progress p JOIN pass_seasons s ON s.id=p.season_id JOIN pass_rewards r ON r.season_id=p.season_id LEFT JOIN pass_claims c ON c.reward_id=r.id AND c.season_id=r.season_id AND c.account_id=p.account_id WHERE p.account_id=$1 AND s.ends_at<=statement_timestamp() AND r.kind='PREMIUM_TIME' AND p.xp>=r.xp AND (r.track='free' OR p.paid) ORDER BY c.id IS NOT NULL,s.ends_at DESC,r.xp,r.track,r.id LIMIT 200")
            .bind(account).fetch_all(&mut *tx).await? {
            let progress = Progress { xp: row.try_get("earned")?, paid: row.try_get("paid")? };
            past.push(PastReward { season: row.try_get("season_id")?, reward: self.reward_view(&row, progress)? });
        }
        tx.commit().await?;
        Ok(past)
    }
    /// Only a trusted producer invokes this method; it is never mounted as a
    /// browser endpoint. Duplicate immutable facts contribute at most once.
    pub async fn record(&self, event: &Event) -> Result<Progress> {
        self.enabled()?;
        if !valid_id(event.id)
            || !valid_id(event.challenge)
            || event.amount <= 0
            || !key(&event.metric)
        {
            return Err(Error::Invalid);
        }
        let mut tx = crate::browser::begin(&self.pool).await?;
        let (mut progress, _) = self.lock(&mut tx, event.account, event.season).await?;
        self.authority.event(&mut tx, event).await?;
        let c = sqlx::query("SELECT c.source,c.metric,c.target,c.xp FROM pass_challenges c JOIN pass_seasons s ON s.id=c.season_id WHERE c.id=$1 AND c.season_id=$2 AND $3>=s.starts_at AND $3<s.ends_at AND $3<=clock_timestamp()")
            .bind(event.challenge).bind(event.season).bind(event.occurred_at).fetch_optional(&mut *tx).await?.ok_or(Error::Denied)?;
        if c.try_get::<String, _>("source")? != event.source.key()
            || c.try_get::<String, _>("metric")? != event.metric
        {
            return Err(Error::Denied);
        }
        if let Some(old) = sqlx::query("SELECT season_id,amount,occurred_at FROM pass_events WHERE account_id=$1 AND challenge_id=$2 AND event_id=$3")
            .bind(event.account).bind(event.challenge).bind(event.id).fetch_optional(&mut *tx).await? {
            if old.try_get::<Uuid,_>("season_id")? != event.season || old.try_get::<i64,_>("amount")? != event.amount || old.try_get::<OffsetDateTime,_>("occurred_at")?.unix_timestamp_nanos() / 1000 != event.occurred_at.unix_timestamp_nanos() / 1000 { return Err(Error::Conflict); }
            tx.commit().await?;
            return Ok(progress);
        }
        self.live(&mut tx, event.season).await?;
        sqlx::query("INSERT INTO pass_events (account_id,season_id,challenge_id,event_id,amount,occurred_at) VALUES ($1,$2,$3,$4,$5,$6)")
            .bind(event.account).bind(event.season).bind(event.challenge).bind(event.id).bind(event.amount).bind(event.occurred_at).execute(&mut *tx).await?;
        progress.xp = apply_challenge_progress(
            &mut tx,
            (event.account, event.season, event.challenge),
            c.try_get("target")?,
            event.amount,
            c.try_get("xp")?,
            progress.xp,
        )
        .await?;
        tx.commit().await?;
        Ok(progress)
    }
    /// Import completed Portal puzzles for this account and challenge. The
    /// browser selects the challenge only; event identities and amounts are stored facts.
    #[cfg(test)]
    pub(super) async fn sync_puzzles(
        &self,
        account: Uuid,
        season: Uuid,
        challenge: Uuid,
    ) -> Result<Progress> {
        self.sync_puzzles_with_session(account, season, challenge, None)
            .await
    }

    pub(super) async fn sync_puzzles_with_session(
        &self,
        account: Uuid,
        season: Uuid,
        challenge: Uuid,
        session: Option<&oteryn_web::session::BrowserSession>,
    ) -> Result<Progress> {
        self.enabled()?;
        if !valid_id(challenge) {
            return Err(Error::Invalid);
        }
        let mut tx = crate::browser::begin(&self.pool).await?;
        let (mut progress, _) = self.lock(&mut tx, account, season).await?;
        self.live(&mut tx, season).await?;
        let (target, xp): (i64, i64) = sqlx::query_as(
            "SELECT target,xp FROM pass_challenges WHERE id=$1 AND season_id=$2
               AND source='portal' AND metric=$3",
        )
        .bind(challenge)
        .bind(season)
        .bind(PUZZLES_SOLVED)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Denied)?;
        let (added, conflict): (i64, bool) = sqlx::query_as(
            "WITH facts AS (
                SELECT a.id,a.created_at FROM puzzles_answers a, pass_seasons s
                WHERE a.account_id=$1 AND a.correct AND s.id=$2
                  AND a.created_at>=s.starts_at AND a.created_at<s.ends_at
                  AND a.created_at<=statement_timestamp()
             ), inserted AS (
                INSERT INTO pass_events (account_id,season_id,challenge_id,event_id,amount,occurred_at)
                SELECT $1,$2,$3,id,1,created_at FROM facts
                ON CONFLICT (account_id,challenge_id,event_id) DO NOTHING
                RETURNING 1
             )
             SELECT (SELECT count(*) FROM inserted), EXISTS(
                SELECT FROM facts f JOIN pass_events e ON e.event_id=f.id
                WHERE e.account_id=$1 AND e.challenge_id=$3
                  AND (e.season_id<>$2 OR e.amount<>1 OR e.occurred_at<>f.created_at)
             )",
        )
        .bind(account)
        .bind(season)
        .bind(challenge)
        .fetch_one(&mut *tx)
        .await?;
        if conflict {
            return Err(Error::Conflict);
        }
        if added == 0 {
            tx.rollback().await?;
            return Ok(progress);
        }
        let earned = apply_challenge_progress(
            &mut tx,
            (account, season, challenge),
            target,
            added,
            xp,
            progress.xp,
        )
        .await?;
        progress.xp = earned;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(progress)
    }
    pub async fn buy(&self, account: Uuid, season: Uuid, operation: Uuid) -> Result<Progress> {
        self.buy_with_session(account, season, operation, None)
            .await
    }

    pub(super) async fn buy_with_session(
        &self,
        account: Uuid,
        season: Uuid,
        operation: Uuid,
        session: Option<&oteryn_web::session::BrowserSession>,
    ) -> Result<Progress> {
        self.enabled()?;
        if !self.flags.paid {
            return Err(Error::Disabled);
        }
        if !valid_id(operation) || !valid_id(account) || !valid_id(season) {
            return Err(Error::Invalid);
        }
        let mut tx = crate::browser::begin(&self.pool).await?;
        self.authority.account(&mut tx, account).await?;
        // Wait for the in-flight purchase before checking its binding, even
        // when the requested season does not exist.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('season-pass-buy:' || $1::uuid::text, 0))")
            .bind(operation)
            .execute(&mut *tx)
            .await?;
        let original: Option<(Uuid, Uuid)> =
            sqlx::query_as("SELECT account_id,season_id FROM pass_progress WHERE purchase_key=$1")
                .bind(operation)
                .fetch_optional(&mut *tx)
                .await?;
        if original.is_some_and(|bound| bound != (account, season)) {
            return Err(Error::Conflict);
        }
        let (mut progress, price) = Self::lock_progress(&mut tx, account, season).await?;
        if progress.paid {
            let key: Option<Uuid> = sqlx::query_scalar(
                "SELECT purchase_key FROM pass_progress WHERE account_id=$1 AND season_id=$2",
            )
            .bind(account)
            .bind(season)
            .fetch_one(&mut *tx)
            .await?;
            if key != Some(operation) {
                return Err(Error::Conflict);
            }
        } else {
            self.live(&mut tx, season).await?;
            // Rewards never change after publication, so this holds until commit.
            if !self.deliverable(stored_rewards(&mut tx, season).await?.iter()) {
                return Err(Error::RewardsUnavailable);
            }
            self.payment
                .debit(&mut tx, account, operation, price)
                .await?;
            sqlx::query("UPDATE pass_progress SET paid=true,purchase_key=$3,updated_at=clock_timestamp() WHERE account_id=$1 AND season_id=$2")
                .bind(account).bind(season).bind(operation).execute(&mut *tx).await?;
            progress.paid = true;
        }
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(progress)
    }
    pub async fn claim(
        &self,
        account: Uuid,
        season: Uuid,
        reward: Uuid,
        operation: Uuid,
    ) -> Result<Claim> {
        self.claim_with_session(account, season, reward, operation, None)
            .await
    }

    pub(super) async fn claim_with_session(
        &self,
        account: Uuid,
        season: Uuid,
        reward: Uuid,
        operation: Uuid,
        session: Option<&oteryn_web::session::BrowserSession>,
    ) -> Result<Claim> {
        self.enabled()?;
        if !self.flags.rewards {
            return Err(Error::Disabled);
        }
        if !valid_id(account) || !valid_id(season) || !valid_id(reward) || !valid_id(operation) {
            return Err(Error::Invalid);
        }
        let mut tx = crate::browser::begin(&self.pool).await?;
        self.authority.account(&mut tx, account).await?;
        // The operation lock spans accounts and seasons. Hold it until the
        // receipt and its delivery commit together or the transaction rolls back.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('season-pass-claim:' || $1::uuid::text, 0))")
            .bind(operation)
            .execute(&mut *tx)
            .await?;
        let original: Option<(Uuid, Uuid, Uuid, Uuid)> = sqlx::query_as(
            "SELECT account_id,season_id,reward_id,delivery_id FROM pass_claims WHERE id=$1",
        )
        .bind(operation)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((owner, claimed_season, claimed_reward, delivery)) = original {
            if (owner, claimed_season, claimed_reward) != (account, season, reward) {
                return Err(Error::Conflict);
            }
            if let Some(session) = session
                && !session.live_in(&mut tx).await?
            {
                return Err(Error::Denied);
            }
            tx.commit().await?;
            return Ok(Claim {
                operation,
                delivery,
            });
        }
        let (progress, _) = Self::lock_progress(&mut tx, account, season).await?;
        let row = sqlx::query("SELECT id,track,xp,kind,grant_key,grant_revision,premium_days FROM pass_rewards WHERE id=$1 AND season_id=$2")
            .bind(reward).bind(season).fetch_optional(&mut *tx).await?.ok_or(Error::Denied)?;
        let definition = stored_reward(&row)?;
        if progress.xp < definition.xp || (definition.paid && !progress.paid) {
            return Err(Error::Denied);
        }
        let already_claimed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pass_claims WHERE account_id=$1 AND season_id=$2 AND reward_id=$3)",
        )
        .bind(account)
        .bind(season)
        .bind(reward)
        .fetch_one(&mut *tx)
        .await?;
        if already_claimed {
            return Err(Error::Conflict);
        }
        // Points stop at the end of the season. Premium days earned before then
        // stay claimable; a cosmetic keeps the season limit.
        if definition.kind != RewardKind::PremiumTime {
            self.live(&mut tx, season).await?;
        }
        let delivery = self
            .rewards
            .enqueue(&mut tx, account, season, operation, &definition)
            .await?;
        if !delivery_id(delivery) {
            return Err(Error::Unavailable);
        }
        sqlx::query("INSERT INTO pass_claims (id,account_id,season_id,reward_id,delivery_id) VALUES ($1,$2,$3,$4,$5)")
            .bind(operation).bind(account).bind(season).bind(reward).bind(delivery).execute(&mut *tx).await?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(Claim {
            operation,
            delivery,
        })
    }
}

pub(super) async fn publish_definition(
    tx: &mut Transaction<'_, Postgres>,
    season: &Season,
) -> Result<()> {
    let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut **tx)
        .await?;
    if season.starts_at <= now {
        return Err(Error::Invalid);
    }
    sqlx::query("INSERT INTO pass_seasons (id,starts_at,ends_at,price) VALUES ($1,$2,$3,$4)")
        .bind(season.id)
        .bind(season.starts_at)
        .bind(season.ends_at)
        .bind(season.price)
        .execute(&mut **tx)
        .await
        .map_err(
            |error| match error.as_database_error().and_then(|e| e.code()).as_deref() {
                Some("23505" | "23P01") => Error::Conflict,
                _ => Error::Database(error),
            },
        )?;
    for c in &season.challenges {
        sqlx::query("INSERT INTO pass_challenges (id,season_id,source,metric,target,xp) VALUES ($1,$2,$3,$4,$5,$6)")
                .bind(c.id).bind(season.id).bind(c.source.key()).bind(&c.metric).bind(c.target).bind(c.xp).execute(&mut **tx).await?;
    }
    for r in &season.rewards {
        sqlx::query("INSERT INTO pass_rewards (id,season_id,track,xp,kind,grant_key,grant_revision,premium_days) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)")
                .bind(r.id).bind(season.id).bind(if r.paid {"paid"} else {"free"}).bind(r.xp).bind(r.kind.key()).bind(&r.grant_key).bind(&r.grant_revision).bind(r.premium_days).execute(&mut **tx).await?;
    }
    Ok(())
}

fn stored_reward(row: &PgRow) -> Result<Reward> {
    Ok(Reward {
        id: row.try_get("id")?,
        paid: match row.try_get::<String, _>("track")?.as_str() {
            "paid" => true,
            "free" => false,
            _ => return Err(Error::Denied),
        },
        xp: row.try_get("xp")?,
        kind: match row.try_get::<String, _>("kind")?.as_str() {
            "COSMETIC" => RewardKind::Cosmetic,
            "PREMIUM_TIME" => RewardKind::PremiumTime,
            _ => return Err(Error::Denied),
        },
        grant_key: row.try_get("grant_key")?,
        grant_revision: row.try_get("grant_revision")?,
        premium_days: row.try_get("premium_days")?,
    })
}

async fn stored_rewards(tx: &mut Transaction<'_, Postgres>, season: Uuid) -> Result<Vec<Reward>> {
    sqlx::query("SELECT id,track,xp,kind,grant_key,grant_revision,premium_days FROM pass_rewards WHERE season_id=$1")
        .bind(season)
        .fetch_all(&mut **tx)
        .await?
        .iter()
        .map(stored_reward)
        .collect()
}

/// The caller holds the account's season progress lock.
async fn apply_challenge_progress(
    tx: &mut Transaction<'_, Postgres>,
    (account, season, challenge): (Uuid, Uuid, Uuid),
    target: i64,
    added: i64,
    award: i64,
    xp: i64,
) -> Result<i64> {
    let prior: i64 = sqlx::query_scalar("SELECT amount FROM pass_challenge_progress WHERE account_id=$1 AND season_id=$2 AND challenge_id=$3")
        .bind(account).bind(season).bind(challenge).fetch_optional(&mut **tx).await?.unwrap_or(0);
    let next = prior.saturating_add(added).min(target);
    if next == prior {
        return Ok(xp);
    }
    sqlx::query("INSERT INTO pass_challenge_progress (account_id,season_id,challenge_id,amount) VALUES ($1,$2,$3,$4) ON CONFLICT (account_id,season_id,challenge_id) DO UPDATE SET amount=EXCLUDED.amount")
        .bind(account).bind(season).bind(challenge).bind(next).execute(&mut **tx).await?;
    if next != target {
        return Ok(xp);
    }
    let xp = xp.checked_add(award).ok_or(Error::Invalid)?;
    sqlx::query("UPDATE pass_progress SET xp=$3,updated_at=clock_timestamp() WHERE account_id=$1 AND season_id=$2")
        .bind(account).bind(season).bind(xp).execute(&mut **tx).await?;
    Ok(xp)
}
