//! T64 restrictive policy. G-7 revision 2, §§1, 5, 7–9 governs compensation.
//! T59/T60 are not available: approved public facts and paid promotion use narrow
//! transaction-local ports. Missing adapters deny, without manufacturing evidence.
use crate::{Accounts, Error, State};
use serde::Deserialize;
use sqlx::{PgConnection, PgPool};
use std::future::Future;
use time::OffsetDateTime;
use uuid::Uuid;

const MAX_REPORT_DETAIL_CHARS: usize = 1000;

#[cfg(test)]
#[path = "moderation_tests.rs"]
mod tests;
#[path = "moderation_web.rs"]
pub mod web;

#[derive(Debug, Clone, Copy, Default)]
pub struct Flags {
    pub enabled: bool,
    pub public_profiles: bool,
    pub promotions: bool,
}

/// Contains only currently approved public facts, never account email or bid maxima.
#[derive(Debug, Clone)]
pub struct SellerProfile {
    pub character_name: String,
    pub joined: String,
    pub completed_transactions: i64,
    pub listings: Vec<PublicListing>,
}
#[derive(Debug, Clone)]
pub struct PublicListing {
    pub id: Uuid,
    pub title: String,
    pub featured: bool,
}
/// A public seller identifier and the account it currently names. The account
/// stays server-side; only the character identifier is ever published.
#[derive(Debug, Clone, Copy)]
pub struct PublicSeller {
    pub account: Uuid,
    pub character: Uuid,
}
/// Recheck current ownership, privacy, epoch, recovery and freshness before returning
/// public facts. Unproven facts return None, including a hidden selected Character.
pub trait PublicViews: Send + Sync {
    /// Resolve the public main-character identifier. Runs before the caller
    /// opens its transaction, so an adapter may use the pool.
    fn resolve(
        &self,
        public: Uuid,
    ) -> impl Future<Output = Result<Option<PublicSeller>, Error>> + Send;
    /// Current facts and visible listings, on the caller's connection only.
    /// `only` limits the listings to that one.
    fn seller(
        &self,
        db: &mut PgConnection,
        seller: PublicSeller,
        only: Option<Uuid>,
    ) -> impl Future<Output = Result<Option<SellerProfile>, Error>> + Send;
    fn listing_visible(
        &self,
        db: &mut PgConnection,
        listing: Uuid,
    ) -> impl Future<Output = Result<bool, Error>> + Send;
}
/// Debit coins and write the immutable Wallet ledger in this transaction.
/// The key is the promotion ID; errors roll back the promotion and debit together.
pub trait PromotionLedger: Send + Sync {
    /// Whether the installed adapter can settle a promotion.
    fn available(&self) -> bool;

    fn debit(
        &self,
        db: &mut PgConnection,
        owner: Uuid,
        amount: i64,
        key: Uuid,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}
#[derive(Debug, Clone, Copy)]
pub struct PendingIntegration;
impl PublicViews for PendingIntegration {
    async fn resolve(&self, _: Uuid) -> Result<Option<PublicSeller>, Error> {
        Ok(None)
    }
    async fn seller(
        &self,
        _: &mut PgConnection,
        _: PublicSeller,
        _: Option<Uuid>,
    ) -> Result<Option<SellerProfile>, Error> {
        Ok(None)
    }
    async fn listing_visible(&self, _: &mut PgConnection, _: Uuid) -> Result<bool, Error> {
        Ok(false)
    }
}
impl Accounts for PendingIntegration {
    async fn state(
        &self,
        _: &mut PgConnection,
        _: Uuid,
    ) -> Result<Option<crate::AccountState>, Error> {
        Ok(None)
    }
}
impl PromotionLedger for PendingIntegration {
    fn available(&self) -> bool {
        false
    }

