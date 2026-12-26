//! Production composition. One feature flag, real private Game-initiated exchange,
//! browser sessions and a bounded worker; no test producer is linked here.
mod browser;
pub(crate) use browser::session_hash as browser_session_hash;
pub(crate) use browser::translated as browser_text;
pub(crate) mod characters;
mod config;

/// True only where the Bazaar runtime itself may run (flag on in testing or preprod).
pub fn enabled_from_env() -> bool {
    config::qualification_enabled(
        std::env::var(ENABLED).ok().as_deref(),
        std::env::var("OTERYN_ENV").ok().as_deref(),
    )
}
mod funding;
mod policy;
pub(super) use funding::funding_reversal_resolved;
pub use policy::CatalogueItem;
pub(crate) mod gold;
mod gold_worker;
mod invalidation;
mod tls;
mod transport;
pub(crate) mod worker;
use super::authority_wire::{decode, number, same};
use super::game_wire::{decimal, digest, id, text};
use super::{
    Authority, CoinReservations, Command, Error, Outbox, PlatformAccounts, PreparedIntent, Settings,
};
use crate::{Accounts, Bazaar, Currency, Flags, Form, Kind, Listing, NewListing, Reservations};
pub(crate) use config::ENABLED;
pub use config::{Config, Fence};
use oteryn_internal_api::canonical::{self, Value};
use oteryn_web::session::BrowserSession;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, Row};
use std::sync::Arc;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct Runtime {
    pub pool: PgPool,
    pub config: Arc<Config>,
}
impl Runtime {
    pub async fn configured(pool: PgPool) -> Result<Option<Self>, Error> {
        let Some(config) = Config::from_env()? else {
            return Ok(None);
        };
        config.current()?;
        let mut tx = pool.begin().await?;
        crate::locking::listing_gate(&mut tx).await?;
        Outbox::reopen(
            &mut tx,
            config.fence.projection_epoch,
            config.fence.recovery_generation,
        )
        .await?;
        for (kid, key) in &config.authority.config.snapshot_keys {
            let old=sqlx::query("SELECT public_key,revoked FROM bazaar_authority_snapshot_keys WHERE kid=$1 FOR UPDATE").bind(kid).fetch_optional(&mut *tx).await?;
            if let Some(old) = old {
                if old.try_get::<bool, _>("revoked")?
                    || old.try_get::<Vec<u8>, _>("public_key")? != key.as_bytes()
                {
                    return Err(Error::Denied);
                }
            } else {
                sqlx::query(
                    "INSERT INTO bazaar_authority_snapshot_keys(kid,public_key) VALUES($1,$2)",
                )
                .bind(kid)
                .bind(key.as_bytes().as_slice())
                .execute(&mut *tx)
                .await?;
            }
        }
        let kids = config
            .authority
            .config
            .snapshot_keys
            .iter()
            .map(|(kid, _)| kid.clone())
            .collect::<Vec<_>>();
        sqlx::query(
            "UPDATE bazaar_authority_snapshot_keys SET revoked=true WHERE NOT (kid=ANY($1))",
        )
        .bind(kids)
        .execute(&mut *tx)
        .await?;
        if let Some(escrow) = config.escrow_account {
            let active:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND status='active' AND email_verified_at IS NOT NULL)").bind(escrow).fetch_one(&mut *tx).await?;
            if !active {
                return Err(Error::Unavailable);
            }
        }
        tx.commit().await?;
        Ok(Some(Self {
            pool,
            config: Arc::new(config),
        }))
    }
    pub fn authority(&self) -> &Authority {
        &self.config.authority
    }
    fn accounts(&self, session_hash: Option<[u8; 32]>) -> PlatformAccounts {
        PlatformAccounts {
            enabled: true,
            session_hash,
        }
    }
    fn core(
        &self,
        hash: Option<[u8; 32]>,
    ) -> Bazaar<PlatformAccounts, CoinReservations, Authority> {
        Bazaar::new(
            self.pool.clone(),
            self.accounts(hash),
            CoinReservations {
                authority: self.authority().clone(),
            },
            self.authority().clone(),
            Flags {
                enabled: true,
                gold_enabled: true,
            },
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn issue(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        listing: &Listing,
        actor: Uuid,
        hash: Option<[u8; 32]>,
        command: Command,
        step: Uuid,
        extra: Vec<(&str, Value)>,
    ) -> Result<Uuid, Error> {
        self.authority().lock(tx).await?;
        // Advance at most one audited refusal per call, including legacy chains.
        // Immutable history is retained, but never traversed under the issuer lock.
        let root_step = step;
        let cleanup = matches!(
            command,
            Command::Release | Command::Return | Command::Unlock | Command::Payout
        );
        let mut step = if cleanup {
            sqlx::query_scalar("INSERT INTO bazaar_cleanup_attempts(listing_id,command,root_step,current_step) VALUES($1,$2,$3,$3) ON CONFLICT(listing_id,command,root_step) DO UPDATE SET current_step=bazaar_cleanup_attempts.current_step RETURNING current_step")
                .bind(listing.id).bind(command.wire()).bind(root_step).fetch_one(&mut **tx).await?
        } else {
            step
        };
        for attempt in 0..2 {
            let key = super::game_store::issuance_key(listing.id, command, step);
            let raw = sqlx::query_scalar::<_, String>(
                "SELECT intent FROM bazaar_game_outbox WHERE issuance_key=$1",
            )
            .bind(&key)
            .fetch_optional(&mut **tx)
            .await?;
            let Some(raw) = raw else { break };
            let intent = PreparedIntent::parse(&raw)?;
            for (k, v) in &extra {
                if !k.starts_with("expected_")
                    && *k != "eligibility_revision"
                    && intent.value.get(k) != Some(v)
                {
                    // An issued intent keeps the prerequisite digest it originally
                    // named. Recovery may reattest the same operation and facts.
                    let prerequisite = match *k {
                        "escrow_receipt_digest" => Some(Command::Escrow),
                        "delivery_receipt_digest" if listing.kind == Kind::Item => {
                            Some(Command::Deliver)
                        }
                        "delivery_receipt_digest"
                            if command == Command::Payout && listing.kind == Kind::Character =>
                        {
                            let (operation, digest) =
                                gold::delivery(self.authority(), tx, listing).await?;
                            if id(text(&intent.value, "delivery_operation_id")?)? == operation
                                && string(digest) == *v
                            {
                                continue;
                            }
                            return Err(Error::Conflict);
                        }
                        _ => None,
                    };
                    if let Some(command) = prerequisite {
                        let current = self
                            .authority()
                            .prerequisite(tx, text(&intent.value, k)?)
                            .await?;
                        if current.committed
                            && current.command == command
                            && string(current.digest()) == *v
                        {
                            continue;
                        }
                    }
                    return Err(Error::Conflict);
                }
            }
            let operation = id(text(&intent.value, "operation_id")?)?;
            if cleanup
                && attempt == 0
                && let Some((_, receipt)) = self.authority().retained(tx, operation).await?
                && !receipt.committed
            {
                step = operation;
                sqlx::query("UPDATE bazaar_cleanup_attempts SET current_step=$4 WHERE listing_id=$1 AND command=$2 AND root_step=$3")
                    .bind(listing.id).bind(command.wire()).bind(root_step).bind(step).execute(&mut **tx).await?;
                continue;
            }
            return Ok(operation);
        }
        if command == Command::Escrow {
            policy::check_escrow(tx, listing).await?;
        }
        let asset = sqlx::query("SELECT world_id FROM bazaar_authority_assets WHERE listing_id=$1")
            .bind(listing.id)
            .fetch_one(&mut **tx)
            .await?;
        let now = now(tx).await?;
        let previous: String = sqlx::query_scalar(
            "SELECT source_revision::text FROM bazaar_game_issuer WHERE singleton",
        )
        .fetch_one(&mut **tx)
        .await?;
        let revision = decimal(&previous, true, u64::MAX)?
            .checked_add(1)
            .ok_or(Error::Invalid)?;
        let operation = oteryn_core::new_id();
        let decision = oteryn_core::new_id();
        let mut members = vec![
            ("contract_version".into(), Value::Unsigned(2)),
            ("command".into(), string(command.wire())),
            ("variant".into(), string("PLATFORM_BAZAAR")),
            (
                "issuer_authority".into(),
                string("OTERYN_PLATFORM_BAZAAR_AUTHORITY"),
            ),
            ("issuer_decision_id".into(), string(decision)),
            ("source_revision".into(), string(revision)),
            ("operation_id".into(), string(operation)),
            ("listing_id".into(), string(listing.id)),
            ("seller_account_id".into(), string(listing.owner)),
            (
                "world_id".into(),
                string(asset.try_get::<Uuid, _>("world_id")?),
            ),
        ];
        members.extend(extra.into_iter().map(|(k, v)| (k.to_owned(), v)));
        members.extend([
            ("issued_at_source".into(), string(now)),
            (
                "expires_at_source".into(),
                string(now.checked_add(300).ok_or(Error::Invalid)?),
            ),
            ("audience".into(), string("OTERYN_GAME_BAZAAR_AUTHORITY")),
        ]);
        let raw = String::from_utf8(
            canonical::encode(&Value::Object(members)).map_err(|_| Error::Invalid)?,
        )
        .map_err(|_| Error::Invalid)?;
        let intent = PreparedIntent::parse(&raw)?;
        let outbox = Outbox {
            settings: Settings {
                preparation_enabled: true,
                game_enabled: true,
            },
        };
        outbox
            .stage(
                tx,
                &self.accounts(hash),
                actor,
                step,
                &intent,
                self.config.fence.projection_epoch,
                self.config.fence.recovery_generation,
            )
            .await?;
        self.authority()
            .publish_intent(tx, &self.accounts(hash), operation)
            .await?;
        Ok(operation)
    }
    pub(super) async fn latest(
        &self,
        db: &mut PgConnection,
        listing: Uuid,
        command: Command,
    ) -> Result<Option<(PreparedIntent, super::Receipt)>, Error> {
        gold::record(self.authority(), db, listing, command).await
    }
    pub async fn create(
        &self,
        actor: Uuid,
        session_hash: [u8; 32],
        input: NewAuction,
    ) -> Result<Uuid, Error> {
        self.create_auction(actor, session_hash, input, None).await
    }

    async fn create_auction(
        &self,
        actor: Uuid,
        session_hash: [u8; 32],
        input: NewAuction,
        browser: Option<&BrowserSession>,
    ) -> Result<Uuid, Error> {
        self.config.current()?;
        input.validate()?;
        if !self.authority().config.worlds.contains(&input.world_id) {
            return Err(Error::Denied);
        }
        let currency = match input.currency.as_str() {
            "COINS" => Currency::Coins,
            "GOLD" => {
                super::gold_payout(input.starting_bid as u64)?;
                Currency::Gold
            }
            _ => return Err(Error::Invalid),
        };
        let binding = serde_json::to_string(&input).map_err(|_| Error::Invalid)?;
        let mut tx = self.pool.begin().await?;
        crate::locking::listing_gate(&mut tx).await?;
        let state = self
            .accounts(Some(session_hash))
            .state(&mut tx, actor)
            .await
            .map_err(core_error)?
            .ok_or(Error::Denied)?;
        if !state.allows_listing() {
            return Err(Error::Denied);
        }
        self.authority().lock(&mut tx).await?;
        if let Some(row)=sqlx::query("SELECT a.listing_id,a.input_binding,l.owner FROM bazaar_authority_assets a JOIN bazaar_listings l ON l.id=a.listing_id WHERE a.request_id=$1").bind(input.request_id).fetch_optional(&mut *tx).await? {
            if row.try_get::<Uuid,_>("owner")?!=actor || row.try_get::<String,_>("input_binding")?!=binding{return Err(Error::Conflict);}return Ok(row.try_get("listing_id")?);
        }
        // This runtime can issue only the legacy Bazaar wire. A maturity
        // listing needs the peer-selected revision before any custody or debit.
        if currency == Currency::Coins && input.kind == "character" && self.config.coin_maturity {
            return Err(Error::Unavailable);
        }
        if !self.authority().fresh(&mut tx).await? {
            return Err(Error::Unavailable);
        }
        let world: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM world_status WHERE id=$1)")
                .bind(input.world_id)
                .fetch_one(&mut *tx)
                .await?;
        if !world {
            return Err(Error::Denied);
        }
        let duplicate:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bazaar_authority_assets a JOIN bazaar_listings l ON l.id=a.listing_id WHERE a.asset_id=$1 AND l.state NOT IN ('completed','cancelled','expired') AND NOT (l.state='annulled' AND EXISTS (
                 SELECT 1 FROM bazaar_game_outbox o JOIN bazaar_authority_receipts r USING(operation_id)
                 JOIN bazaar_authority_decisions d ON d.operation_id=r.operation_id AND d.recovery_generation=r.recovery_generation
                 WHERE o.listing_id=l.id AND o.command='UnlockBazaarCharacter'
                   AND r.outcome='COMMITTED'
                   AND r.recovery_generation=(SELECT recovery_generation FROM bazaar_game_issuer WHERE singleton)
                   AND NOT EXISTS (SELECT 1 FROM bazaar_authority_conflicts c WHERE c.operation_id=o.operation_id)
               )) AND a.refusal_code IS NULL)").bind(input.asset_id).fetch_one(&mut *tx).await?;
        if duplicate {
            return Err(Error::Conflict);
        }
        let count = listing_count(&mut tx, actor).await?;
        if count >= 24 {
            return Err(Error::Backlog);
        }
        let now = OffsetDateTime::from_unix_timestamp(now(&mut tx).await? as i64)
            .map_err(|_| Error::Invalid)?;
        let kind = if input.kind == "character" {
            Kind::Character
        } else {
            Kind::Item
        };
        let listing = NewListing {
            owner: actor,
            kind,
            form: Form::Auction,
            currency,
            price: input.starting_bid,
            accept_offers: false,
            ends_at: now + Duration::days(i64::from(input.duration_days)),
        };
        listing.validate(now).map_err(core_error)?;
        let listing_id = oteryn_core::new_id();
        let deposit = if kind == Kind::Character {
            if !self.character_listings_available(&mut tx).await? {
                return Err(Error::Unavailable);
            }
            let amount = self.character_deposit_quote(&mut tx, actor).await?;
            if browser.is_some()
                && !super::listing_deposit::browser_quote_matches(
                    &mut tx,
                    actor,
                    &session_hash,
                    input.request_id,
                    amount,
                )
                .await?
            {
                return Err(Error::DepositQuoteChanged);
            }
            if amount > 0 {
                CoinReservations {
                    authority: self.authority().clone(),
                }
                .lock_accounts(&mut tx, &[actor])
                .await
                .map_err(core_error)?;
                super::listing_deposit::charge(&mut tx, listing_id, actor, amount)
                    .await
                    .map_err(core_error)?;
            }
            (self.config.listing_deposit_tc > 0).then_some(amount)
        } else {
            None
        };
        let stored = crate::lifecycle::create_listing(&mut tx, listing_id, &listing, deposit)
            .await
            .map_err(core_error)?;
        sqlx::query("INSERT INTO bazaar_authority_assets(listing_id,request_id,world_id,seller_character_id,asset_id,expected_revision,session_hash,definition_key,definition_revision,quantity,publication_consent,input_binding) VALUES($1,$2,$3,$4,$5,$6::text::numeric,$7,$8,$9,$10,true,$11)")
            .bind(listing_id).bind(input.request_id).bind(input.world_id).bind(input.seller_character_id).bind(input.asset_id).bind(&input.expected_revision).bind(session_hash.to_vec()).bind(&input.definition_key).bind(&input.definition_revision).bind(i64::from(input.quantity)).bind(binding).execute(&mut *tx).await?;
        let tibia_funding = self.config.tibia_funding && kind == Kind::Character;
        if currency == Currency::Coins && (tibia_funding || self.config.coin_maturity) {
            sqlx::query(
                "UPDATE bazaar_listings SET tibia_funding=$2,mature_coin_funding=$3 WHERE id=$1",
            )
            .bind(listing_id)
            .bind(tibia_funding)
            .bind(self.config.coin_maturity)
            .execute(&mut *tx)
            .await?;
        }
        if kind == Kind::Item {
            sqlx::query("INSERT INTO bazaar_item_details(id,definition_key,definition_revision,world_id,seller_character_id,item_instance_id,quantity,requested_price) VALUES($1,$2,$3,$4,$5,$6,$7,$8)").bind(listing_id).bind(&input.definition_key).bind(&input.definition_revision).bind(input.world_id).bind(input.seller_character_id).bind(input.asset_id).bind(i64::from(input.quantity)).bind(input.starting_bid).execute(&mut *tx).await?;
        }
        self.stage_deposit(&mut tx, &stored, Some(session_hash))
            .await?;
        if let Some(session) = browser
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(listing_id)
    }
    async fn character_listings_available(&self, db: &mut PgConnection) -> Result<bool, Error> {
        let Some(since) = self.config.fence.character_history_complete_since else {
            return Ok(false);
        };
        Ok(self.config.escrow_account.is_some()
            && since != 0
            && since <= now(db).await?.saturating_sub(self.config.cooldown_seconds))
    }

    async fn character_deposit_quote(
        &self,
        db: &mut PgConnection,
        seller: Uuid,
    ) -> Result<i64, Error> {
        let amount = self.config.listing_deposit_tc;
        if amount == 0 {
            return Ok(0);
        }
        super::listing_deposit::quote_amount(db, seller, amount, self.config.free_first_listing)
            .await
            .map_err(core_error)
    }

    /// Submit without browser session evidence. Fresh scoped coin bids need
    /// the session-aware path, while committed retries use normal authorization.
    pub async fn bid(
        &self,
        actor: Uuid,
        listing: Uuid,
        maximum: i64,
        buyer_character: Uuid,
        key: Uuid,
    ) -> Result<(), Error> {
        self.bid_with_session(actor, listing, maximum, buyer_character, key, None)
            .await
    }

    pub(in crate::game) async fn bid_with_session(
        &self,
        actor: Uuid,
        listing: Uuid,
        maximum: i64,
        buyer_character: Uuid,
        key: Uuid,
        session_hash: Option<&[u8]>,
    ) -> Result<(), Error> {
        self.config.current()?;
        id(&key.to_string())?;
        id(&buyer_character.to_string())?;
        // Destination, bid reserve and replay fence share one SQL transaction.
        let mut tx = self.pool.begin().await?;
        crate::locking::listing_gate(&mut tx).await?;
        let replay =
            check_bid_request(&mut tx, key, listing, actor, buyer_character, maximum).await?;
        if replay == Some(Currency::Coins) {
            // The binding is append-only and committed with the funded bid.
            // Release any writer lock before revalidating current account policy.
            let observed = tokio::time::Instant::now();
            let (deadline, remaining_ms): (String, i64) = sqlx::query_as(
                "SELECT current_setting('oteryn.mutation_deadline'),
                        floor((current_setting('oteryn.mutation_deadline')::numeric
                               - extract(epoch FROM clock_timestamp())) * 1000)::bigint",
            )
            .fetch_one(&mut *tx)
            .await?;
            if remaining_ms <= 0 {
                return Err(Error::Unavailable);
            }
            let expires = observed + std::time::Duration::from_millis(remaining_ms as u64);
            let core = self.core(None);
            tokio::time::timeout_at(expires, async {
                tx.commit().await?;
                core.replay_coin_bid(listing, actor, maximum, &key.to_string(), &deadline)
                    .await
                    .map_err(core_error)
            })
            .await
            .map_err(|_| Error::Unavailable)??;
            // A ready future can win the same poll as its timeout.
            return if tokio::time::Instant::now() < expires {
                Ok(())
            } else {
                Err(Error::Unavailable)
            };
        }
        crate::locking::listing_gate(&mut tx).await?;
        let row: Listing = sqlx::query_as("SELECT * FROM bazaar_listings WHERE id=$1 FOR UPDATE")
            .bind(listing)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::NotFound)?;
        let mut parties = vec![row.owner, actor];
        parties.extend(row.leader);
        crate::locking::accounts(&mut tx, &parties).await?;
        if actor == row.owner {
            return Err(Error::Denied);
        }
        if row.currency == Currency::Gold {
            self.request_gold_bid(&mut tx, &row, actor, maximum, buyer_character, key)
                .await?;
            if let Some(hash) = session_hash
                && !oteryn_db::live_browser_session(&mut tx, actor, hash).await?
            {
                return Err(Error::Denied);
            }
            tx.commit().await?;
            return Ok(());
        }

        if replay.is_some() {
            return Err(Error::Conflict);
        }
        if row.kind == Kind::Item {
            let owned: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM account_characters c
                 JOIN account_character_snapshots s USING(account_id)
                 JOIN account_character_feed f ON f.id=1 AND f.highest_epoch=s.projection_epoch
                 JOIN bazaar_item_details d ON d.world_id=c.world_id
                 WHERE d.id=$1 AND c.account_id=$2 AND c.character_id=$3 AND c.availability='AVAILABLE'
                   AND NOT s.invalid AND s.projection_epoch=$4 AND f.watermark_epoch=f.highest_epoch
                   AND f.source_authority=s.source_authority
                   AND f.observed_at<=floor(extract(epoch FROM clock_timestamp()))+1
                   AND f.complete_through>=floor(extract(epoch FROM clock_timestamp()))-29
                   AND NOT EXISTS(SELECT 1 FROM character_commands t WHERE t.command='TransferCharacterOwnership'
                       AND t.state='TERMINAL' AND t.account_id=c.account_id
                       AND t.receipt_json::jsonb->>'character_id'=c.character_id::text
                       AND t.receipt_json::jsonb->>'outcome'='COMMITTED'
                       AND ((t.receipt_json::jsonb->>'projection_epoch')::numeric,
                            (t.receipt_json::jsonb->>'from_projection_revision')::numeric)
                           >(s.projection_epoch::numeric,s.projection_revision::numeric))
                 FOR SHARE OF f,s,c)",
            )
            .bind(listing).bind(actor).bind(buyer_character)
            .bind(self.config.fence.projection_epoch.to_string()).fetch_one(&mut *tx).await?;
            if !owned {
                return Err(Error::Denied);
            }
        }
        if !crate::Evidence::escrow_ready(self.authority(), &mut tx, &row)
            .await
            .map_err(core_error)?
        {
            return Err(Error::Unavailable);
        }
        // Serialize the stored-operation lookup with Wallet confirmation.
        let mut buyers = vec![actor];
        buyers.extend(row.leader);
        buyers.sort_unstable();
        buyers.dedup();
        CoinReservations {
            authority: self.authority().clone(),
        }
        .lock_accounts(&mut tx, &buyers)
        .await
        .map_err(core_error)?;
        let scoped =
            oteryn_wallet::op_auth::enabled() || funding::has_operation(&mut tx, key).await?;
        if scoped {
            let session_hash = session_hash.ok_or(Error::Denied)?;
            let context = format!("{listing}:{buyer_character}");
            super::coin_ports::consume_bid_authorization(
                &mut tx,
                key,
                actor,
                row.owner,
                maximum,
                &context,
                session_hash,
            )
            .await
            .map_err(core_error)?;
        }
        let outcome = self
            .core(None)
            .bid_in(&mut tx, listing, actor, maximum, &key.to_string())
            .await
            .map_err(core_error)?;
        let record_bid = if scoped {
            "INSERT INTO bazaar_authority_bid_requests
                (request_id,listing_id,buyer,character_id,maximum,funding_authorization)
             VALUES($1,$2,$3,$4,$5,$1)"
        } else {
            "INSERT INTO bazaar_authority_bid_requests
                (request_id,listing_id,buyer,character_id,maximum) VALUES($1,$2,$3,$4,$5)"
        };
        sqlx::query(record_bid)
            .bind(key)
            .bind(listing)
            .bind(actor)
            .bind(buyer_character)
            .bind(maximum)
            .execute(&mut *tx)
            .await?;
        if outcome.leader == actor {
            sqlx::query("INSERT INTO bazaar_authority_destinations(listing_id,buyer,character_id) VALUES($1,$2,$3) ON CONFLICT(listing_id,buyer) DO UPDATE SET character_id=EXCLUDED.character_id").bind(listing).bind(actor).bind(buyer_character).execute(&mut *tx).await?;
        }
        if let Some(hash) = session_hash
            && !oteryn_db::live_browser_session(&mut tx, actor, hash).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewAuction {
    pub request_id: Uuid,
    #[serde(default = "coins")]
    pub currency: String,
    pub kind: String,
    pub world_id: Uuid,
    pub seller_character_id: Uuid,
    pub asset_id: Uuid,
    pub expected_revision: String,
    pub quantity: u32,
    pub definition_key: String,
    pub definition_revision: String,
    pub starting_bid: i64,
    pub duration_days: u8,
    pub publish_snapshot: bool,
    #[serde(default, skip_serializing)]
    pub _csrf: Option<String>,
}
impl NewAuction {
    fn validate(&self) -> Result<(), Error> {
        for value in [
            self.request_id,
            self.world_id,
            self.seller_character_id,
            self.asset_id,
        ] {
            id(&value.to_string())?;
        }
        decimal(&self.expected_revision, false, u64::MAX)?;
        if !matches!(self.kind.as_str(), "character" | "item")
            || !(1..=14).contains(&self.duration_days)
            || self.starting_bid <= 0
            || self.quantity == 0
            || !self.publish_snapshot
        {
            return Err(Error::Invalid);
        }
        if self.kind == "character"
            && (self.asset_id != self.seller_character_id || self.quantity != 1)
        {
            return Err(Error::Invalid);
        }
        if self.kind == "item"
            && (!super::authority_wire::key(&self.definition_key)
                || !super::authority_wire::key(&self.definition_revision))
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}
pub(super) fn string(v: impl ToString) -> Value {
    Value::String(v.to_string())
}
pub(super) async fn listing_count(db: &mut PgConnection, actor: Uuid) -> Result<i64, Error> {
    Ok(sqlx::query_scalar("SELECT count(*) FROM bazaar_listings l WHERE owner=$1 AND state NOT IN ('completed','cancelled','expired') AND NOT (l.state='annulled' AND EXISTS (
                 SELECT 1 FROM bazaar_game_outbox o JOIN bazaar_authority_receipts r USING(operation_id)
                 JOIN bazaar_authority_decisions d ON d.operation_id=r.operation_id AND d.recovery_generation=r.recovery_generation
                 WHERE o.listing_id=l.id AND o.command='UnlockBazaarCharacter'
                   AND r.outcome='COMMITTED'
                   AND r.recovery_generation=(SELECT recovery_generation FROM bazaar_game_issuer WHERE singleton)
                   AND NOT EXISTS (SELECT 1 FROM bazaar_authority_conflicts c WHERE c.operation_id=o.operation_id)
               )) AND NOT (state='draft' AND EXISTS(SELECT 1 FROM bazaar_authority_assets a WHERE a.listing_id=l.id AND a.refusal_code IS NOT NULL))").bind(actor).fetch_one(db).await?)
}

pub(super) fn core_error(e: crate::Error) -> Error {
    match e {
        crate::Error::Database(e) => Error::Database(e),
        crate::Error::Disabled => Error::Unavailable,
        crate::Error::IdempotencyConflict => Error::Conflict,
        crate::Error::NotFound => Error::NotFound,
        crate::Error::OutgoingGuard(reason) => Error::OutgoingGuard(reason),
        crate::Error::CoinsPendingMaturity => Error::CoinsPendingMaturity,
        crate::Error::InvalidInput | crate::Error::Overflow => Error::Invalid,
        _ => Error::Denied,
    }
}
pub(super) async fn now(db: &mut PgConnection) -> Result<u64, Error> {
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(db)
            .await?;
    u64::try_from(now).map_err(|_| Error::Invalid)
}

fn coins() -> String {
    "COINS".into()
}

#[derive(Debug, Default)]
struct ListingControls {
    resume: bool,
    cancel: bool,
    funding_pending: bool,
}

impl ListingControls {
    fn can_cancel(&self) -> bool {
        self.cancel && !self.funding_pending
    }

