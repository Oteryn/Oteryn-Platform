//! Durable notification seam for listing transitions (G-7 §1, T62).
//!
//! Auction transitions write the outbox in the same transaction. Portal delivery
//! uses current listing, account and subscription evidence.
use std::future::Future;

use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    Accounts, Currency, Error, Evidence, Kind, Listing, Settlement, State,
    characters::{CharacterEvidence, SaleSnapshot},
    items::{ItemAuthority, Publication},
    search::{SearchField, SearchQuery, SearchSort, SearchTab},
};

/// Explicit opt-in; recording is permitted while dispatch is disabled.
#[derive(Debug, Default, Clone, Copy)]
pub struct NotificationFlags {
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Outbid,
    NewOffer,
    EndingSoon,
    Won,
    MatchingSearch,
}
impl NoticeKind {
    fn key(self) -> &'static str {
        match self {
            Self::Outbid => "outbid",
            Self::NewOffer => "new-offer",
            Self::EndingSoon => "ending-soon",
            Self::Won => "won",
            Self::MatchingSearch => "matching-search",
        }
    }
    fn parse(value: &str) -> Result<Self, Error> {
        match value {
            "outbid" => Ok(Self::Outbid),
            "new-offer" => Ok(Self::NewOffer),
            "ending-soon" => Ok(Self::EndingSoon),
            "won" => Ok(Self::Won),
            "matching-search" => Ok(Self::MatchingSearch),
            _ => Err(Error::Denied),
        }
    }
}

