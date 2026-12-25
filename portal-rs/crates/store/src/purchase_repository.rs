use super::*;
use crate::{catalog::Offer, web::Access};
use oteryn_wallet::{
    AccountStateReader, AdjustmentKind, AuditHook, Ledger, NumericHistoryPage, Refusal,
    TransferBlockCheck,
};
use oteryn_wallet::{
    native_intent,
    op_auth::{self, Binding, Effect},
};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, PgPool, Postgres, Row, Transaction};
use time::OffsetDateTime;
use tokio::sync::Mutex;

/// Services can wait for the player, so each account has its own bound.
const MAX_OPEN_SERVICES: i64 = 32;
const NAME_CHANGE: &str = "store:character-name-change";
const SEX_CHANGE: &str = "store:character-sex-change";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountState {
    Active,
    Restricted,
    Missing,
    Unknown,
}
/// Read authoritative identity and lock its row in the supplied transaction.
/// The adapter must fence account termination, bans and other purchase restrictions.
pub trait Accounts: Send + Sync {
    fn state(
        &self,
        connection: &mut PgConnection,
        account: Uuid,
    ) -> impl Future<Output = Result<AccountState, Error>> + Send;
}
#[derive(Debug)]
pub struct Purchases<A, B, H, C> {
    pool: PgPool,
    settings: Settings,
    wallet: Ledger<A, B, H>,
    own_use_wallet: Ledger<A, B, H>,
    coin_maturity: bool,
    native_wire: bool,
    #[cfg(test)]
    browser_item_offers: bool,
    browser_roster_authority: Option<String>,
    native_catalog: Mutex<Option<PgConnection>>,
    accounts: C,
    premium: crate::premium::repository::Ledger,
}
enum PurchaseChannel<'a> {
    Legacy,
    Browser {
        access: &'a dyn Access,
        session: Option<&'a oteryn_web::session::BrowserSession>,
    },
    Native(native_intent::Proof<'a>),
}