    async fn read(db: &mut PgConnection, listing: &Listing) -> Result<Self, Error> {
        let (refused, cancelling, funding_pending, elapsed): (bool, bool, bool, bool) = sqlx::query_as(
            "SELECT refusal_code IS NOT NULL, cancel_requested,
                EXISTS(SELECT 1 FROM bazaar_authority_gold_bids g
                    WHERE g.listing_id=a.listing_id AND g.phase IN ('pending','releasing')), $2<=clock_timestamp()
             FROM bazaar_authority_assets a WHERE a.listing_id=$1",
        )
        .bind(listing.id).bind(listing.ends_at)
        .fetch_optional(db)
        .await?
        .ok_or(Error::NotFound)?;
        let cancel = crate::lifecycle::transition(
            crate::lifecycle::Current::Listing(listing.state),
            crate::lifecycle::Event::CancelRequest,
            crate::lifecycle::Context {
                has_leader: listing.leader.is_some(),
                ..Default::default()
            },
        )
        .is_ok();
        Ok(Self {
            resume: listing.state == crate::State::Draft && !refused && !cancelling,
            cancel: cancel && !cancelling && (listing.state == crate::State::Draft || !elapsed),
            funding_pending,
        })
    }
}

impl Runtime {
    pub async fn control(
        &self,
        actor: Uuid,
        hash: [u8; 32],
        listing: Uuid,
        request: Uuid,
        action: &str,
    ) -> Result<(), Error> {
        self.control_with_session(actor, hash, listing, request, action, None)
            .await
    }