    async fn debit(&self, _: &mut PgConnection, _: Uuid, _: i64, _: Uuid) -> Result<(), Error> {
        Err(Error::Denied)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct PromotionQuote {
    pub revision: Uuid,
    pub amount: i64,
}

#[derive(Debug, Clone)]
pub struct Moderation<A, V, L> {
    pool: PgPool,
    accounts: A,
    views: V,
    ledger: L,
    flags: Flags,
}
impl<A: Accounts, V: PublicViews, L: PromotionLedger> Moderation<A, V, L> {
    pub fn new(pool: PgPool, accounts: A, views: V, ledger: L, flags: Flags) -> Self {
        Self {
            pool,
            accounts,
            views,
            ledger,
            flags,
        }
    }
    fn enabled(&self) -> Result<(), Error> {
        if self.flags.enabled {
            Ok(())
        } else {
            Err(Error::Disabled)
        }
    }
    async fn authorize(&self, db: &mut PgConnection, actor: Uuid) -> Result<(), Error> {
        if actor.is_nil()
            || !self
                .accounts
                .state(db, actor)
                .await?
                .is_some_and(|s| s.allows_trade())
        {
            return Err(Error::Denied);
        }
        Ok(())
    }
    /// The public profile named by a seller's main-character identifier.
    pub async fn seller(&self, public: Uuid) -> Result<SellerProfile, Error> {
        self.seller_showing(public, None).await
    }

    pub(crate) async fn seller_showing(
        &self,
        public: Uuid,
        only: Option<Uuid>,
    ) -> Result<SellerProfile, Error> {
        self.enabled()?;
        if !self.flags.public_profiles {
            return Err(Error::Disabled);
        }
        valid_id(public)?;
        // Resolved first: never hold one pool connection while acquiring another.
        let key = self.views.resolve(public).await?.ok_or(Error::NotFound)?;
        let seller = key.account;
        let mut tx = self.pool.begin().await?;
        crate::locking::listing_gate(&mut tx).await?;
        if !self
            .accounts
            .state(&mut tx, seller)
            .await?
            .is_some_and(|s| s.active)
        {
            return Err(Error::NotFound);
        }
        let mut profile = self
            .views
            .seller(&mut tx, key, only)
            .await?
            .ok_or(Error::NotFound)?;
        if profile.character_name.is_empty()
            || profile.joined.is_empty()
            || profile.completed_transactions < 0
            || profile.listings.len() > 100
        {
            return Err(Error::Denied);
        }
        let mut visible = Vec::new();
        for mut listing in profile.listings {
            let allowed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bazaar_listings l WHERE l.id=$1 AND l.owner=$2 AND l.state='active' AND l.ends_at>clock_timestamp() AND NOT EXISTS(SELECT 1 FROM bazaar_moderation_holds h WHERE h.listing_id=l.id) AND NOT (l.kind='item' AND bazaar_item_restricted(l.id,l.price)))")
                .bind(listing.id).bind(seller).fetch_one(&mut *tx).await?;
            if allowed {
                listing.featured = self.flags.promotions && sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM bazaar_promotions WHERE listing_id=$1 AND owner=$2)",
                ).bind(listing.id).bind(seller).fetch_one(&mut *tx).await?;
                visible.push(listing);
            }
        }
        profile.completed_transactions = completed_sales(&mut tx, seller).await?;
        profile.listings = visible;
        tx.commit().await?;
        Ok(profile)
    }
    pub(crate) async fn reportable(&self, actor: Uuid, listing: Uuid) -> Result<(), Error> {
        self.enabled()?;
        let mut tx = self.pool.begin().await?;
        crate::locking::listing_gate(&mut tx).await?;
        self.authorize(&mut tx, actor).await?;
        self.require_new_report(&mut tx, actor, listing).await
    }