impl<A: AccountStateReader, B: TransferBlockCheck, H: AuditHook, C: Accounts>
    Purchases<A, B, H, C>
{
    /// Wallet adapters retain account authorization and transactional auditing.
    /// The audit hook must authorize the buyer's purchase debit, never staff power.
    pub fn new(
        pool: PgPool,
        settings: Settings,
        wallet: Ledger<A, B, H>,
        accounts: C,
        premium: crate::premium::repository::Ledger,
    ) -> Self
    where
        A: Clone,
        B: Clone,
        H: Clone,
    {
        Self::new_with_maturity(
            pool,
            settings,
            wallet,
            accounts,
            premium,
            oteryn_wallet::coin_maturity_enabled(),
        )
    }

    pub(super) fn new_with_maturity(
        pool: PgPool,
        settings: Settings,
        wallet: Ledger<A, B, H>,
        accounts: C,
        premium: crate::premium::repository::Ledger,
        coin_maturity: bool,
    ) -> Self
    where
        A: Clone,
        B: Clone,
        H: Clone,
    {
        let wallet = wallet.with_coin_maturity(coin_maturity);
        let own_use_wallet = wallet
            .clone()
            .with_adjustment_kind(AdjustmentKind::StoreOwnUse);
        Self {
            pool,
            settings,
            wallet: wallet.with_adjustment_kind(AdjustmentKind::StorePurchase),
            own_use_wallet,
            coin_maturity,
            browser_roster_authority: None,
            native_wire: false,
            #[cfg(test)]
            browser_item_offers: false,
            native_catalog: Mutex::new(None),
            accounts,
            premium,
        }
    }
    pub(super) fn with_native_wire(mut self, enabled: bool) -> Self {
        self.native_wire = enabled;
        self.coin_maturity |= enabled;
        self.wallet = self.wallet.with_coin_maturity(self.coin_maturity);
        self.own_use_wallet = self.own_use_wallet.with_coin_maturity(self.coin_maturity);
        self
    }

    pub(crate) fn with_browser_roster_authority(mut self, authority: Option<String>) -> Self {
        self.browser_roster_authority = authority;
        self
    }

    pub(super) async fn ensure_native_catalog(&self) -> Result<(), Error> {
        let capability = self.settings.selected_v2().ok_or(Error::Unavailable)?;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut pin = self.native_catalog.lock().await;
            if let Some(session) = pin.as_mut()
                && session.ping().await.is_ok()
            {
                return Ok(());
            }
            *pin = None;
            let session =
                crate::catalog::pin_native_revision(&self.pool, &capability.catalog_revision)
                    .await?
                    .ok_or(Error::Unavailable)?;
            *pin = Some(session);
            Ok(())
        })
        .await
        .map_err(|_| Error::Unavailable)?
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }
    #[cfg(test)]
    pub(crate) fn with_browser_item_offers(mut self) -> Self {
        self.browser_item_offers = true;
        self
    }

    pub(crate) fn allows_browser_offer(&self, offer: &Offer) -> bool {
        let rollout = offer.available();
        #[cfg(test)]
        let rollout = rollout || self.browser_item_offers;
        self.settings.browser_delivery_available
            && rollout
            && offer.purchasable
            && !offer.units.is_empty()
            // Only Game can check the character and hold the player's choice.
            && !offer.is_service()
            && !self.is_outdated(offer)
            && offer.has_supported_grants()
            && self.unit_kinds_enabled(offer)
    }

    /// Selling services starts with a catalogue that holds them as services.
    fn is_outdated(&self, offer: &Offer) -> bool {
        offer.is_outdated_service()
            && self
                .settings
                .enabled_unit_kinds
                .iter()
                .any(|kind| kind == "SERVICE")
    }

    fn unit_kinds_enabled(&self, offer: &crate::catalog::Offer) -> bool {
        offer.units.iter().all(|unit| {
            self.settings.enabled_unit_kinds.contains(&unit.unit_kind)
                && match unit.unit_kind.as_str() {
                    "ITEM" | "SERVICE" => true,
                    "PREMIUM_TIME" => {
                        self.settings.premium_snapshot_available && self.premium.enabled()
                    }
                    // Cosmetic grants have no Game-facing entitlement reader yet.
                    _ => false,
                }
        })
    }

    fn enabled(&self) -> Result<(), Error> {
        if self.settings.valid() {
            Ok(())
        } else {
            Err(Error::Unavailable)
        }
    }
    /// A world sells its Prey unlocks through one contract only. Offers of both
    /// make the configuration invalid for every purchase of that world.
    async fn check_prey(
        &self,
        connection: impl sqlx::PgExecutor<'_>,
        world: &str,
    ) -> Result<(), Error> {
        if !self
            .settings
            .enabled_unit_kinds
            .iter()
            .any(|kind| kind == "SERVICE")
            || !self.settings.sells_prey_v2(world)
        {
            return Ok(());
        }
        let on_sale: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT FROM store_active_catalog a JOIN store_offers o USING(catalog_revision)
                CROSS JOIN LATERAL (
                    SELECT convert_from(o.canonical_bytes,'UTF8')::jsonb AS offer
                ) d CROSS JOIN LATERAL jsonb_array_elements(d.offer->'units') unit
                WHERE a.id=1 AND (d.offer->>'purchasable')::boolean
                  AND unit->>'unit_kind'='SERVICE'
                  AND (unit->>'grant_key'='permanent-prey-slot'
                       OR unit->>'grant_key' LIKE 'store:prey-wildcards-%'))",
        )
        .fetch_one(connection)
        .await?;
        if on_sale {
            tracing::error!("products_entitlements.store_prey_sold_twice");
            return Err(Error::Unavailable);
        }
        Ok(())
    }
    /// Whether one more undecided service fits both limits, and no portal command
    /// changes the name or sex of the character. The caller holds the issuer lock.
    async fn service_open(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        character: &str,
        grant: &str,
    ) -> Result<bool, sqlx::Error> {
        if matches!(grant, NAME_CHANGE | SEX_CHANGE) {
            // Character Authority holds this lock from its own check to commit.
            sqlx::query("SELECT pg_advisory_xact_lock_shared(22005160000)")
                .execute(&mut **tx)
                .await?;
        }
        sqlx::query_scalar(
            "SELECT (SELECT count(*) FILTER (WHERE u.account_id=$1) < $2 AND count(*) < $5
                     FROM store_operations o JOIN store_fulfilment_units u USING(entitlement_id)
                     WHERE u.unit_kind='SERVICE'
                       AND o.operation_kind='DELIVER' AND o.state IN ('PENDING','REOPENED'))
                AND NOT ($3 AND EXISTS (
                     SELECT FROM character_commands
                     WHERE state='PENDING' AND command IN ('RenameCharacter','ChangeCharacterSex')
                       AND binding_json::jsonb->>'character_id'=$4))",
        )
        .bind(account)
        .bind(MAX_OPEN_SERVICES)
        .bind(matches!(grant, NAME_CHANGE | SEX_CHANGE))
        .bind(character)
        .bind(i64::from(self.settings.max_pending_services))
        .fetch_one(&mut **tx)
        .await
    }
    fn source(&self, source: &str) -> Result<(), Error> {
        use subtle::ConstantTimeEq;
        if bool::from(
            self.settings
                .source_authority
                .as_bytes()
                .ct_eq(source.as_bytes()),
        ) {
            Ok(())
        } else {
            Err(Error::Unauthorized)
        }
    }
    fn source_head(&self, raw: &[u8], max: usize, operation: &str) -> Result<(), Error> {
        let value = canonical::decode(raw, max, 4).map_err(|_| Error::Invalid)?;
        if raw.contains(&b'\\') || canonical::encode(&value).map_err(|_| Error::Invalid)? != raw {
            return Err(Error::Invalid);
        }
        let Value::Object(members) = &value else {
            return Err(Error::Invalid);
        };
        if members.len() < 3
            || members[..3].iter().map(|(key, _)| key.as_str()).ne([
                "contract_version",
                "operation",
                "source_authority",
            ])
        {
            return Err(Error::Invalid);
        }
        if value.get("contract_version") != Some(&number(1))
            || value.get("operation") != Some(&text(operation))
        {
            return Err(Error::Invalid);
        }
        let Some(Value::String(authority)) = value.get("source_authority") else {
            return Err(Error::Invalid);
        };
        if !super::source(authority) {
            return Err(Error::Invalid);
        }
        self.source(authority)
    }
    pub(super) async fn peer_limit(&self) -> Result<(), Error> {
        self.enabled()?;
        self.limit(
            "peer",
            &hex::encode(Sha256::digest(self.settings.peer_identity.as_bytes())),
            self.settings.requests_per_minute,
        )
        .await
    }
    async fn limit(&self, scope: &str, subject: &str, limit: u32) -> Result<(), Error> {
        // The rate budget intentionally commits independently of a refused purchase.
        let row = sqlx::query("INSERT INTO store_wire_limits(scope,subject,attempts) VALUES($1,$2,1) ON CONFLICT(scope,subject) DO UPDATE SET window_start=CASE WHEN store_wire_limits.window_start<=clock_timestamp()-interval '60 seconds' THEN clock_timestamp() ELSE store_wire_limits.window_start END, attempts=CASE WHEN store_wire_limits.window_start<=clock_timestamp()-interval '60 seconds' THEN 1 ELSE LEAST(store_wire_limits.attempts+1,$3::integer+1) END, updated_at=clock_timestamp() RETURNING attempts,GREATEST(1,CEIL(EXTRACT(EPOCH FROM window_start+interval '60 seconds'-clock_timestamp())))::integer AS retry")
            .bind(scope).bind(subject).bind(limit as i32).fetch_one(&self.pool).await?;
        if row.try_get::<i32, _>("attempts")? > limit as i32 {
            return Err(Error::Limited(row.try_get::<i32, _>("retry")?.max(1) as u32));
        }
        Ok(())
    }
    async fn begin(
        &self,
    ) -> Result<Transaction<'_, Postgres>, oteryn_db::retry::TransactionError<Error>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL lock_timeout='3s'")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SET LOCAL statement_timeout='5s'")
            .execute(&mut *tx)
            .await?;
        Ok(tx)
    }
    pub async fn purchase(&self, raw: &[u8]) -> Result<Vec<u8>, Error> {
        self.purchase_legacy(raw, PurchaseChannel::Legacy).await
    }

    pub(crate) async fn purchase_browser(
        &self,
        raw: &[u8],
        access: &dyn Access,
        session: Option<&oteryn_web::session::BrowserSession>,
    ) -> Result<Vec<u8>, Error> {
        self.purchase_legacy(raw, PurchaseChannel::Browser { access, session })
            .await
    }

    async fn purchase_legacy(
        &self,
        raw: &[u8],
        channel: PurchaseChannel<'_>,
    ) -> Result<Vec<u8>, Error> {
        self.enabled()?;
        self.source_head(raw, 1024, "PurchaseStoreOfferV1")?;
        self.purchase_for(raw, PurchaseRequest::decode(raw)?, channel)
            .await
    }

    pub(super) async fn issue_native(
        &self,
        auth: impl native_intent::Authenticator,
        req: native_intent::IssueRequest,
    ) -> Result<axum::response::Response, Error> {
        self.enabled()?;
        if req.buyer.is_some() {
            return Err(Error::Invalid);
        }
        let raw = encode(&req.value, 1024)?;
        let quote = PurchaseRequest::decode_version(&raw, 2)?;
        self.source(&quote.source_authority)?;
        self.settings
            .selected_v2()
            .ok_or(Error::Unavailable)?
            .verify_quote(&quote)?;
        self.check_prey(&self.pool, &quote.world_id).await?;
        self.ensure_native_catalog().await?;
        let active: Option<String> =
            sqlx::query_scalar("SELECT catalog_revision FROM store_active_catalog WHERE id=1")
                .fetch_one(&self.pool)
                .await?;
        if active.as_deref() != Some(quote.catalog_revision.as_str()) {
            return Err(Error::Unavailable);
        }
        let amount = quote
            .unit_price
            .parse::<i64>()
            .map_err(|_| Error::Invalid)?
            .checked_mul(i64::from(quote.quantity))
            .filter(|amount| *amount > 0)
            .ok_or(Error::Invalid)?;
        let account = uuid(&quote.account_id)?;
        req.issue(
            &self.pool,
            auth,
            native_intent::Scope {
                route: native_intent::STORE_ROUTE,
                operation: uuid(&quote.purchase_request_id)?,
                account,
                recipient: account,
                amount,
            },
            super::http::PURCHASE_V2_PATH,
        )
        .await
        .map_err(|error| match error {
            oteryn_wallet::Error::Refused(Refusal::AccountDenied | Refusal::AuditDenied) => {
                Error::Unauthorized
            }
            oteryn_wallet::Error::Refused(Refusal::IdempotencyConflict) => Error::Conflict,
            error => Error::from(error),
        })
    }

    pub(super) async fn purchase_native(
        &self,
        raw: &[u8],
        publisher: &[u8],
        catalog: &str,
    ) -> Result<Vec<u8>, Error> {
        self.enabled()?;
        let value = canonical::decode(raw, 1536, 4).map_err(|_| Error::Invalid)?;
        if encode(&value, 1536)? != raw {
            return Err(Error::Invalid);
        }
        let Value::Object(mut members) = value else {
            return Err(Error::Invalid);
        };
        let Some((session_key, Value::String(session))) = members.pop() else {
            return Err(Error::Unauthorized);
        };
        let Some((intent_key, Value::String(intent))) = members.pop() else {
            return Err(Error::Unauthorized);
        };
        if session_key != "session_id" || intent_key != "intent_id" {
            return Err(Error::Unauthorized);
        }
        let quote = PurchaseRequest::decode_version(&encode(&Value::Object(members), 1024)?, 2)?;
        self.source(&quote.source_authority)?;
        let capability = self.settings.selected_v2().ok_or(Error::Unavailable)?;
        capability.verify_purchase_scope(catalog, &quote)?;
        let proof = native_intent::Proof {
            operation: uuid(&quote.purchase_request_id)?,
            account: uuid(&quote.account_id)?,
            route: native_intent::STORE_ROUTE,
            publisher,
            bytes: raw,
            intent: uuid(&intent)?,
            session: uuid(&session)?,
        };
        self.purchase_for(raw, quote, PurchaseChannel::Native(proof))
            .await
    }

    async fn purchase_for(
        &self,
        raw: &[u8],
        request: PurchaseRequest,
        channel: PurchaseChannel<'_>,
    ) -> Result<Vec<u8>, Error> {
        let account = uuid(&request.account_id)?;
        let key = uuid(&request.purchase_request_id)?;
        self.limit(
            "purchase",
            &request.account_id,
            self.settings.purchases_per_account_per_minute,
        )
        .await?;
        // A failed pin only affects new work. An exact, authorized decision can
        // replay even when its revision has retired.
        let catalog_ready = self.native_wire
            && matches!(channel, PurchaseChannel::Native(_))
            && self
                .settings
                .selected_v2()
                .is_some_and(|capability| capability.catalog_revision == request.catalog_revision)
            && self.ensure_native_catalog().await.is_ok();
        oteryn_db::retry::transaction(|| {
            self.purchase_attempt(raw, &request, account, key, &channel, catalog_ready)
        })
        .await
    }
    async fn purchase_attempt(
        &self,
        raw: &[u8],
        request: &PurchaseRequest,
        account: Uuid,
        key: Uuid,
        channel: &PurchaseChannel<'_>,
        catalog_ready: bool,
    ) -> Result<Vec<u8>, oteryn_db::retry::TransactionError<Error>> {
        let mut tx = self.begin().await?;
        self.check_prey(&mut *tx, &request.world_id).await?;
        native_intent::lock_operation_in(&mut tx, key).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,29))")
            .bind(format!("store-purchase:{key}"))
            .execute(&mut *tx)
            .await?;
        let native = match channel {
            PurchaseChannel::Native(proof) => Some(proof),
            _ => None,
        };
        let browser_session = match channel {
            PurchaseChannel::Browser { session, .. } => *session,
            _ => None,
        };
        if let Some(row) = sqlx::query(
            "SELECT account_id,request_bytes,answer_bytes,result
             FROM store_purchase_requests WHERE purchase_request_id=$1",
        )
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?
        {
            if matches!(channel, PurchaseChannel::Browser { .. })
                && row.try_get::<Uuid, _>("account_id")? != account
            {
                return Err(Error::Unauthorized.into());
            }
            if row.try_get::<Vec<u8>, _>("request_bytes")? != raw {
                tracing::warn!("products_entitlements.store_purchase_request_conflict");
                return Err(Error::Conflict.into());
            }
            if let Some(proof) = native
                && !can_read_decision(
                    &mut tx,
                    proof,
                    row.try_get::<String, _>("result")? == "ACCEPTED",
                )
                .await?
            {
                return Err(Error::Unauthorized.into());
            }
            let answer = row.try_get("answer_bytes")?;
            tx.commit().await?;
            return Ok(answer);
        }
        // A committed decision needs no live roster.
        if matches!(channel, PurchaseChannel::Browser { .. })
            && !self.settings.browser_delivery_available
        {
            return Err(Error::Unavailable.into());
        }
        // The wire switch and active capability control first effects. A
        // committed decision above still requires its exact authenticated proof.
        if native.is_some() {
            if !self.native_wire || !catalog_ready {
                return Err(Error::Unavailable.into());
            }
            self.settings
                .selected_v2()
                .ok_or(Error::Unavailable)?
                .verify_quote(request)
                .map_err(|_| Error::Unavailable)?;
        }
        // Settlement uses the intent ID as its global wallet operation key.
        let reserved: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM payment_intents WHERE id = $1)")
                .bind(key)
                .fetch_one(&mut *tx)
                .await?;
        if reserved {
            return Err(Error::Conflict.into());
        }
        let referrals: bool =
            sqlx::query_scalar("SELECT to_regclass('referral_campaign_settings') IS NOT NULL")
                .fetch_one(&mut *tx)
                .await?;
        if referrals {
            sqlx::query("SELECT referral_campaign_prepare(ARRAY[$1::uuid] || ARRAY(SELECT inviter_id FROM referral_campaign_invitations WHERE invitee_id=$1),$1)")
                .bind(account).execute(&mut *tx).await?;
        }
        let restricted = self.accounts.state(&mut tx, account).await? != AccountState::Active;
        // Only a fresh browser decision reaches the ownership check. It takes the
        // roster fence after the identity locks, in the same order as closure.
        if let PurchaseChannel::Browser { access, .. } = channel
            && !access
                .target(
                    &mut tx,
                    account,
                    uuid(&request.character_id)?,
                    uuid(&request.world_id)?,
                )
                .await
                .map_err(|_| Error::Unavailable)?
        {
            return Err(Error::Unauthorized.into());
        }
        if let Some(proof) = native
            && !proof.check(&mut tx, false).await.map_err(Error::from)?
        {
            return Err(Error::Unauthorized.into());
        }
        if native.is_none()
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM wallet_coin_wire_intents WHERE operation_id=$1)",
            )
            .bind(key)
            .fetch_one(&mut *tx)
            .await?
        {
            return Err(Error::Conflict.into());
        }
        // Serialize the review decision and capacity reservation with delivery receipts.
        sqlx::query("SELECT pg_advisory_xact_lock(29,1)")
            .execute(&mut *tx)
            .await?;
        // Fulfilment rejections need unit review. A committed DELIVER is
        // ordinary evidence for a rejected CLAIM. Require a current rejection
        // and continue to fence unknown review causes and reversal evidence.
        // A refund request for a service decides nothing by itself.
        let review: bool = sqlx::query_scalar(
            "SELECT EXISTS (
            SELECT 1 FROM store_fulfilment_units u WHERE u.account_id=$1 AND
            (u.state='REVERSAL_PARTIAL' OR (u.state='MANUAL_REVIEW' AND COALESCE((
                SELECT bool_or(r.operation_kind NOT IN ('DELIVER','CLAIM') OR r.outcome <> 'REJECTED')
                    FILTER (WHERE (r.operation_kind,r.outcome) <> ('DELIVER','COMMITTED')
                        AND NOT (u.unit_kind='SERVICE' AND r.operation_kind='REVOKE_UNCLAIMED'))
                FROM store_operations o JOIN store_receipts r USING(operation_id)
                WHERE o.entitlement_id=u.entitlement_id AND r.superseded_by_restore_event_id IS NULL
            ),true))))",
        )
        .bind(account)
        .fetch_one(&mut *tx)
        .await?;
        if restricted || review {
            return finish(
                tx,
                browser_session,
                request,
                raw,
                "ACCOUNT_RESTRICTED",
                vec![],
            )
            .await;
        }
        // Lock the same singleton as activation, for the complete purchase decision.
        let active: Option<String> = sqlx::query_scalar(
            "SELECT catalog_revision FROM store_active_catalog WHERE id=1 FOR SHARE",
        )
        .fetch_one(&mut *tx)
        .await?;

        // Activation can have replaced the catalogue that was checked first.
        self.check_prey(&mut *tx, &request.world_id).await?;
        let Some(active) = active.filter(|revision| revision == &request.catalog_revision) else {
            return finish(tx, browser_session, request, raw, "STALE_QUOTE", vec![]).await;
        };
        let bytes: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT canonical_bytes FROM store_offers WHERE catalog_revision=$1 AND offer_key=$2",
        )
        .bind(&active)
        .bind(&request.offer_key)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(bytes) = bytes else {
            return finish(
                tx,
                browser_session,
                request,
                raw,
                "OFFER_UNAVAILABLE",
                vec![],
            )
            .await;
        };
        let offer: Offer = serde_json::from_slice(&bytes).map_err(|_| Error::Unavailable)?;
        if !offer.purchasable
            || offer.units.is_empty()
            || !offer.has_supported_grants()
            || self.is_outdated(&offer)
        {
            return finish(
                tx,
                browser_session,
                request,
                raw,
                "OFFER_UNAVAILABLE",
                vec![],
            )
            .await;
        }
        // Services have no route yet that proves matured coins or a coin authorization to Game.
        let unproven = matches!(channel, PurchaseChannel::Legacy) && op_auth::enabled();
        let unfunded = offer.is_service() && (self.coin_maturity || unproven);
        // Require usable fulfilment for every unit and browser eligibility for browser orders.
        let eligible = match channel {
            PurchaseChannel::Browser { .. } => self.allows_browser_offer(&offer),
            _ => self.unit_kinds_enabled(&offer),
        };
        if !eligible || unfunded {
            return finish(
                tx,
                browser_session,
                request,
                raw,
                "PURCHASE_DISABLED",
                vec![],
            )
            .await;
        }
        if offer.currency != request.currency || offer.unit_price != request.unit_price {
            return finish(tx, browser_session, request, raw, "STALE_QUOTE", vec![]).await;
        }
        let price = offer
            .unit_price
            .parse::<i64>()
            .map_err(|_| Error::Unavailable)?;
        let total = price.checked_mul(i64::from(request.quantity));
        if request.currency != "COINS"
            || request.quantity > offer.max_quantity
            || total.is_none_or(|v| v <= 0)
            || offer.units.len() > 8
        {
            return finish(
                tx,
                browser_session,
                request,
                raw,
                "OFFER_UNAVAILABLE",
                vec![],
            )
            .await;
        }
        let total = total.ok_or(Error::Unavailable)?;
        let allows_pending = offer.allows_pending_coins();
        let service = offer.is_service();
        // When maturity is active, v1 Game checkout can still buy qualified
        // own-use value. Other fresh Game effects require the scoped v2 route.
        if self.coin_maturity && matches!(channel, PurchaseChannel::Legacy) && !allows_pending {
            return Err(Error::Unavailable.into());
        }
        let checkout =
            if native.is_none() && (self.native_wire || op_auth::enabled()) && !allows_pending {
                let session = browser_session
                    .filter(|_| op_auth::enabled())
                    .ok_or(Error::Unavailable)?;
                let session = session.identity_hash().await.ok_or(Error::Unavailable)?;
                Some((session, hex::encode(Sha256::digest(raw))))
            } else {
                None
            };
        let mut units = offer.units;
        units.sort_by(|a, b| {
            a.product_id
                .cmp(&b.product_id)
                .then_with(|| a.product_version.len().cmp(&b.product_version.len()))
                .then_with(|| a.product_version.cmp(&b.product_version))
        });
        for unit in &mut units {
            let quantity = u32::from(unit.quantity) * u32::from(request.quantity);
            if quantity > 65535 {
                return finish(
                    tx,
                    browser_session,
                    request,
                    raw,
                    "OFFER_UNAVAILABLE",
                    vec![],
                )
                .await;
            }
            unit.quantity = quantity as u16;
        }
        if service {
            for unit in &units {
                if !self
                    .service_open(&mut tx, account, &request.character_id, &unit.grant_key)
                    .await?
                {
                    return finish(
                        tx,
                        browser_session,
                        request,
                        raw,
                        "OFFER_UNAVAILABLE",
                        vec![],
                    )
                    .await;
                }
            }
        } else {
            let pending: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM store_operations o
                 WHERE operation_kind='DELIVER' AND state IN ('PENDING','REOPENED')
                   AND NOT EXISTS (SELECT FROM store_fulfilment_units u
                       WHERE u.entitlement_id=o.entitlement_id AND u.unit_kind='SERVICE')",
            )
            .fetch_one(&mut *tx)
            .await?;
            if pending + units.len() as i64 > i64::from(self.settings.max_pending_operations) {
                return Err(Error::Unavailable.into());
            }
        }
        if matches!(channel, PurchaseChannel::Browser { .. })
            && let Some(authority) = &self.browser_roster_authority
        {
            let character = uuid(&request.character_id)?;
            // Character Authority takes this lock exclusively at command
            // issuance and when it publishes a receipt changing ownership.
            sqlx::query("SELECT pg_advisory_xact_lock_shared(22005160000)")
                .execute(&mut *tx)
                .await?;
            // LCFA publishers lock the singleton through snapshot replacement.
            sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR SHARE")
                .fetch_one(&mut *tx)
                .await?;
            if !crate::web::backend::roster_target(
                &mut *tx,
                authority,
                account,
                Some(character),
                Some(uuid(&request.world_id)?),
            )
            .await?
                || !transfer_cut_allows(&mut tx, account, character).await?
            {
                return finish(
                    tx,
                    browser_session,
                    request,
                    raw,
                    "ACCOUNT_RESTRICTED",
                    vec![],
                )
                .await;
            }
        }
        // A savepoint removes a first wallet row and idempotency claim on refusal.
        sqlx::query("SAVEPOINT purchase_debit")
            .execute(&mut *tx)
            .await?;
        let reason = format!("store-purchase:{key}");
        let wallet = if allows_pending {
            &self.own_use_wallet
        } else {
            &self.wallet
        };
        let maturity_accounting = if self.coin_maturity || allows_pending {
            Ok(self.coin_maturity)
        } else {
            wallet.retained_maturity_in(&mut tx, account).await
        };
        let report_funding = matches!(maturity_accounting, Ok(true));
        let preflight = match maturity_accounting {
            Ok(true) if !allows_pending => {
                wallet
                    .check_store_purchase_in(&mut tx, account, total)
                    .await
            }
            Ok(_) => Ok(()),
            Err(error) => Err(error),
        };
        let debit = match preflight {
            Ok(()) => {
                if let Some(proof) = native
                    && !proof.consume(&mut tx).await.map_err(Error::from)?
                {
                    return Err(Error::Unauthorized.into());
                }
                if let Some((session, context)) = &checkout {
                    op_auth::bind_store_grant_in(&mut tx, context, session).await?;
                }
                wallet
                    .adjust_in(&mut tx, key, account, -total, account, &reason)
                    .await
            }
            Err(error) => Err(error),
        };
        match debit {
            Ok(receipt) if !receipt.replayed => (),
            Ok(_) => {
                tracing::warn!("products_entitlements.store_wallet_idempotency_conflict");
                return Err(Error::Unavailable.into());
            }
            Err(oteryn_wallet::Error::Refused(
                reason @ (Refusal::InsufficientFunds
                | Refusal::DebtOutstanding
                | Refusal::CoinsPendingMaturity { .. }
                | Refusal::SensitiveHold { .. }
                | Refusal::OutgoingFrozen
                | Refusal::PurchaseEvidenceRequired),
            )) => {
                // The browser can retry a funding refusal after maturity or an
                // account hold or pending provider loss is resolved.
                if matches!(channel, PurchaseChannel::Browser { .. })
                    && (reason == Refusal::PurchaseEvidenceRequired
                        || (report_funding && reason != Refusal::DebtOutstanding))
                {
                    return Err(Error::Funding(reason).into());
                }
                let (result, details) =
                    match (native.is_some(), reason) {
                        (
                            true,
                            Refusal::CoinsPendingMaturity {
                                transferable,
                                eligible_at,
                            },
                        ) => (
                            "coins_pending_maturity",
                            funding_details(transferable, eligible_at)?,
                        ),
                        (true, Refusal::SensitiveHold { until }) => {
                            let balance = wallet
                                .read_balance_in(&mut tx, account)
                                .await
                                .map_err(Error::from)?;
                            // The Wallet preflight holds the account lock. Subtract the
                            // pending lots in the same transaction before rolling it back.
                            let pending: i64 = sqlx::query_scalar(
                            "SELECT COALESCE(sum(remaining),0)::bigint FROM wallet_purchase_lots
                             WHERE account_id=$1 AND matures_at>clock_timestamp()",
                        ).bind(account).fetch_one(&mut *tx).await?;
                            let transferable = balance
                                .available
                                .checked_sub(pending)
                                .filter(|amount| *amount >= 0)
                                .ok_or(Error::Unavailable)?;
                            (
                                "outgoing_recovery_hold",
                                funding_details(transferable, until)?,
                            )
                        }
                        (_, Refusal::InsufficientFunds | Refusal::CoinsPendingMaturity { .. }) => {
                            ("INSUFFICIENT_BALANCE", vec![])
                        }
                        _ => ("ACCOUNT_RESTRICTED", vec![]),
                    };
                sqlx::query("ROLLBACK TO SAVEPOINT purchase_debit")
                    .execute(&mut *tx)
                    .await?;
                return finish(tx, browser_session, request, raw, result, details).await;
            }
            Err(oteryn_wallet::Error::Storage(error)) => return Err(error.into()),
            Err(error) => {
                if matches!(
                    error,
                    oteryn_wallet::Error::Refused(Refusal::IdempotencyConflict)
                ) {
                    tracing::warn!("products_entitlements.store_wallet_idempotency_conflict");
                }
                return Err(Error::Unavailable.into());
            }
        }
        if let Some((session, context)) = &checkout
            && oteryn_wallet::purchase_maturity_receipt_in(&mut tx, key, account)
                .await
                .map_err(Error::from)?
                .is_none()
        {
            // A debit outside maturity accounting has no receipt and has not
            // consumed its checkout proof. Consume it under the same locks.
            let binding = Binding {
                operation: key,
                effect: Effect::StoreGrant,
                sender: account,
                recipient: account,
                amount: total,
                context,
            };
            match op_auth::consume_in(&mut tx, &binding, session).await {
                Ok(()) => {}
                Err(oteryn_wallet::Error::Storage(error)) => return Err(error.into()),
                Err(error) => return Err(Error::from(error).into()),
            }
        }
        let after = self
            .wallet
            .read_balance_in(&mut tx, account)
            .await
            .map_err(|error| match error {
                oteryn_wallet::Error::Storage(error) => {
                    oteryn_db::retry::TransactionError::Database(error)
                }
                error => Error::from(error).into(),
            })?;
        let order = Uuid::now_v7();
        let line = Uuid::now_v7();
        let answer_units: Vec<_> = units
            .iter()
            .map(|unit| (unit, Uuid::now_v7(), Uuid::now_v7()))
            .collect();
        let extra = vec![
            ("order_id", text(order)),
            ("currency", text("COINS")),
            ("total_price", text(total)),
            ("available_after", text(after.available)),
            (
                "units",
                Value::Array(
                    answer_units
                        .iter()
                        .map(|(unit, entitlement, operation)| {
                            object([
                                ("unit_kind", text(&unit.unit_kind)),
                                ("entitlement_id", text(entitlement)),
                                ("delivery_operation_id", text(operation)),
                            ])
                        })
                        .collect(),
                ),
            ),
        ];
        let answer = answer(request, raw, "ACCEPTED", extra)?;
        save_answer(&mut tx, request, raw, "ACCEPTED", &answer).await?;
        sqlx::query("INSERT INTO store_orders(order_id,purchase_request_id,account_id,character_id,world_id,wallet_operation_id,wallet_idempotency_key,currency,total_price) VALUES($1,$2,$3,$4,$5,$2,$6,'COINS',$7)")
            .bind(order).bind(key).bind(account).bind(uuid(&request.character_id)?).bind(uuid(&request.world_id)?).bind(reason).bind(total).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO store_order_lines(line_id,order_id,catalog_revision,offer_key,quantity,unit_price) VALUES($1,$2,$3,$4,$5,$6)")
            .bind(line).bind(order).bind(&active).bind(&request.offer_key).bind(i32::from(request.quantity)).bind(price).execute(&mut *tx).await?;
        let issued = now()?;
        for (index, (unit, entitlement, operation)) in answer_units.iter().enumerate() {
            sqlx::query("INSERT INTO store_fulfilment_units(entitlement_id,line_id,unit_index,account_id,product_id,product_version,unit_kind,grant_key,grant_revision,quantity) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
                .bind(entitlement).bind(line).bind(index as i32).bind(account).bind(&unit.product_id).bind(&unit.product_version).bind(&unit.unit_kind).bind(&unit.grant_key).bind(&unit.grant_revision).bind(i32::from(unit.quantity)).execute(&mut *tx).await?;
            let sequence: i64 = sqlx::query_scalar(
                "SELECT nextval(pg_get_serial_sequence('store_operations','source_revision'))",
            )
            .fetch_one(&mut *tx)
            .await?;
            let mut members = vec![
                (
                    "contract_version",
                    number(u64::from(request.contract_version)),
                ),
                ("operation_kind", text("DELIVER")),
                ("issuer_authority", text("OTERYN_PLATFORM_STORE_AUTHORITY")),
                ("source_revision", text(sequence)),
                ("operation_id", text(operation)),
                ("order_id", text(order)),
            ];
            // Game finds its purchase and the character from the intent alone.
            if service {
                members.push(("purchase_request_id", text(key)));
            }
            members.extend([
                ("entitlement_id", text(entitlement)),
                ("account_id", text(account)),
            ]);
            if service {
                members.extend([
                    ("character_id", text(&request.character_id)),
                    ("world_id", text(&request.world_id)),
                ]);
            }
            members.extend([
                ("product_id", text(&unit.product_id)),
                ("product_version", text(&unit.product_version)),
                ("unit_kind", text(&unit.unit_kind)),
                ("catalog_revision", text(&active)),
                ("offer_key", text(&request.offer_key)),
                ("grant_key", text(&unit.grant_key)),
                ("grant_revision", text(&unit.grant_revision)),
                ("quantity", number(u64::from(unit.quantity))),
                ("issued_at_source", text(issued)),
                ("audience", text("OTERYN_GAME_STORE")),
            ]);
            let intent = encode(&object(members), 4096)?;
            sqlx::query("INSERT INTO store_operations(source_revision,operation_id,issuer_authority,operation_kind,entitlement_id,intent_bytes,binding_digest,wire_version) VALUES($1,$2,'OTERYN_PLATFORM_STORE_AUTHORITY','DELIVER',$3,$4,$5,$6)")
                .bind(sequence).bind(operation).bind(entitlement).bind(&intent).bind(hex::encode(Sha256::digest(&intent))).bind(i16::from(request.contract_version)).execute(&mut *tx).await?;
        }
        for (unit, entitlement, _) in &answer_units {
            // Hold room for a full refund. It also keeps the account open.
            if service
                && !oteryn_wallet::reserve_store_service_in(&mut tx, *entitlement, account, total)
                    .await
                    .map_err(Error::from)?
            {
                sqlx::query("ROLLBACK TO SAVEPOINT purchase_debit")
                    .execute(&mut *tx)
                    .await?;
                return finish(
                    tx,
                    browser_session,
                    request,
                    raw,
                    "OFFER_UNAVAILABLE",
                    vec![],
                )
                .await;
            }
            if unit.unit_kind == "PREMIUM_TIME" {
                match self
                    .premium
                    .grant_store_purchase_in(&mut tx, account, *entitlement, unit.quantity)
                    .await
                {
                    Ok(_) => (),
                    Err(crate::premium::Error::Invalid | crate::premium::Error::Horizon) => {
                        sqlx::query("ROLLBACK TO SAVEPOINT purchase_debit")
                            .execute(&mut *tx)
                            .await?;
                        return finish(
                            tx,
                            browser_session,
                            request,
                            raw,
                            "OFFER_UNAVAILABLE",
                            vec![],
                        )
                        .await;
                    }
                    Err(_) => return Err(Error::Unavailable.into()),
                }
            }
        }
        // A service can still be refunded, so it does not count as a paid purchase.
        if referrals && !service {
            let days: i32 = units
                .iter()
                .filter(|unit| unit.unit_kind == "PREMIUM_TIME")
                .map(|unit| i32::from(unit.quantity))
                .sum();
            sqlx::query("SELECT referral_campaign_purchase($1,$2,clock_timestamp())")
                .bind(account)
                .bind(days)
                .execute(&mut *tx)
                .await?;
        }
        commit_purchase(tx, browser_session).await?;
        Ok(answer)
    }
    pub async fn read(&self, raw: &[u8], history: bool) -> Result<Vec<u8>, Error> {
        self.enabled()?;
        self.source_head(
            raw,
            512,
            if history {
                "ReadStoreHistoryPageV1"
            } else {
                "ReadStoreBalanceV1"
            },
        )?;
        let request = ReadRequest::decode(raw, history)?;
        self.limit(
            "read",
            &request.account_id,
            self.settings.reads_per_account_per_minute,
        )
        .await?;
        let account = uuid(&request.account_id)?;
        let mut tx = self.begin().await?;
        match self.accounts.state(&mut tx, account).await? {
            AccountState::Missing => return Err(Error::UnknownAccount),
            AccountState::Unknown => return Err(Error::Unavailable),
            AccountState::Active | AccountState::Restricted => (),
        }
        let mut members = vec![
            ("contract_version", number(1)),
            ("result", text("OK")),
            ("account_id", text(account)),
        ];
        if history {
            let limit = request.max_entries.ok_or(Error::Invalid)?;
            let page = NumericHistoryPage {
                before: decimal(
                    request.before_entry_id.as_deref().ok_or(Error::Invalid)?,
                    true,
                )
                .ok_or(Error::Invalid)?,
                limit,
            };
            let entries = self
                .wallet
                .numeric_history_in(&mut tx, account, page)
                .await?;
            let more = entries.len() > usize::from(limit);
            let mut values = Vec::new();
            let mut cursor = 0;
            for entry in entries.into_iter().take(usize::from(limit)) {
                cursor = entry.sequence;
                let kind = match entry.kind.as_str() {
                    "store_purchase" => "STORE_PURCHASE",
                    "store_reversal" => "STORE_REVERSAL",
                    "top_up" => "COIN_PACKAGE_CREDIT",
                    "adjustment" if entry.available_delta < 0 => {
                        let reversed: bool = sqlx::query_scalar(
                            "SELECT EXISTS (
                                SELECT FROM coin_purchase_reversals
                                WHERE id=$1 AND payer_account_id=$2 AND debited > 0
                                UNION ALL
                                SELECT FROM browser_topup_reversals
                                WHERE id=$1 AND payer=$2 AND debited > 0
                                UNION ALL
                                SELECT FROM coin_capture_reversals
                                WHERE id=$1 AND payer=$2 AND debited > 0
                                UNION ALL
                                SELECT FROM bazaar_chargeback_allocations
                                WHERE debit_operation_id=$1 AND seller=$2 AND debited > 0
                                UNION ALL
                                SELECT FROM bazaar_capture_reversal_allocations
                                WHERE debit_operation_id=$1 AND seller=$2 AND debited > 0
                                UNION ALL
                                SELECT FROM wallet_operations w
                                JOIN wallet_lot_allocations a ON a.operation_id=w.id
                                    AND a.purchase_id=w.reference_id AND a.coins=-w.amount
                                JOIN coin_purchase_orders o ON o.id=a.purchase_id AND o.payer_account_id=w.account_id
                                JOIN audit_log l ON l.request_id=w.id AND l.target=o.id::text
                                WHERE w.id=$1 AND w.account_id=$2 AND w.amount<0
                                    AND w.reason='coin-purchase-refund'
                                    AND l.action='coin_purchase.refund_dispatched'
                            )",
                        )
                        .bind(entry.operation_id)
                        .bind(account)
                        .fetch_one(&mut *tx)
                        .await?;
                        // Paid Bazaar featuring is a player spend, not a staff
                        // adjustment.
                        let promotion: bool = sqlx::query_scalar(
                            "SELECT EXISTS (
                                SELECT FROM wallet_operations w
                                JOIN bazaar_promotions p ON p.id=w.id AND p.owner=w.account_id
                                WHERE w.id=$1 AND w.account_id=$2 AND w.amount=$3
                                  AND w.reason='bazaar-promotion' AND w.reference_id=w.id
                                  AND w.amount=-p.amount
                             )",
                        )
                        .bind(entry.operation_id)
                        .bind(account)
                        .bind(entry.available_delta)
                        .fetch_one(&mut *tx)
                        .await?;
                        if reversed {
                            "COIN_PACKAGE_REVERSAL"
                        } else if promotion {
                            "OTHER"
                        } else {
                            "OPERATOR_ADJUSTMENT"
                        }
                    }
                    "adjustment" => "OPERATOR_ADJUSTMENT",
                    "reserve" | "release" | "capture" => {
                        let bazaar: bool = sqlx::query_scalar(
                            "SELECT COALESCE(reason='Bazaar authority v1'
                                 OR (kind='release' AND reason='bazaar-funding-reversal'),false)
                             FROM wallet_operations WHERE id=$1",
                        )
                        .bind(entry.operation_id)
                        .fetch_one(&mut *tx)
                        .await?;
                        match (bazaar, entry.kind.as_str()) {
                            (true, "reserve") => "AUCTION_RESERVE",
                            (true, "release") => "AUCTION_RELEASE",
                            (true, "capture") => "AUCTION_SETTLE",
                            _ => "OTHER",
                        }
                    }
                    _ => "OTHER",
                };
                let order = match entry.kind.as_str() {
                    "store_purchase" => Some(sqlx::query("SELECT o.order_id,l.offer_key,l.quantity FROM store_orders o JOIN store_order_lines l USING(order_id) WHERE o.wallet_operation_id=$1 AND o.account_id=$2")
                        .bind(entry.operation_id).bind(account).fetch_optional(&mut *tx).await?.ok_or(Error::Unavailable)?),
                    // The refund of a service has the entitlement as its key.
                    "store_reversal" => Some(sqlx::query("SELECT o.order_id,l.offer_key,l.quantity FROM store_fulfilment_units u JOIN store_order_lines l USING(line_id) JOIN store_orders o USING(order_id) WHERE u.entitlement_id=$1 AND o.account_id=$2")
                        .bind(entry.operation_id).bind(account).fetch_optional(&mut *tx).await?.ok_or(Error::Unavailable)?),
                    _ => None,
                };
                let (order_id, offer_key, quantity) = match order {
                    Some(row) => (
                        text(row.try_get::<Uuid, _>("order_id")?),
                        text(row.try_get::<String, _>("offer_key")?),
                        number(row.try_get::<i32, _>("quantity")? as u64),
                    ),
                    None => (Value::Null, Value::Null, Value::Null),
                };
                values.push(object([
                    ("entry_id", text(entry.sequence)),
                    ("kind", text(kind)),
                    ("currency", text("COINS")),
                    ("available_delta", text(entry.available_delta)),
                    ("reserved_delta", text(entry.reserved_delta)),
                    ("order_id", order_id),
                    ("offer_key", offer_key),
                    ("quantity", quantity),
                    ("created_at", text(entry.created_at.unix_timestamp())),
                ]));
            }
            members.push(("entries", Value::Array(values)));
            members.push(("next_before_entry_id", text(if more { cursor } else { 0 })));
        } else {
            let balance = self.wallet.read_balance_in(&mut tx, account).await?;
            members.push((
                "balances",
                Value::Array(vec![object([
                    ("currency", text("COINS")),
                    ("available", text(balance.available)),
                    ("reserved", text(balance.reserved)),
                ])]),
            ));
            members.push(("read_at", text(now()?)));
        }
        let bytes = encode(&object(members), if history { 12288 } else { 512 })?;
        tx.commit().await?;
        Ok(bytes)
    }
}
// The roster can still describe the previous owner after a transfer receipt
// commits. Require the current recipient's snapshot to cover that receipt.
async fn transfer_cut_allows(
    tx: &mut PgConnection,
    account: Uuid,
    character: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "WITH transfers AS MATERIALIZED (
             SELECT state,receipt_json::jsonb AS receipt
             FROM character_commands WHERE command='TransferCharacterOwnership'
               AND binding_json::jsonb->>'character_id'=$2
         ), latest AS (
             SELECT receipt FROM transfers WHERE receipt->>'outcome'='COMMITTED'
             ORDER BY (receipt->>'character_revision')::numeric DESC LIMIT 1
         )
         SELECT NOT EXISTS (SELECT FROM transfers WHERE state='PENDING')
           AND NOT EXISTS (
               SELECT FROM latest l WHERE NOT EXISTS (
                   SELECT FROM account_character_snapshots s WHERE s.account_id=$1
                     AND l.receipt->>'to_account_id'=$1::uuid::text
                     AND (s.projection_epoch::numeric,s.projection_revision::numeric)
                         >= ((l.receipt->>'projection_epoch')::numeric,
                             (l.receipt->>'to_projection_revision')::numeric)
               )
           )",
    )
    .bind(account)
    .bind(character.to_string())
    .fetch_one(tx)
    .await
}