    async fn control_with_session(
        &self,
        actor: Uuid,
        hash: [u8; 32],
        listing: Uuid,
        request: Uuid,
        action: &str,
        browser: Option<&BrowserSession>,
    ) -> Result<(), Error> {
        self.config.current()?;
        id(&request.to_string())?;
        if action == "pay" {
            return self
                .pay_auction(actor, hash, listing, request, browser)
                .await;
        }
        if !matches!(action, "resume" | "cancel") {
            return Err(Error::Invalid);
        }
        let mut tx = self.pool.begin().await?;
        crate::locking::listing_gate(&mut tx).await?;
        lock_control_request(&mut tx, request).await?;
        let l: Listing = sqlx::query_as("SELECT * FROM bazaar_listings WHERE id=$1 FOR UPDATE")
            .bind(listing)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::NotFound)?;
        let mut parties = vec![l.owner, actor];
        parties.extend(l.leader);
        crate::locking::accounts(&mut tx, &parties).await?;
        if l.owner != actor {
            return Err(Error::Denied);
        }
        self.authority().lock(&mut tx).await?;
        if let Some(row)=sqlx::query("SELECT listing_id,actor,action FROM bazaar_authority_browser_requests WHERE request_id=$1").bind(request).fetch_optional(&mut *tx).await? {
            if row.try_get::<Uuid,_>("listing_id")?!=listing || row.try_get::<Uuid,_>("actor")?!=actor || row.try_get::<String,_>("action")?!=action{return Err(Error::Conflict);}return Ok(());
        }
        let controls = ListingControls::read(&mut tx, &l).await?;
        if action == "resume" {
            if !controls.resume
                || !self
                    .accounts(Some(hash))
                    .state(&mut tx, actor)
                    .await
                    .map_err(core_error)?
                    .ok_or(Error::Denied)?
                    .allows_listing()
            {
                return Err(Error::Denied);
            }
            sqlx::query("UPDATE bazaar_authority_assets SET session_hash=$2 WHERE listing_id=$1 AND refusal_code IS NULL").bind(listing).bind(hash.to_vec()).execute(&mut *tx).await?;
        } else {
            if !controls.cancel
                || !self
                    .accounts(None)
                    .safe_return(&mut tx, actor)
                    .await
                    .map_err(core_error)?
            {
                return Err(Error::Denied);
            }
            if controls.funding_pending {
                return Err(Error::Unavailable);
            }
            sqlx::query(
                "UPDATE bazaar_authority_assets SET cancel_requested=true,close_reason='owner_cancel' WHERE listing_id=$1",
            )
            .bind(listing)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("INSERT INTO bazaar_authority_browser_requests(request_id,listing_id,actor,action) VALUES($1,$2,$3,$4)").bind(request).bind(listing).bind(actor).bind(action).execute(&mut *tx).await?;
        if let Some(session) = browser
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(())
    }
}

async fn lock_control_request(db: &mut PgConnection, request: Uuid) -> Result<(), Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,64005))")
        .bind(request.to_string())
        .execute(db)
        .await?;
    Ok(())
}