    async fn require_new_report(
        &self,
        db: &mut PgConnection,
        actor: Uuid,
        listing: Uuid,
    ) -> Result<(), Error> {
        let (owner, state) = lock_listing(db, listing).await?;
        if actor == owner
            || state != State::Active
            || !self.views.listing_visible(db, listing).await?
        {
            return Err(Error::Denied);
        }
        let (pending, daily, duplicate): (i64, i64, bool) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE state='pending'),
                    count(*) FILTER (WHERE created_at>clock_timestamp()-interval '1 day'),
                    count(*) FILTER (WHERE state='pending' AND listing_id=$2)>0
             FROM bazaar_reports WHERE reporter=$1",
        )
        .bind(actor)
        .bind(listing)
        .fetch_one(db)
        .await?;
        if pending >= 5 || daily >= 20 || duplicate {
            return Err(Error::Denied);
        }
        Ok(())
    }

    /// Idempotency is bound to the reporter, listing, category and exact detail.
    pub async fn report(&self, actor: Uuid, input: ReportInput) -> Result<Uuid, Error> {
        self.report_with_session(actor, input, None).await
    }

    pub(crate) async fn report_with_session(
        &self,
        actor: Uuid,
        input: ReportInput,
        session: Option<&oteryn_web::session::BrowserSession>,
    ) -> Result<Uuid, Error> {
        self.enabled()?;
        input.validate()?;
        let mut tx = self.pool.begin().await?;
        crate::locking::listing_gate(&mut tx).await?;
        self.authorize(&mut tx, actor).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,64))")
            .bind(actor.to_string())
            .execute(&mut *tx)
            .await?;
        let replay: Option<(Uuid, Uuid, String, String)> = sqlx::query_as(
            "SELECT reporter, listing_id, category, detail FROM bazaar_reports WHERE id=$1",
        )
        .bind(input.id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(old) = replay {
            return if old == (actor, input.listing, input.category, input.detail) {
                Ok(input.id)
            } else {
                Err(Error::IdempotencyConflict)
            };
        }
        self.require_new_report(&mut tx, actor, input.listing)
            .await?;
        sqlx::query("INSERT INTO bazaar_reports(id,listing_id,reporter,category,detail) VALUES($1,$2,$3,$4,$5)")
            .bind(input.id).bind(input.listing).bind(actor).bind(input.category).bind(input.detail).execute(&mut *tx).await?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(input.id)
    }
    async fn authorize_promotion(&self, tx: &mut PgConnection, actor: Uuid) -> Result<(), Error> {
        if !self.ledger.available() {
            return Err(Error::Denied);
        }
        self.authorize(tx, actor).await?;
        if !self
            .accounts
            .state(tx, actor)
            .await?
            .is_some_and(|s| s.allows_listing())
        {
            return Err(Error::Denied);
        }
        Ok(())
    }

    async fn can_feature(
        &self,
        tx: &mut PgConnection,
        listing: Uuid,
        state: State,
    ) -> Result<bool, Error> {
        Ok(state == State::Active
            && !held(tx, listing).await?
            && self.views.listing_visible(tx, listing).await?)
    }

    pub async fn promotion_quote(
        &self,
        actor: Uuid,
        listing: Uuid,
    ) -> Result<PromotionQuote, Error> {
        self.enabled()?;
        if !self.flags.promotions {
            return Err(Error::Disabled);
        }
        let mut tx = self.pool.begin().await?;
        crate::locking::listing_gate(&mut tx).await?;
        self.authorize_promotion(&mut tx, actor).await?;
        let (owner, state) = lock_listing(&mut tx, listing)
            .await
            .map_err(|error| match error {
                Error::NotFound => Error::Denied,
                error => error,
            })?;
        if actor != owner || !self.can_feature(&mut tx, listing, state).await? {
            return Err(Error::Denied);
        }
        let already_featured: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM bazaar_promotions WHERE listing_id=$1)",
        )
        .bind(listing)
        .fetch_one(&mut *tx)
        .await?;
        if already_featured {
            return Err(Error::Denied);
        }
        let quote = sqlx::query_as(
            "SELECT id AS revision,promotion_price AS amount FROM bazaar_fee_revisions
             ORDER BY created_at DESC,id DESC LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Denied)?;
        tx.commit().await?;
        Ok(quote)
    }
    pub async fn promote(
        &self,
        actor: Uuid,
        listing: Uuid,
        id: Uuid,
        quote: PromotionQuote,
    ) -> Result<(), Error> {
        self.promote_with_session(actor, listing, id, quote, None)
            .await
    }

    pub(crate) async fn promote_with_session(
        &self,
        actor: Uuid,
        listing: Uuid,
        id: Uuid,
        quote: PromotionQuote,
        session: Option<&oteryn_web::session::BrowserSession>,
    ) -> Result<(), Error> {
        self.enabled()?;
        if !self.flags.promotions {
            return Err(Error::Disabled);
        }
        valid_id(id)?;
        let mut tx = self.pool.begin().await?;
        crate::locking::listing_gate(&mut tx).await?;
        self.authorize_promotion(&mut tx, actor).await?;
        let (owner, state) = lock_listing(&mut tx, listing).await?;
        if actor != owner {
            return Err(Error::Denied);
        }
        let old: Option<(Uuid, Uuid, Uuid, i64)> = sqlx::query_as(
            "SELECT id,owner,fee_revision,amount FROM bazaar_promotions WHERE listing_id=$1",
        )
        .bind(listing)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(old) = old {
            return if old == (id, actor, quote.revision, quote.amount) {
                Ok(())
            } else {
                Err(Error::IdempotencyConflict)
            };
        }
        // The promotion ID keys the debit; it cannot pay for a second listing.
        let used: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bazaar_promotions WHERE id=$1)")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        if used {
            return Err(Error::IdempotencyConflict);
        }
        if !self.can_feature(&mut tx, listing, state).await? {
            return Err(Error::Denied);
        }
        let (revision, amount): (Uuid,i64) = sqlx::query_as("SELECT id,promotion_price FROM bazaar_fee_revisions ORDER BY created_at DESC,id DESC LIMIT 1").fetch_optional(&mut *tx).await?.ok_or(Error::Denied)?;
        if quote != (PromotionQuote { revision, amount }) {
            return Err(Error::IdempotencyConflict);
        }
        if !listing_live(&mut tx, listing).await? {
            return Err(Error::Denied);
        }
        // The listing lock serializes buyers of this listing. Different listings
        // may still compete for the same operation ID.
        let claimed: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO bazaar_promotions(id,listing_id,owner,fee_revision,amount)
             VALUES($1,$2,$3,$4,$5) ON CONFLICT (id) DO NOTHING RETURNING id",
        )
        .bind(id)
        .bind(listing)
        .bind(actor)
        .bind(revision)
        .bind(amount)
        .fetch_optional(&mut *tx)
        .await?;
        if claimed.is_none() {
            return Err(Error::IdempotencyConflict);
        }
        self.ledger.debit(&mut tx, actor, amount, id).await?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::Denied);
        }
        // Wallet and session locks can outlast the listing.
        if !listing_live(&mut tx, listing).await? {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(())
    }
}
/// Completed coin and gold sales of this account, one per listing.
pub(crate) async fn completed_sales(db: &mut PgConnection, seller: Uuid) -> Result<i64, Error> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM (
             SELECT listing_id FROM bazaar_settlements WHERE seller=$1 AND completed_at IS NOT NULL
             UNION
             SELECT listing_id FROM bazaar_authority_gold_sales
             WHERE seller=$1 AND completed_at IS NOT NULL) sold
         JOIN bazaar_listings l ON l.id=sold.listing_id WHERE l.state='completed'",
    )
    .bind(seller)
    .fetch_one(db)
    .await?)
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportInput {
    pub id: Uuid,
    pub listing: Uuid,
    pub category: String,
    pub detail: String,
}
impl ReportInput {
    fn validate(&self) -> Result<(), Error> {
        valid_id(self.id)?;
        valid_id(self.listing)?;
        if !["fraud", "inappropriate", "other"].contains(&self.category.as_str())
            || !text_valid(&self.detail, 10, MAX_REPORT_DETAIL_CHARS)
        {
            return Err(Error::InvalidInput);
        }
        Ok(())
    }
}
fn valid_id(id: Uuid) -> Result<(), Error> {
    if id.is_nil() || id.get_version_num() != 7 {
        Err(Error::InvalidInput)
    } else {
        Ok(())
    }
}
fn text_valid(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.trim().chars().count()) && !s.chars().any(char::is_control)
}
async fn listing_live(db: &mut PgConnection, listing: Uuid) -> Result<bool, Error> {
    Ok(
        sqlx::query_scalar("SELECT ends_at>clock_timestamp() FROM bazaar_listings WHERE id=$1")
            .bind(listing)
            .fetch_one(db)
            .await?,
    )
}