// A stored decision is terminal. Authorize its read using the original proof
// binding and the current OAuth family, independently of the first-effect clock.
async fn can_read_decision(
    tx: &mut Transaction<'_, Postgres>,
    proof: &native_intent::Proof<'_>,
    accepted: bool,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query_scalar(
        "SELECT true FROM wallet_coin_wire_intents i
         JOIN accounts a ON a.id=i.account_id
         JOIN oauth_token_families f ON f.id=i.session_id AND f.account_id=a.id
         WHERE i.operation_id=$1 AND i.account_id=$2 AND i.route=$3 AND i.publisher=$4
           AND i.request_digest=sha256($5) AND i.intent_id=$6 AND i.session_id=$7
           AND (i.native_factor IS NULL OR i.confirmed_at IS NOT NULL)
           AND (i.consumed_at IS NOT NULL)=$8
           AND f.scope='game:account-services' AND f.revoked_at IS NULL
           AND f.expires_at>clock_timestamp()
           AND f.native_generation=a.native_security_generation
           AND f.game_generation=a.game_auth_generation
         FOR SHARE OF a, f",
    )
    .bind(proof.operation)
    .bind(proof.account)
    .bind(proof.route)
    .bind(proof.publisher)
    .bind(proof.bytes)
    .bind(proof.intent)
    .bind(proof.session)
    .bind(accepted)
    .fetch_optional(&mut **tx)
    .await?
    .unwrap_or(false))
}