pub(super) async fn check_bid_request(
    db: &mut PgConnection,
    key: Uuid,
    listing: Uuid,
    buyer: Uuid,
    character: Uuid,
    maximum: i64,
) -> Result<Option<Currency>, Error> {
    // Committed bindings are immutable. Only a missing binding needs the
    // writer lock, and a concurrent creator can publish it while we wait.
    let binding = read_bid_request(db, key, listing, buyer, character, maximum).await?;
    if binding.is_some() {
        return Ok(binding);
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,64004))")
        .bind(key.to_string())
        .execute(&mut *db)
        .await?;
    read_bid_request(db, key, listing, buyer, character, maximum).await
}

async fn read_bid_request(
    db: &mut PgConnection,
    key: Uuid,
    listing: Uuid,
    buyer: Uuid,
    character: Uuid,
    maximum: i64,
) -> Result<Option<Currency>, Error> {
    let rows = sqlx::query("SELECT listing_id,buyer,character_id,maximum,'coins'::bazaar_currency AS currency FROM bazaar_authority_bid_requests WHERE request_id=$1 UNION ALL SELECT listing_id,buyer,character_id,maximum,'gold'::bazaar_currency FROM bazaar_authority_gold_bids WHERE request_id=$1").bind(key).fetch_all(&mut *db).await?;
    let mut currency = None;
    for row in &rows {
        if row.try_get::<Uuid, _>("listing_id")? != listing
            || row.try_get::<Uuid, _>("buyer")? != buyer
            || row.try_get::<Uuid, _>("character_id")? != character
            || row.try_get::<i64, _>("maximum")? != maximum
        {
            return Err(Error::Conflict);
        }
        let kind = row.try_get::<Currency, _>("currency")?;
        if currency.replace(kind).is_some() {
            return Err(Error::Conflict);
        }
    }
    Ok(currency)
}
#[cfg(test)]
mod request_key_tests {
    use super::*;
    #[tokio::test]
    async fn postgres_coin_bid_replay_respects_inherited_deadline()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::game::authority_tests::{BrowserFixture, uid};

        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        let listing = uid("20");
        let mut writer = db.pool.begin().await?;
        sqlx::query("SELECT id FROM bazaar_listings WHERE id=$1 FOR UPDATE")
            .bind(listing)
            .execute(&mut *writer)
            .await?;
        let deadline: String =
            sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp()) - 1)::text")
                .fetch_one(&mut *writer)
                .await?;
        let core = db.runtime.core(None);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            core.replay_coin_bid(listing, uid("13"), 15000, "expired-replay", &deadline),
        )
        .await?;
        writer.rollback().await?;
        db.end().await;
        assert!(
            matches!(
                result,
                Err(crate::Error::Database(ref error))
                    if error.as_database_error().is_some_and(|db| {
                        matches!(db.code().as_deref(), Some("55P03" | "57014"))
                    })
            ),
            "{result:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn postgres_concurrent_request_key_binding_conflicts_before_effect()
    -> Result<(), Box<dyn std::error::Error>> {
        let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
        let started = std::time::Instant::now();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(3)
            .connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?)
            .await?;
        oteryn_db::migrate(&pool).await?;
        let key = Uuid::now_v7();
        let listing = Uuid::now_v7();
        let buyer = Uuid::now_v7();
        let character = Uuid::now_v7();
        let mut first = pool.begin().await?;
        assert_eq!(
            check_bid_request(&mut first, key, listing, buyer, character, 100).await?,
            None
        );
        let pool2 = pool.clone();
        let (ready, waiting) = tokio::sync::oneshot::channel();
        let mut second = tokio::spawn(async move {
            let mut tx = pool2.begin().await?;
            let _ = ready.send(());
            let outcome =
                check_bid_request(&mut tx, key, Uuid::now_v7(), buyer, character, 100).await;
            tx.rollback().await?;
            Ok::<_, Error>(outcome)
        });
        waiting.await?;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut second)
                .await
                .is_err()
        );
        // The winning request and its listing commit together, as in Runtime::bid.
        sqlx::query("INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,ends_at) VALUES($1,$2,'item','auction','coins',100,false,now()+interval '1 day')").bind(listing).bind(buyer).execute(&mut *first).await?;
        sqlx::query("INSERT INTO bazaar_authority_bid_requests(request_id,listing_id,buyer,character_id,maximum) VALUES($1,$2,$3,$4,100)").bind(key).bind(listing).bind(buyer).bind(character).execute(&mut *first).await?;
        first.commit().await?;
        assert!(matches!(second.await??, Err(Error::Conflict)));
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM bazaar_authority_bid_requests WHERE request_id=$1",
        )
        .bind(key)
        .fetch_one(&pool)
        .await?;
        assert_eq!(count, 1);
        eprintln!(
            "postgres_concurrent_request_key_binding_conflicts_before_effect: {:?}",
            started.elapsed()
        );
        Ok(())
    }
}