async fn lock_listing(tx: &mut PgConnection, id: Uuid) -> Result<(Uuid, State), Error> {
    crate::locking::listing_gate(tx).await?;
    valid_id(id)?;
    sqlx::query_as("SELECT owner,state FROM bazaar_listings WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound)
}
async fn held(tx: &mut PgConnection, id: Uuid) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM bazaar_moderation_holds WHERE listing_id=$1) OR EXISTS(SELECT 1 FROM bazaar_listings WHERE id=$1 AND kind='item' AND state='active' AND bazaar_item_restricted(id,price))",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?)
}

/// Only a server-authorized staff adapter may execute these commands. Call within
/// the same transaction as the staff audit entry; never accept actor from a form.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum StaffCommand {
    Suspend {
        id: Uuid,
        listing: Uuid,
        reason: String,
    },
    RequestInvalidation {
        id: Uuid,
        listing: Uuid,
        reason: String,
    },
    ApproveInvalidation {
        id: Uuid,
        reason: String,
    },
    ReviewReport {
        id: Uuid,
        reason: String,
        accepted: bool,
    },
    Fees {
        id: Uuid,
        coin_bps: i32,
        gold_bps: i32,
        listing_fee: i64,
        promotion_price: i64,
        reason: String,
    },
    RestrictItem {
        id: Uuid,
        world: Uuid,
        family: String,
        production_key: String,
        revision_ref: String,
        minimum_value: i64,
        denied: bool,
        reason: String,
    },
}
impl StaffCommand {
    pub fn target(&self) -> Uuid {
        match self {
            Self::Suspend { listing, .. } | Self::RequestInvalidation { listing, .. } => *listing,
            Self::ApproveInvalidation { id, .. }
            | Self::ReviewReport { id, .. }
            | Self::Fees { id, .. }
            | Self::RestrictItem { id, .. } => *id,
        }
    }
    pub fn reason(&self) -> &str {
        match self {
            Self::Suspend { reason, .. }
            | Self::RequestInvalidation { reason, .. }
            | Self::ApproveInvalidation { reason, .. }
            | Self::ReviewReport { reason, .. }
            | Self::Fees { reason, .. }
            | Self::RestrictItem { reason, .. } => reason.trim(),
        }
    }