/// Stable transition identity, never a delivery attempt ID. Contains no private bid maximum,
/// item attributes, account address or untrusted text. `evidence` identifies the durable
/// bid, offer, ending deadline, settlement or saved-search match respectively.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BazaarNotice {
    pub transition: Uuid,
    pub listing: Uuid,
    pub recipient: Uuid,
    pub evidence: Uuid,
    pub kind: NoticeKind,
}
impl BazaarNotice {
    fn validate(&self) -> Result<(), Error> {
        if [self.transition, self.listing, self.recipient, self.evidence]
            .iter()
            .any(Uuid::is_nil)
        {
            return Err(Error::InvalidInput);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum NoticeDecision {
    Deliver,
    Suppress,
    Retry,
}

impl From<bool> for NoticeDecision {
    fn from(valid: bool) -> Self {
        if valid { Self::Deliver } else { Self::Suppress }
    }
}

/// Read only durable, verified Platform state, on the same transaction/connection.
/// Return false for missing, stale, conflicting or ambiguous evidence. Implementations
/// must lock the relevant listing/subscription rows against concurrent changes.
///
/// Outbid: recipient was displaced by this accepted bid, never by their own raise.
/// NewOffer: recipient owns the listing and the accepted offer is from another account.
/// EndingSoon: watched active listing ends in (now, now + 1 hour], bound to its current
/// deadline; an anti-sniping extension invalidates old deadline evidence.
/// Won: recipient is the buyer of a COMPLETED settlement with verified durable Game
/// CHAR_CMD receipt evidence and its current character_revision, projection_revision,
/// projection_epoch and recovery_generation cut, never a provisional leader.
/// MatchingSearch: active public listing matches this recipient's current saved search.
/// All kinds require an active, verified, unrestricted recipient and current visibility.
/// Verification runs both at recording and dispatch, so revoked subscriptions deny.
pub trait NoticeEvidence: Send + Sync {
    fn verify(
        &self,
        db: &mut PgConnection,
        notice: &BazaarNotice,
        now: OffsetDateTime,
    ) -> impl Future<Output = Result<bool, Error>> + Send;

    fn delivery_decision(
        &self,
        db: &mut PgConnection,
        notice: &BazaarNotice,
        now: OffsetDateTime,
    ) -> impl Future<Output = Result<NoticeDecision, Error>> + Send {
        async move { self.verify(db, notice, now).await.map(Into::into) }
    }
}

/// Write localized portal inbox effects on this transaction only.
/// Use `delivery_id` for idempotency, with no network I/O or commit here.
pub trait NoticeSink: Send + Sync {
    fn enqueue(
        &self,
        db: &mut PgConnection,
        delivery_id: Uuid,
        notice: &BazaarNotice,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}

/// Safe composition default for both absent dependencies.
#[derive(Debug)]
pub struct DenyNotices;
impl NoticeEvidence for DenyNotices {
    async fn verify(
        &self,
        _: &mut PgConnection,
        _: &BazaarNotice,
        _: OffsetDateTime,
    ) -> Result<bool, Error> {
        Ok(false)
    }
}
impl NoticeSink for DenyNotices {
    async fn enqueue(&self, _: &mut PgConnection, _: Uuid, _: &BazaarNotice) -> Result<(), Error> {
        Err(Error::Denied)
    }
}

#[derive(Debug)]
pub struct BazaarNotifications<E, S> {
    pub pool: PgPool,
    pub evidence: E,
    pub sink: S,
    pub flags: NotificationFlags,
}
impl<E: NoticeEvidence, S: NoticeSink> BazaarNotifications<E, S> {
    /// Call in the transaction that accepts the domain transition. Caller owns commit.
    /// Reuse with different input refuses instead of silently keeping a different event.
    pub async fn record(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        notice: &BazaarNotice,
    ) -> Result<Uuid, Error> {
        notice.validate()?;
        if !self
            .evidence
            .verify(tx, notice, OffsetDateTime::now_utc())
            .await?
        {
            return Err(Error::Denied);
        }
        let row: (Uuid, Uuid, Uuid) = sqlx::query_as(
            "INSERT INTO bazaar_notification_outbox(transition_id,listing_id,recipient_id,evidence_id,kind)
             VALUES($1,$2,$3,$4,$5)
             ON CONFLICT(transition_id,recipient_id,kind) DO UPDATE
             SET transition_id=bazaar_notification_outbox.transition_id
             RETURNING id,listing_id,evidence_id",
        )
        .bind(notice.transition)
        .bind(notice.listing)
        .bind(notice.recipient)
        .bind(notice.evidence)
        .bind(notice.kind.key())
        .fetch_one(&mut **tx)
        .await?;
        if (row.1, row.2) != (notice.listing, notice.evidence) {
            return Err(Error::IdempotencyConflict);
        }
        Ok(row.0)
    }

    /// One bounded transaction per event. Disabled dispatch does not claim or alter rows.
    /// Retry temporarily unavailable evidence and suppress definitive failures.
    /// Evidence precedes the outbox lock in both recording and dispatch.
    /// SKIP LOCKED and a pending-state recheck prevent duplicate channel effects.
    pub async fn dispatch_one(&self) -> Result<bool, Error> {
        if !self.flags.enabled {
            return Err(Error::Disabled);
        }
        let cursor = crate::scheduling::cursor(&self.pool, "notifications").await?;
        let row: Option<(Uuid, Uuid, Uuid, Uuid, Uuid, String, OffsetDateTime)> = sqlx::query_as(
            "WITH next AS (
                 SELECT id,transition_id,listing_id,recipient_id,evidence_id,kind,created_at
                 FROM bazaar_notification_outbox WHERE state='pending' AND updated_at<=statement_timestamp() AND id>$1
                 ORDER BY id LIMIT 1
             )
             SELECT * FROM next
             UNION ALL
             (SELECT id,transition_id,listing_id,recipient_id,evidence_id,kind,created_at
              FROM bazaar_notification_outbox WHERE state='pending' AND updated_at<=statement_timestamp() AND id<=$1
                AND NOT EXISTS(SELECT 1 FROM next)
              ORDER BY id LIMIT 1)",
        )
        .bind(cursor)
        .fetch_optional(&self.pool)
        .await?;
        let Some((id, transition, listing, recipient, evidence, kind, created_at)) = row else {
            return Ok(false);
        };
        crate::scheduling::advance(&self.pool, "notifications", id).await?;
        let notice = BazaarNotice {
            transition,
            listing,
            recipient,
            evidence,
            kind: NoticeKind::parse(&kind)?,
        };
        let mut tx = self.pool.begin().await?;
        let now = OffsetDateTime::now_utc();
        let decision = self
            .evidence
            .delivery_decision(&mut tx, &notice, now)
            .await?;
        // Record and dispatch both verify evidence before locking the outbox.
        let pending:Option<Uuid>=sqlx::query_scalar("SELECT id FROM bazaar_notification_outbox WHERE id=$1 AND state='pending' AND updated_at<=statement_timestamp() FOR UPDATE SKIP LOCKED").bind(id).fetch_optional(&mut *tx).await?;
        if pending.is_none() {
            return Ok(false);
        }
        let state = match decision {
            NoticeDecision::Deliver => {
                self.sink.enqueue(&mut tx, id, &notice).await?;
                "delivered"
            }
            NoticeDecision::Retry if now < created_at + time::Duration::days(1) => "pending",
            NoticeDecision::Suppress | NoticeDecision::Retry => "suppressed",
        };
        sqlx::query(
            "UPDATE bazaar_notification_outbox SET state=$2,updated_at=clock_timestamp()
                 + CASE WHEN $2='pending' THEN interval '15 seconds' ELSE interval '0' END
             WHERE id=$1",
        )
        .bind(id)
        .bind(state)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}

#[derive(Debug, Clone, Copy)]
pub enum NoticeLocale {
    Pl,
    En,
}

/// Plain text content for T36's escaped HTML and text templates. No arbitrary listing
/// text is interpolated; the sink can use `listing_path` for an authenticated deep link.
#[derive(Debug)]
pub struct NoticeText {
    pub subject: String,
    pub body: String,
    pub listing_path: String,
}
impl BazaarNotice {
    pub fn render(&self, locale: NoticeLocale) -> Result<NoticeText, Error> {
        self.validate()?;
        let (language, source) = match locale {
            NoticeLocale::Pl => ("pl", include_str!("notify/pl.ftl")),
            NoticeLocale::En => ("en", include_str!("notify/en.ftl")),
        };
        let language = language
            .parse::<unic_langid::LanguageIdentifier>()
            .map_err(|_| Error::Denied)?;
        let mut bundle = fluent_bundle::FluentBundle::new(vec![language]);
        let resource =
            fluent_bundle::FluentResource::try_new(source.to_owned()).map_err(|_| Error::Denied)?;
        bundle.add_resource(resource).map_err(|_| Error::Denied)?;
        let translate = |key: &str| {
            let pattern = bundle
                .get_message(key)
                .and_then(|message| message.value())
                .ok_or(Error::Denied)?;
            let mut errors = Vec::new();
            let text = bundle
                .format_pattern(pattern, None, &mut errors)
                .into_owned();
            if !errors.is_empty() {
                return Err(Error::Denied);
            }
            Ok(text)
        };
        Ok(NoticeText {
            subject: translate(self.kind.key())?,
            body: translate(&format!("{}-body", self.kind.key()))?,
            listing_path: format!("/bazaar/{}", self.listing),
        })
    }
}

// The runtime supplies the same current public evidence as the mounted catalogue.
#[derive(Debug)]
struct AuctionEvidence(crate::game::Authority);

#[derive(Debug)]
struct PortalInbox;

impl NoticeSink for PortalInbox {
    async fn enqueue(
        &self,
        db: &mut PgConnection,
        delivery_id: Uuid,
        notice: &BazaarNotice,
    ) -> Result<(), Error> {
        let locale: String = sqlx::query_scalar("SELECT locale FROM accounts WHERE id=$1")
            .bind(notice.recipient)
            .fetch_one(&mut *db)
            .await?;
        let locale = match locale.as_str() {
            "en" => NoticeLocale::En,
            "pl" => NoticeLocale::Pl,
            _ => return Err(Error::Denied),
        };
        let text = notice.render(locale)?;
        sqlx::query(
            "INSERT INTO notifications(id,account_id,category,subject,body)
             VALUES($1,$2,'bazaar',$3,$4) ON CONFLICT(id) DO NOTHING",
        )
        .bind(delivery_id)
        .bind(notice.recipient)
        .bind(text.subject)
        .bind(text.body)
        .execute(db)
        .await?;
        Ok(())
    }
}

async fn locked_auction(db: &mut PgConnection, id: Uuid) -> Result<Option<Listing>, Error> {
    Ok(sqlx::query_as(
        "SELECT l.* FROM bazaar_listings l JOIN bazaar_authority_assets a ON a.listing_id=l.id
         WHERE l.id=$1 AND l.form='auction' AND a.publication_consent
           AND a.refusal_code IS NULL AND NOT a.cancel_requested
           AND NOT EXISTS(SELECT 1 FROM bazaar_moderation_holds WHERE listing_id=l.id)
         FOR SHARE OF l,a",
    )
    .bind(id)
    .fetch_optional(db)
    .await?)
}

fn notice_evidence_error(error: crate::game::Error) -> Error {
    match error {
        crate::game::Error::Database(error) => error.into(),
        _ => Error::Denied,
    }
}

enum PublicAuction {
    Character(Box<SaleSnapshot>),
    Item(Publication),
}

impl AuctionEvidence {
    async fn public(
        &self,
        db: &mut PgConnection,
        listing: &Listing,
    ) -> Result<Option<PublicAuction>, Error> {
        if listing.state != State::Active {
            return Ok(None);
        }
        let result = match listing.kind {
            Kind::Character => self
                .0
                .approved(db, listing)
                .await
                .map(|v| v.map(|snapshot| PublicAuction::Character(Box::new(snapshot)))),
            Kind::Item => self
                .0
                .publication(db, listing)
                .await
                .map(|v| v.map(PublicAuction::Item)),
        };
        match result {
            Err(Error::Denied) => Ok(None),
            result => result,
        }
    }

    async fn won(
        &self,
        db: &mut PgConnection,
        listing: &Listing,
        notice: &BazaarNotice,
    ) -> Result<bool, Error> {
        if listing.state != State::Completed || listing.leader != Some(notice.recipient) {
            return Ok(false);
        }
        let query = match listing.currency {
            Currency::Coins => {
                "SELECT * FROM bazaar_settlements
                 WHERE listing_id=$1 AND id=$2 AND buyer=$3 AND seller=$4 AND completed_at IS NOT NULL
                 FOR SHARE"
            }
            Currency::Gold => {
                "SELECT id,listing_id,buyer,seller,'gold'::bazaar_currency AS currency,
                        gross_amount AS amount,fee_amount AS commission,seller_amount AS seller_net,
                        hold_id AS reservation
                 FROM bazaar_authority_gold_sales
                 WHERE listing_id=$1 AND id=$2 AND buyer=$3 AND seller=$4 AND completed_at IS NOT NULL
                 FOR SHARE"
            }
        };
        let sale: Option<Settlement> = sqlx::query_as(query)
            .bind(listing.id)
            .bind(notice.evidence)
            .bind(notice.recipient)
            .bind(listing.owner)
            .fetch_optional(&mut *db)
            .await?;
        let Some(sale) = sale else { return Ok(false) };
        match self.0.delivered(db, &sale).await {
            Ok(true) => Ok(true),
            Ok(false) if listing.kind == Kind::Character => self.unlocked_win(db, &sale).await,
            Err(Error::Denied) => Ok(false),
            result => result,
        }
    }

    async fn unlocked_win(&self, db: &mut PgConnection, sale: &Settlement) -> Result<bool, Error> {
        // Character unlock can replace DELIVERED before the inbox worker runs.
        // Recheck the original CC1 transfer at the current restore cut.
        let restore_lock: Option<i16> =
            sqlx::query_scalar("SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE")
                .fetch_optional(&mut *db)
                .await?;
        if restore_lock.is_none() {
            return Ok(false);
        }
        let authority = &self.0;
        let epoch = authority.fence.projection_epoch.to_string();
        let generation = authority.fence.recovery_generation.to_string();
        let issuer_matches: Option<bool> = sqlx::query_scalar(
            "SELECT projection_epoch=$1::text::numeric AND recovery_generation=$2::text::numeric
             FROM bazaar_game_issuer WHERE singleton FOR SHARE",
        )
        .bind(&epoch)
        .bind(&generation)
        .fetch_optional(&mut *db)
        .await?;
        if issuer_matches != Some(true) {
            return Ok(false);
        }
        let current: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM bazaar_authority_assets a JOIN bazaar_game_projections s
                   ON s.subject=a.listing_id AND s.source_authority=$1 AND s.kind='STATUS'
                JOIN bazaar_game_projections w ON w.source_authority=s.source_authority
                   AND w.kind='WATERMARK' AND w.subject='00000000-0000-0000-0000-000000000000'
                JOIN bazaar_authority_resync r ON r.projection_epoch=s.projection_epoch
                   AND r.recovery_generation=$3::text::numeric
                WHERE a.listing_id=$4 AND s.projection_epoch=$2::text::numeric
                   AND w.projection_epoch=s.projection_epoch
                   AND s.canonical_body::jsonb->>'state'='UNLOCKED'
                   AND s.canonical_body::jsonb->>'asset_kind'='CHARACTER'
                   AND s.canonical_body::jsonb->>'asset_id'=a.asset_id::text
                   AND s.canonical_body::jsonb->>'seller_account_id'=$5
                   AND w.projection_revision BETWEEN floor(extract(epoch FROM statement_timestamp()))-29
                       AND w.source_observed_at
                   AND w.source_observed_at<=floor(extract(epoch FROM statement_timestamp()))+1
                   AND NOT EXISTS(SELECT 1 FROM bazaar_game_quarantine q
                       WHERE q.source_authority=s.source_authority
                         AND ((q.kind='STATUS' AND q.subject=s.subject)
                           OR (q.kind='WATERMARK' AND q.subject=w.subject)))
                   AND NOT EXISTS(SELECT 1 FROM character_restore_notices
                       WHERE new_recovery_generation > lpad($3,20,'0'))
             )",
        )
        .bind(&authority.config.projection_authority)
        .bind(&epoch)
        .bind(&generation)
        .bind(sale.listing_id)
        .bind(sale.seller.to_string())
        .fetch_one(&mut *db)
        .await?;
        if !current {
            return Ok(false);
        }
        let proof = crate::game::runtime::characters::proof(
            authority,
            db,
            sale.listing_id,
            "BAZAAR_SETTLEMENT",
        )
        .await;
        let (_, receipt, bind, _) = match proof {
            Ok(Some(proof)) => proof,
            Err(crate::game::Error::Database(error)) => return Err(error.into()),
            _ => return Ok(false),
        };
        use oteryn_internal_api::canonical::Value;
        let intent: serde_json::Value =
            serde_json::from_slice(bind.bytes()).map_err(|_| Error::Denied)?;
        Ok(
            receipt.get("to_account_id") == Some(&Value::String(sale.buyer.to_string()))
                && receipt.get("projection_epoch") == Some(&Value::String(epoch))
                && intent["sale_id"].as_str() == Some(sale.id.to_string().as_str())
                && intent["funding"]["reservation_id"].as_str()
                    == Some(sale.reservation.to_string().as_str())
                && intent["funding"]["gross_amount"].as_str()
                    == Some(sale.amount.to_string().as_str())
                && intent["funding"]["currency"].as_str()
                    == Some(match sale.currency {
                        Currency::Coins => "COINS",
                        Currency::Gold => "GOLD",
                    }),
        )
    }
}

impl NoticeEvidence for AuctionEvidence {
    async fn verify(
        &self,
        db: &mut PgConnection,
        notice: &BazaarNotice,
        now: OffsetDateTime,
    ) -> Result<bool, Error> {
        Ok(matches!(
            self.delivery_decision(db, notice, now).await?,
            NoticeDecision::Deliver
        ))
    }

    async fn delivery_decision(
        &self,
        db: &mut PgConnection,
        notice: &BazaarNotice,
        now: OffsetDateTime,
    ) -> Result<NoticeDecision, Error> {
        if notice.transition != notice.evidence {
            return Ok(NoticeDecision::Suppress);
        }
        let accounts = crate::game::PlatformAccounts {
            enabled: true,
            session_hash: None,
        };
        if !accounts
            .state(db, notice.recipient)
            .await?
            .is_some_and(crate::AccountState::allows_trade)
        {
            return Ok(NoticeDecision::Suppress);
        }
        let Some(listing) = locked_auction(db, notice.listing).await? else {
            return Ok(NoticeDecision::Suppress);
        };
        if listing.owner == notice.recipient {
            return Ok(NoticeDecision::Suppress);
        }
        let won = notice.kind == NoticeKind::Won;
        let relevant = if won {
            listing.state == State::Completed && listing.leader == Some(notice.recipient)
        } else {
            listing.state == State::Active && listing.ends_at > now
        };
        if !relevant {
            return Ok(NoticeDecision::Suppress);
        }
        if !self.0.fresh(db).await.map_err(notice_evidence_error)? {
            return Ok(NoticeDecision::Retry);
        }
        if won {
            return self.won(db, &listing, notice).await.map(Into::into);
        }
        let Some(public) = self.public(db, &listing).await? else {
            return Ok(NoticeDecision::Suppress);
        };
        let valid = match notice.kind {
            NoticeKind::Outbid => Ok(listing
                .leader
                .is_some_and(|leader| leader != notice.recipient)),
            NoticeKind::EndingSoon => watched_deadline(db, &listing, notice, now).await,
            NoticeKind::MatchingSearch => {
                let published: Option<OffsetDateTime> = sqlx::query_scalar(
                    "SELECT occurred_at FROM bazaar_notice_subscriptions
                     WHERE listing_id=$1 AND kind='matching-search' AND transition_id=$2",
                )
                .bind(listing.id)
                .bind(notice.transition)
                .fetch_optional(&mut *db)
                .await?;
                let Some(published) = published else {
                    return Ok(NoticeDecision::Suppress);
                };
                saved_search_matches(db, &listing, &public, notice.recipient, published).await
            }
            // The mounted runtime has no negotiated offer flow.
            NoticeKind::Won | NoticeKind::NewOffer => Ok(false),
        }?;
        Ok(valid.into())
    }
}

async fn watched_deadline(
    db: &mut PgConnection,
    listing: &Listing,
    notice: &BazaarNotice,
    now: OffsetDateTime,
) -> Result<bool, Error> {
    if listing.ends_at <= now || listing.ends_at > now + time::Duration::hours(1) {
        return Ok(false);
    }
    let watched: Option<Uuid> = sqlx::query_scalar(
        "SELECT w.account FROM bazaar_watches w
         JOIN bazaar_notification_outbox o ON o.transition_id=$3 AND o.kind='ending-soon'
            AND o.recipient_id=w.account AND o.listing_id=w.listing_id
         WHERE w.listing_id=$1 AND w.account=$2 AND w.created_at <= o.created_at
           AND bazaar_notice_deadline_id(w.listing_id,$4)=$3
         FOR SHARE OF w",
    )
    .bind(listing.id)
    .bind(notice.recipient)
    .bind(notice.evidence)
    .bind(listing.ends_at)
    .fetch_optional(db)
    .await?;
    Ok(watched.is_some())
}

async fn saved_search_matches(
    db: &mut PgConnection,
    listing: &Listing,
    public: &PublicAuction,
    recipient: Uuid,
    published: OffsetDateTime,
) -> Result<bool, Error> {
    let searches: Vec<String> = sqlx::query_scalar(
        "SELECT query FROM bazaar_saved_searches WHERE account=$1 AND updated_at <= $2
         ORDER BY name LIMIT 50 FOR SHARE",
    )
    .bind(recipient)
    .bind(published)
    .fetch_all(db)
    .await?;
    Ok(searches.iter().any(|raw| {
        serde_json::from_str::<SearchQuery>(raw)
            .is_ok_and(|query| query.validate().is_ok() && public.matches(listing, &query))
    }))
}

impl PublicAuction {
    fn matches(&self, listing: &Listing, query: &SearchQuery) -> bool {
        let (kind, name, level, skills) = match self {
            Self::Character(snapshot) => (
                "character",
                snapshot.name.as_str(),
                Some(snapshot.level),
                snapshot.skills.as_slice(),
            ),
            Self::Item(publication) => ("item", publication.name.as_str(), None, &[][..]),
        };
        let currency = match listing.currency {
            Currency::Coins => "coins",
            Currency::Gold => "gold",
        };
        query.tab == SearchTab::Current
            && query.kind.as_deref().is_none_or(|value| value == kind)
            && query.form.as_deref().is_none_or(|value| value == "auction")
            && query
                .currency
                .as_deref()
                .is_none_or(|value| value == currency)
            && name
                .to_lowercase()
                .contains(&query.text.trim().to_lowercase())
            && query.price_min.is_none_or(|min| listing.price >= min)
            && query.price_max.is_none_or(|max| listing.price <= max)
            && (!query.with_bids || listing.leader.is_some())
            && !query.rare_name
            && query.achievement_points_min.is_none()
            && query.achievement_points_max.is_none()
            && matches_range(level, query.level_min, query.level_max)
            && (!matches!(query.sort, SearchSort::LevelAsc | SearchSort::LevelDesc)
                || level.is_some())
            && query.skill.as_ref().is_none_or(|key| {
                skills.iter().any(|skill| {
                    &skill.key == key
                        && matches_range(Some(skill.level), query.skill_min, query.skill_max)
                })
            })
            && query
                .facets
                .iter()
                .all(|(field, value)| self.matches_facet(*field, value))
    }

    fn matches_facet(&self, field: SearchField, value: &str) -> bool {
        match (self, field) {
            (Self::Item(item), SearchField::Item) => item.name == value,
            (Self::Character(character), SearchField::World) => character.world == value,
            (Self::Character(character), SearchField::Vocation) => {
                character.vocation.to_string() == value
            }
            (Self::Character(character), SearchField::Item) => character
                .items
                .as_ref()
                .is_some_and(|items| items.iter().any(|item| item.key == value)),
            (Self::Character(character), SearchField::StoreGrant) => character
                .store_grants
                .as_ref()
                .is_some_and(|grants| grants.iter().any(|grant| grant == value)),
            (Self::Character(character), SearchField::Outfit) => {
                has_progress(character.outfits.as_deref(), value)
            }
            (Self::Character(character), SearchField::Mount) => {
                has_progress(character.mounts.as_deref(), value)
            }
            (Self::Character(character), SearchField::Quest) => {
                has_progress(character.quests.as_deref(), value)
            }
            (Self::Character(character), SearchField::Achievement) => {
                has_progress(character.achievements.as_deref(), value)
            }
            _ => false,
        }
    }
}

fn matches_range(value: Option<u64>, min: Option<i64>, max: Option<i64>) -> bool {
    (min.is_none() && max.is_none())
        || value.is_some_and(|value| {
            min.is_none_or(|min| value >= min as u64) && max.is_none_or(|max| value <= max as u64)
        })
}

fn has_progress(values: Option<&[crate::characters::Progress]>, key: &str) -> bool {
    values.is_some_and(|values| values.iter().any(|item| item.key == key))
}

pub const PORTAL_NOTICE_JOB: &str = "bazaar.notifications";
const SUBSCRIPTION_PAGE: i64 = 16;

#[derive(sqlx::FromRow)]
struct SubscriptionWork {
    listing_id: Uuid,
    kind: String,
    transition_id: Uuid,
    occurred_at: OffsetDateTime,
    after_account: Uuid,
}

impl BazaarNotifications<AuctionEvidence, PortalInbox> {
    async fn fan_out_subscriptions(&self) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        crate::locking::listing_gate(&mut tx).await?;
        // Lock listing before its queue row, matching the trigger's lock order.
        let key: Option<(Uuid, String)> = sqlx::query_as(
            "SELECT q.listing_id,q.kind FROM bazaar_notice_subscriptions q
             JOIN bazaar_listings l ON l.id=q.listing_id
             WHERE NOT q.done AND q.run_after <= statement_timestamp()
             ORDER BY q.run_after,q.listing_id,q.kind LIMIT 1 FOR SHARE OF l SKIP LOCKED",
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some((id, kind)) = key else { return Ok(()) };
        let work: Option<SubscriptionWork> = sqlx::query_as(
            "SELECT listing_id,kind,transition_id,occurred_at,after_account
             FROM bazaar_notice_subscriptions
             WHERE listing_id=$1 AND kind=$2 AND NOT done AND run_after <= statement_timestamp()
             FOR UPDATE SKIP LOCKED",
        )
        .bind(id)
        .bind(kind)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(work) = work else { return Ok(()) };
        let mut after = work.after_account;
        let listing = locked_auction(&mut tx, id).await?;
        let listing =
            listing.filter(|l| l.state == State::Active && l.ends_at > OffsetDateTime::now_utc());
        let retry = listing.is_some()
            && !self
                .evidence
                .0
                .fresh(&mut tx)
                .await
                .map_err(notice_evidence_error)?;
        let done = if retry {
            false
        } else if let Some(listing) = listing
            && let Some(public) = self.evidence.public(&mut tx, &listing).await?
        {
            let recipients = work.recipients(&mut tx).await?;
            for &recipient in &recipients {
                if recipient != listing.owner
                    && (work.kind == "ending-soon"
                        || saved_search_matches(
                            &mut tx,
                            &listing,
                            &public,
                            recipient,
                            work.occurred_at,
                        )
                        .await?)
                {
                    sqlx::query(
                        "INSERT INTO bazaar_notification_outbox(transition_id,listing_id,recipient_id,evidence_id,kind,created_at)
                         VALUES($1,$2,$3,$1,$4,clock_timestamp()) ON CONFLICT(transition_id,recipient_id,kind) DO NOTHING",
                    )
                    .bind(work.transition_id)
                    .bind(id)
                    .bind(recipient)
                    .bind(&work.kind)
                    .execute(&mut *tx)
                    .await?;
                }
                after = recipient;
            }
            recipients.len() < SUBSCRIPTION_PAGE as usize
        } else {
            true
        };
        sqlx::query(
            "UPDATE bazaar_notice_subscriptions SET after_account=$3,done=$4,run_after=clock_timestamp()
                 + CASE WHEN $5 THEN interval '15 seconds' ELSE interval '0' END
             WHERE listing_id=$1 AND kind=$2",
        )
        .bind(id)
        .bind(&work.kind)
        .bind(after)
        .bind(done)
        .bind(retry)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

impl SubscriptionWork {
    async fn recipients(&self, db: &mut PgConnection) -> Result<Vec<Uuid>, Error> {
        Ok(if self.kind == "ending-soon" {
            // Share the final-hour boundary with concurrent watch creation.
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 64007))")
                .bind(self.listing_id)
                .execute(&mut *db)
                .await?;
            sqlx::query_scalar(
                "SELECT account FROM bazaar_watches WHERE listing_id=$1 AND account>$2
                 ORDER BY account LIMIT $3",
            )
            .bind(self.listing_id)
            .bind(self.after_account)
            .bind(SUBSCRIPTION_PAGE)
            .fetch_all(db)
            .await?
        } else {
            sqlx::query_scalar(
                "SELECT DISTINCT account FROM bazaar_saved_searches WHERE account>$1 AND updated_at<=$2
                 ORDER BY account LIMIT $3",
            )
            .bind(self.after_account)
            .bind(self.occurred_at)
            .bind(SUBSCRIPTION_PAGE)
            .fetch_all(db)
            .await?
        })
    }
}

#[derive(Debug)]
pub struct PortalNotices(pub crate::game::runtime::Runtime);

impl oteryn_db::outbox::Cleanup for PortalNotices {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async move {
            self.0.config.current().map_err(|error| error.to_string())?;
            let notices = BazaarNotifications {
                pool: self.0.pool.clone(),
                evidence: AuctionEvidence(self.0.authority().clone()),
                sink: PortalInbox,
                flags: NotificationFlags { enabled: true },
            };
            // Dispatch existing notices even if subscription discovery fails.
            let discovery = notices.fan_out_subscriptions().await;
            for _ in 0..SUBSCRIPTION_PAGE {
                if !notices
                    .dispatch_one()
                    .await
                    .map_err(|error| error.to_string())?
                {
                    break;
                }
            }
            discovery.map_err(|error| error.to_string())
        })
    }
}

#[cfg(test)]
mod tests;