#[cfg(test)]
mod maturity_capability_tests {
    use super::*;
    use crate::game::authority_tests::{BrowserFixture, uid};

    #[tokio::test]
    async fn fresh_maturity_listing_requires_peer_capability()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let mut db = BrowserFixture::new().await;
        sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true)")
            .bind(uid("11"))
            .bind([0u8; 32].as_slice())
            .execute(&db.pool)
            .await?;
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                                      idle_expires_at,absolute_expires_at,sudo_until)
             VALUES($1,$2,$3,'fixture',now()+interval '1 hour',now()+interval '1 day',now()+interval '15 minutes')",
        )
        .bind([1u8; 32].as_slice())
        .bind(uid("11"))
        .bind("c".repeat(64))
        .execute(&db.pool).await?;
        let config = Arc::make_mut(&mut db.runtime.config);
        config.authority.config.worlds = vec![uid("12")];
        config.escrow_account = Some(uid("40"));
        config.authority.config.escrow_account_id = config.escrow_account;
        config.tibia_funding = true;
        config.coin_maturity = true;
        config.listing_deposit_tc = 0;
        config.fence.character_history_complete_since = Some(1);
        config.authority.config.character_history_complete_since = Some(1);
        std::fs::write(
            &config.fence_file,
            serde_json::json!({
                "projection_epoch": 3,
                "recovery_generation": 3,
                "incarnation": config.fence.incarnation,
                "character_history_complete_since": 1,
            })
            .to_string(),
        )?;
        sqlx::query("INSERT INTO world_status(id,name) VALUES($1,'Fixture')")
            .bind(uid("12"))
            .execute(&db.pool)
            .await?;
        let request = NewAuction {
            request_id: Uuid::now_v7(),
            currency: "COINS".into(),
            kind: "character".into(),
            world_id: uid("12"),
            seller_character_id: uid("21"),
            asset_id: uid("21"),
            expected_revision: "7".into(),
            quantity: 1,
            definition_key: "character".into(),
            definition_revision: "v1".into(),
            starting_bid: 100,
            duration_days: 1,
            publish_snapshot: true,
            _csrf: None,
        };
        let result = db.runtime.create(uid("11"), [1; 32], request.clone()).await;
        let stored: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM bazaar_authority_assets WHERE request_id=$1)",
        )
        .bind(request.request_id)
        .fetch_one(&db.pool)
        .await?;
        db.end().await;
        assert!(matches!(result, Err(Error::Unavailable)), "{result:?}");
        assert!(!stored);
        Ok(())
    }
}