    pub fn action(&self) -> &'static str {
        match self {
            Self::Suspend { .. } => "bazaar.suspend",
            Self::RequestInvalidation { .. } => "bazaar.invalidation.request",
            Self::ApproveInvalidation { .. } => "bazaar.invalidation.approve",
            Self::ReviewReport { .. } => "bazaar.report.review",
            Self::Fees { .. } => "bazaar.fees.revise",
            Self::RestrictItem { .. } => "bazaar.items.restrict",
        }
    }
}
/// Retains all holds. Approval queues reconciliation only, with no automatic
/// dispatch, state cancellation, balance credit, fabricated receipt or asset reversal.
pub async fn lock_staff_target(tx: &mut PgConnection, command: &StaffCommand) -> Result<(), Error> {
    valid_id(command.target())?;
    // Every staff command may take an account FOR UPDATE after its target.
    // Exclude trading transactions before taking either, never upgrade a shared gate.
    sqlx::query("SELECT pg_advisory_xact_lock(64002)")
        .execute(&mut *tx)
        .await?;
    match command {
        StaffCommand::Suspend { listing, .. }
        | StaffCommand::RequestInvalidation { listing, .. } => {
            lock_listing(tx, *listing).await?;
        }
        StaffCommand::ApproveInvalidation { id, .. } => {
            let listing: Uuid = sqlx::query_scalar(
                "SELECT listing_id FROM bazaar_invalidation_requests WHERE id=$1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::NotFound)?;
            lock_listing(tx, listing).await?;
            sqlx::query("SELECT id FROM bazaar_invalidation_requests WHERE id=$1 FOR UPDATE")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        StaffCommand::ReviewReport { id, .. } => {
            sqlx::query("SELECT id FROM bazaar_reports WHERE id=$1 FOR UPDATE")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        StaffCommand::Fees { .. } => {
            sqlx::query("SELECT pg_advisory_xact_lock(64001)")
                .execute(&mut *tx)
                .await?;
        }
        StaffCommand::RestrictItem { .. } => {
            sqlx::query("SELECT pg_advisory_xact_lock(64002)")
                .execute(&mut *tx)
                .await?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaffOutcome {
    Applied,
    Replay,
}

/// Execute inside a transaction that also records the authenticated staff audit.
pub async fn execute_staff(
    tx: &mut PgConnection,
    actor: Uuid,
    command: &StaffCommand,
) -> Result<StaffOutcome, Error> {
    valid_id(actor)?;
    lock_staff_target(tx, command).await?;
    match command {
        StaffCommand::Suspend {
            id,
            listing,
            reason,
        } => {
            valid_id(*id)?;
            reason_valid(reason)?;
            // The staff gate serializes first use and retry, including across listings.
            let previous: Option<(Uuid, Uuid, String)> = sqlx::query_as(
                "SELECT actor,listing_id,reason FROM bazaar_suspension_requests WHERE id=$1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((original_actor, original_listing, original_reason)) = previous {
                return if original_actor == actor
                    && original_listing == *listing
                    && original_reason == *reason
                {
                    Ok(StaffOutcome::Replay)
                } else {
                    Err(Error::IdempotencyConflict)
                };
            }
            let (_, state) = lock_listing(tx, *listing).await?;
            if state == State::Active
                && sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM bazaar_auction_annulments WHERE listing_id=$1)",
                )
                .bind(listing)
                .fetch_one(&mut *tx)
                .await?
            {
                return Err(Error::IllegalTransition);
            }
            // A settled listing cannot be invalidated. Holding it before dispatch
            // would prevent the very handoff needed to retire the hold.
            let blocked = state == State::AwaitingDelivery && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM bazaar_listings l JOIN bazaar_authority_assets a ON a.listing_id=l.id WHERE l.id=$1 AND (
                    (l.kind='item' AND NOT EXISTS(SELECT 1 FROM bazaar_disposition_fences WHERE listing_id=$1 AND command='DeliverBazaarItem'))
                    OR (l.kind='character' AND NOT EXISTS(SELECT 1 FROM bazaar_current_transfers t JOIN character_commands c ON c.id=t.operation_id WHERE t.listing_id=$1 AND t.purpose='BAZAAR_SETTLEMENT' AND c.receipt_json::jsonb->>'outcome'='COMMITTED'))))",
            ).bind(listing).fetch_one(&mut *tx).await?;
            crate::lifecycle::transition(
                crate::lifecycle::Current::Listing(state),
                crate::lifecycle::Event::Suspend,
                crate::lifecycle::Context {
                    may_suspend_settlement: !blocked,
                    ..Default::default()
                },
            )
            .map_err(|_| Error::IllegalTransition)?;
            sqlx::query("INSERT INTO bazaar_moderation_holds(listing_id,revision,actor,reason) VALUES($1,1,$2,$3) ON CONFLICT(listing_id) DO UPDATE SET revision=bazaar_moderation_holds.revision+1,actor=$2,reason=$3,updated_at=clock_timestamp()")
                .bind(listing).bind(actor).bind(reason).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO bazaar_suspension_requests(id,actor,listing_id,reason) VALUES($1,$2,$3,$4)")
                .bind(id).bind(actor).bind(listing).bind(reason).execute(&mut *tx).await?;
        }
        StaffCommand::RequestInvalidation {
            id,
            listing,
            reason,
        } => {
            reason_valid(reason)?;
            valid_id(*id)?;
            cancellable(tx, *listing).await?;
            let revision: i64 = sqlx::query_scalar(
                "SELECT revision FROM bazaar_moderation_holds WHERE listing_id=$1",
            )
            .bind(listing)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::Denied)?;
            sqlx::query("INSERT INTO bazaar_invalidation_requests(id,listing_id,hold_revision,requested_by,reason) VALUES($1,$2,$3,$4,$5)")
                .bind(id).bind(listing).bind(revision).bind(actor).bind(reason).execute(&mut *tx).await?;
        }
        StaffCommand::ApproveInvalidation { id, reason } => {
            reason_valid(reason)?;
            // lock_staff_target already locked the listing, then the request.
            let (listing, requester, revision, state, reviewer): (Uuid, Uuid, i64, String, Option<Uuid>) =
                sqlx::query_as("SELECT listing_id,requested_by,hold_revision,state,approved_by FROM bazaar_invalidation_requests WHERE id=$1")
                    .bind(id).fetch_one(&mut *tx).await?;
            if requester == actor {
                return Err(Error::Denied);
            }
            if state == "approved" && reviewer == Some(actor) {
                return Ok(StaffOutcome::Replay);
            }
            if state != "pending" {
                return Err(Error::Denied);
            }
            cancellable(tx, listing).await?;
            let current: Option<i64> = sqlx::query_scalar(
                "SELECT revision FROM bazaar_moderation_holds WHERE listing_id=$1",
            )
            .bind(listing)
            .fetch_optional(&mut *tx)
            .await?;
            if current != Some(revision) {
                return Err(Error::Denied);
            }
            sqlx::query("UPDATE bazaar_invalidation_requests SET approved_by=$2,state='approved',updated_at=clock_timestamp() WHERE id=$1").bind(id).bind(actor).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO bazaar_moderation_outbox(id,listing_id,kind) VALUES($1,$2,'reconcile_invalidation')").bind(id).bind(listing).execute(&mut *tx).await?;
        }
        StaffCommand::ReviewReport {
            id,
            accepted,
            reason,
        } => {
            reason_valid(reason)?;
            let reporter: Uuid =
                sqlx::query_scalar("SELECT reporter FROM bazaar_reports WHERE id=$1 FOR UPDATE")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or(Error::NotFound)?;
            if actor == reporter {
                return Err(Error::Denied);
            }
            let result=sqlx::query("UPDATE bazaar_reports SET state=$2,reviewed_by=$3,updated_at=clock_timestamp() WHERE id=$1 AND state='pending'")
                .bind(id).bind(if *accepted {"accepted"} else {"dismissed"}).bind(actor).execute(&mut *tx).await?;
            if result.rows_affected() != 1 {
                return Err(Error::IllegalTransition);
            }
        }
        StaffCommand::Fees {
            id,
            coin_bps,
            gold_bps,
            listing_fee,
            promotion_price,
            reason,
        } => {
            reason_valid(reason)?;
            if (*coin_bps, *gold_bps, *listing_fee) != (1000, 250, 0) || *promotion_price <= 0 {
                return Err(Error::InvalidInput);
            }
            sqlx::query("SELECT pg_advisory_xact_lock(64001)")
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO bazaar_fee_revisions(id,actor,coin_bps,gold_bps,listing_fee,promotion_price,reason) VALUES($1,$2,$3,$4,$5,$6,$7)")
                .bind(id).bind(actor).bind(coin_bps).bind(gold_bps).bind(listing_fee).bind(promotion_price).bind(reason).execute(&mut *tx).await?;
        }
        StaffCommand::RestrictItem {
            id,
            world,
            family,
            production_key,
            revision_ref,
            minimum_value,
            denied,
            reason,
        } => {
            reason_valid(reason)?;
            valid_id(*id)?;
            valid_id(*world)?;
            if *minimum_value <= 0
                || ![family, production_key, revision_ref]
                    .iter()
                    .all(|s| definition_key(s))
            {
                return Err(Error::InvalidInput);
            }
            sqlx::query("SELECT pg_advisory_xact_lock(64002)")
                .execute(&mut *tx)
                .await?;
            // Restrictive policy fences active item listings in the trading
            // trigger and public checks without locking lifetime history.
            sqlx::query("INSERT INTO bazaar_item_restrictions(id,world_id,family,production_key,revision_ref,minimum_value,denied,actor,reason) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)")
                .bind(id).bind(world).bind(family).bind(production_key).bind(revision_ref).bind(minimum_value).bind(denied).bind(actor).bind(reason).execute(&mut *tx).await?;
        }
    }
    Ok(StaffOutcome::Applied)
}
fn reason_valid(reason: &str) -> Result<(), Error> {
    if reason.chars().count() <= 500 && text_valid(reason, 10, 500) {
        Ok(())
    } else {
        Err(Error::InvalidInput)
    }
}
fn definition_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes().enumerate().all(|(i, c)| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || (i > 0 && b"._:/-".contains(&c))
        })
}
async fn cancellable(tx: &mut PgConnection, listing: Uuid) -> Result<(), Error> {
    let (_, state) = lock_listing(tx, listing).await?;
    let settlement: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bazaar_settlements WHERE listing_id=$1)
                                OR EXISTS(SELECT 1 FROM bazaar_auction_annulments WHERE listing_id=$1)")
            .bind(listing)
            .fetch_one(&mut *tx)
            .await?;
    if !matches!(state, State::Draft | State::Active) || settlement {
        return Err(Error::IllegalTransition);
    }
    Ok(())
}