fn funding_details(
    transferable: i64,
    eligible_at: OffsetDateTime,
) -> Result<Vec<(&'static str, Value)>, Error> {
    let eligible_at = eligible_at
        .to_offset(time::UtcOffset::UTC)
        .format(time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:9]Z"
        ))
        .map_err(|_| Error::Unavailable)?;
    Ok(vec![
        ("transferable", text(transferable)),
        ("eligible_at", text(eligible_at)),
    ])
}

fn now() -> Result<i64, Error> {
    let seconds = OffsetDateTime::now_utc().unix_timestamp();
    if seconds <= 0 {
        Err(Error::Unavailable)
    } else {
        Ok(seconds)
    }
}
fn answer(
    request: &PurchaseRequest,
    raw: &[u8],
    result: &str,
    extra: Vec<(&'static str, Value)>,
) -> Result<Vec<u8>, Error> {
    let mut members = vec![
        (
            "contract_version",
            number(u64::from(request.contract_version)),
        ),
        ("purchase_request_id", text(&request.purchase_request_id)),
        ("request_digest", text(hex::encode(Sha256::digest(raw)))),
        ("result", text(result)),
    ];
    members.extend(extra);
    members.push(("decided_at", text(now()?)));
    encode(&object(members), 2048)
}
async fn save_answer(
    tx: &mut Transaction<'_, Postgres>,
    request: &PurchaseRequest,
    raw: &[u8],
    result: &str,
    bytes: &[u8],
) -> Result<(), oteryn_db::retry::TransactionError<Error>> {
    sqlx::query("INSERT INTO store_purchase_requests(purchase_request_id,account_id,request_bytes,request_digest,result,answer_bytes) VALUES($1,$2,$3,$4,$5,$6)")
        .bind(uuid(&request.purchase_request_id)?).bind(uuid(&request.account_id)?).bind(raw).bind(hex::encode(Sha256::digest(raw))).bind(result).bind(bytes).execute(&mut **tx).await?;
    Ok(())
}
async fn finish(
    mut tx: Transaction<'_, Postgres>,
    session: Option<&oteryn_web::session::BrowserSession>,
    request: &PurchaseRequest,
    raw: &[u8],
    result: &str,
    extra: Vec<(&'static str, Value)>,
) -> Result<Vec<u8>, oteryn_db::retry::TransactionError<Error>> {
    let bytes = answer(request, raw, result, extra)?;
    save_answer(&mut tx, request, raw, result, &bytes).await?;
    commit_purchase(tx, session).await?;
    Ok(bytes)
}

async fn commit_purchase(
    mut tx: Transaction<'_, Postgres>,
    session: Option<&oteryn_web::session::BrowserSession>,
) -> Result<(), oteryn_db::retry::TransactionError<Error>> {
    if let Some(session) = session
        && !session.live_in(&mut tx).await?
    {
        tx.rollback().await?;
        return Err(Error::Unauthorized.into());
    }
    tx.commit().await?;
    Ok(())
}