/// Apply only to a fresh, current-generation admitted Game catalog decision.
/// Unknown, absent and stale Game decisions must be passed as None, never true.
pub async fn item_allowed(
    db: &mut PgConnection,
    world: Uuid,
    definition: (&str, &str, &str),
    game_tradeable: Option<bool>,
    value: i64,
) -> Result<bool, Error> {
    if game_tradeable != Some(true)
        || world.is_nil()
        || value <= 0
        || ![definition.0, definition.1, definition.2]
            .iter()
            .all(|s| definition_key(s))
    {
        return Ok(false);
    }
    let restriction:Option<(bool,i64)>=sqlx::query_as("SELECT denied,minimum_value FROM bazaar_item_restrictions WHERE world_id=$1 AND family=$2 AND production_key=$3 AND revision_ref=$4 ORDER BY created_at DESC,id DESC LIMIT 1")
        .bind(world).bind(definition.0).bind(definition.1).bind(definition.2).fetch_optional(db).await?;
    Ok(restriction.is_none_or(|(denied, minimum)| !denied && value >= minimum))
}
#[derive(Debug, sqlx::FromRow)]
pub struct PendingReport {
    pub id: Uuid,
    pub listing_id: Uuid,
    pub category: String,
    pub detail: String,
    pub created_at: OffsetDateTime,
}
pub async fn pending_reports(db: &mut PgConnection) -> Result<Vec<PendingReport>, Error> {
    Ok(sqlx::query_as("SELECT id,listing_id,category,detail,created_at FROM bazaar_reports WHERE state='pending' ORDER BY created_at,id LIMIT 100").fetch_all(db).await?)
}

/// Hold the shared moderation gate before locking accounts or listings for handoff.
pub async fn lock_listing_policy(db: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
    crate::locking::listing_gate(db).await
}
