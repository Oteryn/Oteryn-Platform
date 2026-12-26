use super::characters::{lock_record, proof, staged};
use super::*;
use crate::{Evidence, Reservations, Settlement, State};
use sqlx::Acquire;
use std::{future::Future, pin::Pin};
enum RefusedCharacterCustody {
    RejectedClosed,
    UnlockedClosed,
    SellerLock,
    RejectedBind { bind: Uuid, transfer: Uuid },
    ExpiredBind { bind: Uuid, transfer: Uuid },
    Escrowed,
    UnpublishedBind { bind: Uuid, transfer: Uuid },
    Fenced,
}

impl oteryn_db::outbox::Cleanup for Runtime {
    fn clean(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            self.tick().await.map_err(|error| match error {
                Error::ResyncEvidenceChanged => error.to_string(),
                _ => "bazaar authority reconciliation failed".to_owned(),
            })
        })
    }
}
impl Runtime {
    pub async fn tick(&self) -> Result<(), Error> {
        self.config.current()?;
        let mut resync = self.pool.begin().await?;
        crate::locking::listing_gate(&mut resync).await?;
        let resync_problem = match self
            .authority()
            .finish_resync(&mut resync, &self.authority().config.worlds)
            .await
        {
            // Unavailable can follow a valid listing checkpoint when the
            // operation scan still needs current evidence.
            Ok(()) | Err(Error::DeliveryEvidencePending | Error::Unavailable) => {
                resync.commit().await?;
                None
            }
            Err(
                problem @ (Error::CustodyDrift
                | Error::ResyncWorldConfiguration
                | Error::ResyncEvidenceChanged),
            ) => {
                resync.commit().await?;
                Some(problem)
            }
            Err(Error::Database(e)) => return Err(Error::Database(e)),
            Err(_) => {
                resync.rollback().await?;
                None
            }
        };
        // Reconcile legacy dispositions in bounded, independently committed batches.
        let mut reconciliation = self.pool.begin().await?;
        self.authority().lock(&mut reconciliation).await?;
        let operations: Vec<Uuid> = sqlx::query_scalar("SELECT f.operation_id FROM bazaar_disposition_fences f JOIN bazaar_authority_receipts r USING(operation_id) WHERE NOT f.terminal_committed AND NOT f.quarantined AND (f.no_effect_generation<$1::text::numeric OR f.no_effect_generation>$1::text::numeric) AND r.recovery_generation=$1::text::numeric AND NOT EXISTS(SELECT 1 FROM bazaar_authority_conflicts c WHERE c.operation_id=f.operation_id) AND EXISTS(SELECT 1 FROM bazaar_authority_decisions d WHERE d.operation_id=f.operation_id AND d.recovery_generation=r.recovery_generation) ORDER BY f.operation_id LIMIT 24")
            .bind(self.config.fence.recovery_generation.to_string()).fetch_all(&mut *reconciliation).await?;
        for operation in operations {
            self.authority()
                .retained(&mut reconciliation, operation)
                .await?;
        }
        reconciliation.commit().await?;
        self.release_legacy_matched_holds().await?;
        self.tick_invalidations().await?;
        self.tick_gold_bids().await?;
        let ids = listing_batch(&self.pool, self.config.fence.recovery_generation).await?;
        for listing in ids {
            crate::scheduling::advance(&self.pool, "listings", listing).await?;
            match self.advance(listing).await {
                Ok(()) => {}
                Err(Error::Database(e)) => return Err(Error::Database(e)),
                Err(_) => {}
            }
        }
        resync_problem.map_or(Ok(()), Err)
    }
    pub(super) async fn stage_deposit(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        l: &Listing,
        hash: Option<[u8; 32]>,
    ) -> Result<(), Error> {
        let row=sqlx::query("SELECT world_id,seller_character_id,asset_id,expected_revision::text AS revision,quantity,definition_key,definition_revision FROM bazaar_authority_assets WHERE listing_id=$1").bind(l.id).fetch_one(&mut **tx).await?;
        let world: Uuid = row.try_get("world_id")?;
        let policy = self
            .authority()
            .projection(tx, "POLICY", world)
            .await?
            .ok_or(Error::Unavailable)?;
        let revision = number(&policy, "eligibility_revision")?;
        if l.kind == Kind::Character {
            if !self.character_listings_available(tx).await? {
                return Err(Error::Unavailable);
            }
            let recent:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bazaar_authority_assets a WHERE a.asset_id=$1 AND (EXISTS(SELECT 1 FROM bazaar_settlements s WHERE s.listing_id=a.listing_id AND s.completed_at>now()-make_interval(secs=>$2)) OR EXISTS(SELECT 1 FROM bazaar_authority_gold_sales s WHERE s.listing_id=a.listing_id AND s.completed_at>now()-make_interval(secs=>$2))))").bind(row.try_get::<Uuid,_>("asset_id")?).bind(self.config.cooldown_seconds as f64).fetch_one(&mut **tx).await?;
            if recent {
                return Err(Error::Denied);
            }
            self.issue(
                tx,
                l,
                l.owner,
                hash,
                Command::Lock,
                l.id,
                vec![
                    ("character_id", string(row.try_get::<Uuid, _>("asset_id")?)),
                    (
                        "expected_character_revision",
                        string(row.try_get::<String, _>("revision")?),
                    ),
                    ("eligibility_revision", string(revision)),
                    ("snapshot_schema_version", Value::Unsigned(1)),
                ],
            )
            .await?;
        } else {
            let Some(Value::Array(definitions)) = policy.get("definitions") else {
                return Err(Error::Unavailable);
            };
            let definition = row.try_get::<String, _>("definition_key")?;
            let version = row.try_get::<String, _>("definition_revision")?;
            let quantity = row.try_get::<i64, _>("quantity")? as u64;
            if !definitions.iter().any(|d| {
                d.get("tradeable") == Some(&Value::Bool(true))
                    && d.get("definition").is_some_and(|v| {
                        text(v, "family").ok() == Some("item")
                            && text(v, "production_key").ok() == Some(definition.as_str())
                            && text(v, "revision_ref").ok() == Some(version.as_str())
                    })
                    && matches!(d.get("max_quantity"),Some(Value::Unsigned(max)) if *max>=quantity)
            }) {
                return Err(Error::Denied);
            }
            self.issue(
                tx,
                l,
                l.owner,
                hash,
                Command::Escrow,
                l.id,
                vec![
                    (
                        "seller_character_id",
                        string(row.try_get::<Uuid, _>("seller_character_id")?),
                    ),
                    (
                        "item_instance_id",
                        string(row.try_get::<Uuid, _>("asset_id")?),
                    ),
                    (
                        "expected_state_revision",
                        string(row.try_get::<String, _>("revision")?),
                    ),
                    ("quantity", Value::Unsigned(quantity)),
                    ("transferability_revision", string(revision)),
                ],
            )
            .await?;
        }
        Ok(())
    }
    pub(in crate::game) async fn advance(&self, id: Uuid) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        crate::locking::listing_gate(&mut tx).await?;
        let l: Listing = sqlx::query_as("SELECT * FROM bazaar_listings WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        let held = matches!(l.state, State::Draft | State::Active)
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM bazaar_moderation_holds WHERE listing_id=$1)",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        if crate::lifecycle::transition(
            crate::lifecycle::Current::Listing(l.state),
            crate::lifecycle::Event::Advance,
            crate::lifecycle::Context {
                held,
                ..Default::default()
            },
        )
        .is_err()
        {
            return Ok(());
        }
        let mut parties = vec![l.owner];
        parties.extend(l.leader);
        crate::locking::accounts(&mut tx, &parties).await?;
        self.authority().lock(&mut tx).await?;
        if l.kind == Kind::Item
            && l.state == State::AwaitingDelivery
            && self
                .authority()
                .has_delivery_drift(&mut tx, Some(id))
                .await?
        {
            return Err(Error::CustodyDrift);
        }
        if l.state == State::Annulled {
            if self
                .latest(&mut tx, id, Command::Unlock)
                .await?
                .is_some_and(|(_, receipt)| receipt.committed)
            {
                return Ok(());
            }
            if self
                .authority()
                .cancellation_ready(&mut tx, &l)
                .await
                .map_err(core_error)?
            {
                self.unlock(&mut tx, &l).await?;
            } else {
                self.stage_return(&mut tx, &l).await?;
            }
            tx.commit().await?;
            return Ok(());
        }
        if l.kind == Kind::Character
            && l.currency == Currency::Coins
            && self.reconcile_funding_reversal(&mut tx, &l).await?
        {
            tx.commit().await?;
            return Ok(());
        }
        if l.state == State::Active
            && crate::repository::tibia_funding(&mut tx, &l)
                .await
                .map_err(core_error)?
            && self.advance_payment_window(&mut tx, &l).await?
        {
            tx.commit().await?;
            return Ok(());
        }
        let row = sqlx::query(
            "SELECT session_hash,cancel_requested,refusal_code,input_binding FROM bazaar_authority_assets WHERE listing_id=$1",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let refusal: Option<String> = row.try_get("refusal_code")?;
        if matches!(l.state, State::Draft | State::Cancelled)
            && l.kind == Kind::Character
            && let Some(refusal) = &refusal
        {
            self.recover_refused_character(&mut tx, &l, refusal).await?;
            tx.commit().await?;
            return Ok(());
        }
        let cancelling = row.try_get::<bool, _>("cancel_requested")?;
        if l.state == State::Active && !cancelling {
            let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
                .fetch_one(&mut *tx)
                .await?;
            if l.ends_at > now {
                return Ok(());
            }
        }
        let hash: [u8; 32] = row
            .try_get::<Vec<u8>, _>("session_hash")?
            .try_into()
            .map_err(|_| Error::Invalid)?;
        // A definite refusal is visible as refusal, never guessed from absence/timeout.
        let mut refusals:Vec<Uuid>=sqlx::query_scalar("SELECT latest.operation_id FROM (VALUES ('LockBazaarCharacter'),('BindBazaarCharacterTransfer'),('UnlockBazaarCharacter'),('EscrowBazaarItem'),('ReturnBazaarItem'),('PayoutBazaarGold')) commands(command) CROSS JOIN LATERAL (SELECT o.operation_id FROM bazaar_game_outbox o WHERE o.listing_id=$1 AND o.command=commands.command AND (EXISTS(SELECT 1 FROM bazaar_authority_dispatch d WHERE d.operation_id=o.operation_id) OR EXISTS(SELECT 1 FROM bazaar_authority_receipts r WHERE r.operation_id=o.operation_id) OR EXISTS(SELECT 1 FROM bazaar_authority_conflicts c WHERE c.operation_id=o.operation_id)) ORDER BY o.source_revision DESC LIMIT 1) latest").bind(id).fetch_all(&mut *tx).await?;
        if l.kind == Kind::Item
            && l.state == State::AwaitingDelivery
            && let Some(sale) = self.authority().delivery_sale_id(&mut tx, id).await?
            && let Some(operation) = self
                .authority()
                .sale_delivery_operation(&mut tx, id, sale)
                .await?
        {
            refusals.push(operation);
        }
        for operation in refusals {
            if let Some((intent, receipt)) = self.authority().retained(&mut tx, operation).await?
                && !receipt.committed
                && !matches!(
                    receipt.command,
                    Command::Hold
                        | Command::Release
                        | Command::Return
                        | Command::Unlock
                        | Command::Payout
                )
                && !(receipt.command == Command::Bind
                    && (text(&receipt.value, "result_code")? == "CHAR_CMD_INTENT_EXPIRED"
                        || (text(&receipt.value, "result_code")?
                            == "CHAR_CMD_BAZAAR_STALE_REVISION"
                            && text(&intent.value, "purpose")? == "BAZAAR_ESCROW_RETURN")))
            {
                sqlx::query(
                    "UPDATE bazaar_authority_assets SET refusal_code=$2 WHERE listing_id=$1",
                )
                .bind(id)
                .bind(text(&receipt.value, "result_code")?)
                .execute(&mut *tx)
                .await?;
                if l.state == State::Draft {
                    match l.kind {
                        Kind::Item if receipt.command == Command::Escrow => {
                            self.cancel_listing(&mut tx, id).await?;
                        }
                        Kind::Character => {
                            self.recover_refused_character(
                                &mut tx,
                                &l,
                                text(&receipt.value, "result_code")?,
                            )
                            .await?
                        }
                        Kind::Item => {}
                    }
                }
                if receipt.command == Command::Deliver && l.state == State::AwaitingDelivery {
                    self.compensate_delivery(&mut tx, &l).await?;
                }
                if receipt.command == Command::Bind
                    && l.kind == Kind::Character
                    && l.state == State::AwaitingDelivery
                {
                    self.compensate_bind(&mut tx, &l).await?;
                }
                tx.commit().await?;
                return Ok(());
            }
        }
        if l.state == State::AwaitingDelivery
            && self.authority().handoff_unissued(&mut tx, id).await?
        {
            let buyer = l.leader.ok_or(Error::Invalid)?;
            if self.authority().return_started(&mut tx, id).await?
                || self
                    .accounts(None)
                    .state(&mut tx, buyer)
                    .await
                    .map_err(core_error)?
                    .is_some_and(|state| !state.allows_trade())
            {
                self.return_settled(&mut tx, &l).await?;
                tx.commit().await?;
                return Ok(());
            }
        }
        // Older workers used the same marker for settlement Bind and Gold
        // payout expiry. Only Bind recovery can retire an unpublished transfer.
        if l.kind == Kind::Character && l.state == State::AwaitingDelivery && refusal.is_some() {
            if refusal.as_deref() == Some("CHAR_CMD_INTENT_EXPIRED")
                && ((l.currency == Currency::Gold
                    && self.legacy_character_payout_expired(&mut tx, &l).await?)
                    || super::characters::retire_legacy_settlement_bind(
                        self.authority(),
                        &mut tx,
                        id,
                    )
                    .await?)
            {
                sqlx::query(
                    "UPDATE bazaar_authority_assets SET refusal_code=NULL WHERE listing_id=$1",
                )
                .bind(id)
                .execute(&mut *tx)
                .await?;
            } else {
                self.compensate_bind(&mut tx, &l).await?;
                tx.commit().await?;
                return Ok(());
            }
        }
        if l.state == State::AwaitingDelivery {
            // Retire a hold only with proof of an irreversible handoff. The row
            // lock serializes staff suspension, and failure rolls back the deletion.
            let held = sqlx::query("DELETE FROM bazaar_moderation_holds WHERE listing_id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                != 0;
            if held {
                if l.currency == Currency::Coins {
                    self.core(None)
                        .complete_delivery_in(&mut tx, &l)
                        .await
                        .map_err(core_error)?;
                    tx.commit().await?;
                    return Ok(());
                }
                let sale = super::gold::sale(&mut tx, id).await?;
                if !self
                    .authority()
                    .delivered(&mut tx, &sale)
                    .await
                    .map_err(core_error)?
                {
                    return Ok(());
                }
            }
        }
        if l.kind == Kind::Item && l.state == State::Cancelled {
            self.stage_return(&mut tx, &l).await?;
            tx.commit().await?;
            return Ok(());
        }
        if l.currency == Currency::Gold && l.state != State::Draft {
            self.advance_gold(&mut tx, &l).await?;
            tx.commit().await?;
            return Ok(());
        }
        match l.state {
            State::Draft => {
                let binding: &str = row.try_get("input_binding")?;
                let selection = binding.trim_start().starts_with('{');
                // A delayed publication still gets its full duration. Give the seller
                // another day after the provisional end to renew listing permission.
                let mut cancelling = cancelling;
                if !cancelling {
                    let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
                        .fetch_one(&mut *tx)
                        .await?;
                    if !selection {
                        cancelling = now >= l.ends_at;
                    } else if now - l.ends_at >= Duration::DAY
                        && !self
                            .accounts(Some(hash))
                            .state(&mut tx, l.owner)
                            .await
                            .map_err(core_error)?
                            .is_some_and(|state| state.allows_listing())
                    {
                        // Resume and advance lock the same listing. Persist the choice
                        // with the first return intent, including while awaiting proof.
                        sqlx::query("UPDATE bazaar_authority_assets SET cancel_requested=true WHERE listing_id=$1")
                            .bind(id).execute(&mut *tx).await?;
                        cancelling = true;
                    }
                }
                if cancelling
                    && self
                        .authority()
                        .cancellation_ready(&mut tx, &l)
                        .await
                        .map_err(core_error)?
                {
                    self.finish_cancellation(&mut tx, &l).await?;
                    tx.commit().await?;
                    return Ok(());
                }
                if cancelling
                    && l.kind == Kind::Item
                    && self
                        .latest(&mut tx, id, Command::Escrow)
                        .await?
                        .is_some_and(|(_, r)| r.committed)
                {
                    self.return_unsold(&mut tx, &l).await?;
                    tx.commit().await?;
                    return Ok(());
                }
                if l.kind == Kind::Character {
                    if lock_record(self.authority(), &mut tx, id).await?.is_none() {
                        return Ok(());
                    }
                    self.transfer(&mut tx, &l, "BAZAAR_LISTING_ESCROW", None)
                        .await?;
                }
                let ready = if cancelling {
                    self.authority().settlement_escrow_ready(&mut tx, &l).await
                } else {
                    self.authority().escrow_ready(&mut tx, &l).await
                };
                if !ready.map_err(core_error)? {
                    tx.commit().await?;
                    return Ok(());
                }
                if cancelling {
                    self.return_unsold(&mut tx, &l).await?;
                    tx.commit().await?;
                    return Ok(());
                }
                let state = self
                    .accounts(Some(hash))
                    .state(&mut tx, l.owner)
                    .await
                    .map_err(core_error)?
                    .ok_or(Error::Denied)?;
                if !state.allows_listing() {
                    return Err(Error::Denied);
                }
                // The immutable create request also covers drafts queued before this worker.
                let change = if selection {
                    let request: NewAuction =
                        serde_json::from_str(binding).map_err(|_| Error::Invalid)?;
                    crate::lifecycle::ListingChange::Publish(request.duration_days)
                } else {
                    crate::lifecycle::ListingChange::StateOnly
                };
                crate::lifecycle::write_listing_with(
                    &mut tx,
                    id,
                    crate::lifecycle::Event::Listing(State::Active),
                    change,
                )
                .await
                .map_err(core_error)?;
                tx.commit().await?;
            }
            State::Active => {
                if cancelling || l.leader.is_none() {
                    self.return_unsold(&mut tx, &l).await?;
                    tx.commit().await?;
                    return Ok(());
                }
                let tibia = crate::repository::tibia_funding(&mut tx, &l)
                    .await
                    .map_err(core_error)?;
                let escrow = if tibia {
                    None
                } else {
                    let Some(escrow) = self
                        .authority()
                        .settlement_escrow(&mut tx, &l)
                        .await
                        .map_err(core_error)?
                    else {
                        return Ok(());
                    };
                    Some(escrow)
                };
                let buyer = l.leader.ok_or(Error::Invalid)?;
                if !tibia && self.close_refused(&mut tx, &l, buyer).await? {
                    let reservation = l.reservation.ok_or(Error::Invalid)?;
                    CoinReservations {
                        authority: self.authority().clone(),
                    }
                    .release(&mut tx, reservation, buyer)
                    .await
                    .map_err(core_error)?;
                    clear_cancelled_leader(&mut tx, id).await?;
                    tx.commit().await?;
                    return Ok(());
                }
                if let Some(signed) = escrow.and_then(|proof| proof.signed_snapshot) {
                    self.config.current()?;
                    if !self
                        .authority()
                        .snapshot_signer_trusted(&mut tx, text(&signed, "kid")?)
                        .await?
                    {
                        return Ok(());
                    }
                }
                let mut settlement = tx.begin().await?;
                let result = if tibia {
                    self.close_tibia_auction(&mut settlement, &l).await
                } else {
                    self.core(None)
                        .settle_locked(&mut settlement, &l, &format!("close:{id}"))
                        .await
                        .map(|_| ())
                };
                match result {
                    Ok(_) => settlement.commit().await?,
                    Err(crate::Error::Overflow) => {
                        settlement.rollback().await?;
                        let buyer = l.leader.ok_or(Error::Invalid)?;
                        let reservation = l.reservation.ok_or(Error::Invalid)?;
                        CoinReservations {
                            authority: self.authority().clone(),
                        }
                        .release(&mut tx, reservation, buyer)
                        .await
                        .map_err(core_error)?;
                        sqlx::query("UPDATE bazaar_authority_assets SET cancel_requested=true,refusal_code='SELLER_BALANCE_OVERFLOW' WHERE listing_id=$1").bind(id).execute(&mut *tx).await?;
                        clear_cancelled_leader(&mut tx, id).await?;
                    }
                    Err(e) => return Err(core_error(e)),
                }
                tx.commit().await?;
            }
            State::AwaitingDelivery => {
                let sale: Settlement =
                    sqlx::query_as("SELECT * FROM bazaar_settlements WHERE listing_id=$1")
                        .bind(id)
                        .fetch_one(&mut *tx)
                        .await?;
                if l.kind == Kind::Character {
                    sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
                        .execute(&mut *tx)
                        .await?;
                }
                if sale.currency == Currency::Coins {
                    CoinReservations {
                        authority: self.authority().clone(),
                    }
                    .handoff_capacity(&mut tx, &sale)
                    .await
                    .map_err(core_error)?;
                }
                if l.kind == Kind::Character {
                    if sale.currency == Currency::Coins
                        && self.authority().handoff_unissued(&mut tx, id).await?
                    {
                        check_handoff_payer(&mut tx, sale.buyer).await?;
                    }
                    self.transfer(&mut tx, &l, "BAZAAR_SETTLEMENT", Some(&sale))
                        .await?;
                } else {
                    let Some((_, escrow)) = self.latest(&mut tx, id, Command::Escrow).await? else {
                        return Err(Error::Unavailable);
                    };
                    if !escrow.committed {
                        return Err(Error::Denied);
                    }
                    let d = escrow.value.get("result_data").ok_or(Error::Invalid)?;
                    let destination:Uuid=sqlx::query_scalar("SELECT character_id FROM bazaar_authority_destinations WHERE listing_id=$1 AND buyer=$2").bind(id).bind(sale.buyer).fetch_optional(&mut *tx).await?.ok_or(Error::Unavailable)?;
                    self.issue(
                        &mut tx,
                        &l,
                        l.owner,
                        None,
                        Command::Deliver,
                        sale.id,
                        vec![
                            (
                                "escrow_id",
                                d.get("escrow_id").ok_or(Error::Invalid)?.clone(),
                            ),
                            (
                                "expected_escrow_revision",
                                d.get("escrow_revision").ok_or(Error::Invalid)?.clone(),
                            ),
                            ("buyer_account_id", string(sale.buyer)),
                            ("buyer_character_id", string(destination)),
                            ("escrow_receipt_digest", string(escrow.digest())),
                            ("sale_id", string(sale.id)),
                            ("funding", funding(&sale)),
                        ],
                    )
                    .await?;
                }
                tx.commit().await?;
                self.core(None)
                    .complete_delivery(id)
                    .await
                    .map_err(core_error)?;
            }
            State::Completed | State::Cancelled if l.kind == Kind::Character => {
                self.unlock(&mut tx, &l).await?;
                tx.commit().await?;
            }
            _ => {}
        }
        Ok(())
    }
    async fn compensate_delivery(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        l: &Listing,
    ) -> Result<(), Error> {
        if l.kind != Kind::Item || !self.authority().delivery_refused(tx, l.id).await? {
            return Err(Error::Unavailable);
        }
        self.return_settled(tx, l).await
    }
    pub(super) async fn return_settled(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        l: &Listing,
    ) -> Result<(), Error> {
        if l.kind == Kind::Character {
            self.transfer(tx, l, "BAZAAR_ESCROW_RETURN", None).await?;
        } else {
            let Some((_, escrow)) = self.latest(tx, l.id, Command::Escrow).await? else {
                return Err(Error::Unavailable);
            };
            let d = escrow.value.get("result_data").ok_or(Error::Invalid)?;
            self.issue(
                tx,
                l,
                l.owner,
                None,
                Command::Return,
                l.id,
                vec![
                    (
                        "escrow_id",
                        d.get("escrow_id").ok_or(Error::Invalid)?.clone(),
                    ),
                    (
                        "expected_escrow_revision",
                        d.get("escrow_revision").ok_or(Error::Invalid)?.clone(),
                    ),
                    (
                        "seller_character_id",
                        d.get("seller_character_id").ok_or(Error::Invalid)?.clone(),
                    ),
                    ("escrow_receipt_digest", string(escrow.digest())),
                ],
            )
            .await?;
        }
        if !self.authority().compensation_ready(tx, l).await? || !self.refund(tx, l).await? {
            return Ok(());
        }
        self.authority().finish_compensation(tx, l).await?;
        if l.kind == Kind::Character {
            self.unlock(tx, l).await?;
        }
        Ok(())
    }
    /// A terminally refused settlement Bind made no transfer executable. Retire
    /// that attempt, return the Character from escrow to the seller, and only
    /// once the return is proven release the buyer's funds, close and unlock.
    async fn compensate_bind(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        l: &Listing,
    ) -> Result<(), Error> {
        if l.kind != Kind::Character || l.state != State::AwaitingDelivery {
            return Err(Error::Unavailable);
        }
        // Any other refusal keeps its recorded code and stays for the operator.
        let Some((bind, transfer)) = self.authority().settlement_bind_refused(tx, l.id).await?
        else {
            return Ok(());
        };
        self.retire_refused_bind(tx, bind, transfer).await?;
        self.return_settled(tx, l).await
    }
    pub(super) async fn retire_refused_bind(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        bind: Uuid,
        transfer: Uuid,
    ) -> Result<(), Error> {
        sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
            .execute(&mut **tx)
            .await?;
        crate::lifecycle::retire_transfer(
            tx,
            transfer,
            bind,
            self.authority().fence.recovery_generation,
        )
        .await?;
        Ok(())
    }
    /// Release the buyer's funds after a proven compensation. Returns false
    /// while a Gold release is still awaiting its Game receipt.
    async fn refund(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        l: &Listing,
    ) -> Result<bool, Error> {
        if l.currency == Currency::Gold {
            let sale = super::gold::sale(tx, l.id).await?;
            let hold = super::gold::current_hold(self.authority(), tx, l.id, sale.buyer, None)
                .await?
                .ok_or(Error::Unavailable)?;
            if hold.amount != 0 {
                self.gold_release(tx, l, sale.buyer, hold.amount, "TERMINAL_REFUSAL", sale.id)
                    .await?;
                return Ok(false);
            }
        } else {
            let sale: Settlement =
                sqlx::query_as("SELECT * FROM bazaar_settlements WHERE listing_id=$1")
                    .bind(l.id)
                    .fetch_one(&mut **tx)
                    .await?;
            use crate::Reservations;
            CoinReservations {
                authority: self.authority().clone(),
            }
            .release(tx, sale.reservation, sale.buyer)
            .await
            .map_err(core_error)?;
        }
        Ok(true)
    }
    pub(super) async fn transfer(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        l: &Listing,
        purpose: &str,
        sale: Option<&Settlement>,
    ) -> Result<(), Error> {
        if purpose == "BAZAAR_LISTING_ESCROW" {
            let closing: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM bazaar_game_outbox WHERE listing_id=$1 AND command='UnlockBazaarCharacter')
                     OR EXISTS(SELECT 1 FROM bazaar_authority_assets WHERE listing_id=$1 AND refusal_code IS NOT NULL)",
            )
            .bind(l.id)
            .fetch_one(&mut **tx)
            .await?;
            if closing {
                return Err(Error::Denied);
            }
        }
        let existing =
            super::characters::reconcile_transfer(self.authority(), tx, l.id, purpose).await?;
        if l.currency == Currency::Coins && purpose != "BAZAAR_ESCROW_RETURN" {
            let needs_new_wire: bool = sqlx::query_scalar(
                "SELECT mature_coin_funding AND NOT EXISTS (
                     SELECT FROM bazaar_game_outbox
                     WHERE listing_id=$1 AND command='BindBazaarCharacterTransfer'
                       AND intent::jsonb->>'transfer_operation_id'=$2
                 ) FROM bazaar_listings WHERE id=$1",
            )
            .bind(l.id)
            .bind(existing.map(|operation| operation.to_string()))
            .fetch_one(&mut **tx)
            .await?;
            if needs_new_wire {
                // The stored legacy binding remains replayable. A new maturity
                // handoff needs the peer-selected funding and receipt codec.
                return Err(Error::Unavailable);
            }
        }
        let operation = if let Some(operation) = existing {
            operation
        } else {
            let Some((lock, _, _)) = lock_record(self.authority(), tx, l.id).await? else {
                return Err(Error::Unavailable);
            };
            let escrow = self.config.escrow_account.ok_or(Error::Unavailable)?;
            let (from, to) = match purpose {
                "BAZAAR_LISTING_ESCROW" => (l.owner, escrow),
                "BAZAAR_SETTLEMENT" => (escrow, sale.ok_or(Error::Invalid)?.buyer),
                "BAZAAR_ESCROW_RETURN" => (escrow, l.owner),
                _ => return Err(Error::Invalid),
            };
            if purpose != "BAZAAR_LISTING_ESCROW"
                && proof(self.authority(), tx, l.id, "BAZAAR_LISTING_ESCROW")
                    .await?
                    .is_none()
            {
                return Err(Error::Unavailable);
            }
            sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
                .execute(&mut **tx)
                .await?;
            let revision: i64 = sqlx::query_scalar(
                "SELECT nextval(pg_get_serial_sequence('character_commands','source_revision'))",
            )
            .fetch_one(&mut **tx)
            .await?;
            if revision <= 0 {
                return Err(Error::Unavailable);
            }
            let issued = now(tx).await?;
            let initial_return: Option<Uuid> = if purpose == "BAZAAR_ESCROW_RETURN" {
                sqlx::query_scalar(
                    "SELECT a.return_operation FROM bazaar_auction_annulments a
                     WHERE a.listing_id=$1 AND NOT EXISTS (
                         SELECT 1 FROM bazaar_all_transfers t WHERE t.operation_id=a.return_operation
                     )",
                ).bind(l.id).fetch_optional(&mut **tx).await?
            } else {
                None
            };
            let operation = initial_return.unwrap_or_else(oteryn_core::new_id);
            let decision = oteryn_core::new_id();
            let binding = Value::Object(vec![
                (
                    "character_id".into(),
                    lock.value
                        .get("character_id")
                        .ok_or(Error::Invalid)?
                        .clone(),
                ),
                ("expected_from_account_id".into(), string(from)),
                ("to_account_id".into(), string(to)),
                ("purpose".into(), string(purpose)),
            ]);
            let Value::Object(fields) = binding.clone() else {
                return Err(Error::Invalid);
            };
            let mut fields_all = vec![
                ("contract_version".into(), Value::Unsigned(1)),
                ("command".into(), string("TransferCharacterOwnership")),
                ("variant".into(), string("PLATFORM_BAZAAR_TRANSFER")),
                (
                    "issuer_authority".into(),
                    string("OTERYN_PLATFORM_CHARACTER_AUTHORITY"),
                ),
                ("issuer_decision_id".into(), string(decision)),
                ("source_revision".into(), string(revision)),
                ("operation_id".into(), string(operation)),
            ];
            fields_all.extend(fields);
            fields_all.extend([
                ("issued_at_source".into(), string(issued)),
                ("expires_at_source".into(), string(issued + 300)),
                ("audience".into(), string("OTERYN_GAME_CHARACTER_AUTHORITY")),
            ]);
            let intent = String::from_utf8(
                canonical::encode(&Value::Object(fields_all)).map_err(|_| Error::Invalid)?,
            )
            .map_err(|_| Error::Invalid)?;
            let binding =
                String::from_utf8(canonical::encode(&binding).map_err(|_| Error::Invalid)?)
                    .map_err(|_| Error::Invalid)?;
            crate::lifecycle::stage_transfer(
                tx,
                crate::lifecycle::TransferStage {
                    operation,
                    listing: l.id,
                    purpose,
                    decision,
                    revision,
                    intent: &intent,
                    digest: &digest(intent.as_bytes()),
                    binding: &binding,
                    fence: self.authority().fence,
                },
            )
            .await?;
            operation
        };
        let transfer = staged(self.authority(), tx, operation).await?;
        let raw = canonical::encode(&transfer).map_err(|_| Error::Invalid)?;
        if transfer_published(tx, operation, &raw).await? {
            return Ok(());
        }
        let (_, lock, signed) = lock_record(self.authority(), tx, l.id)
            .await?
            .ok_or(Error::Unavailable)?;
        let facts = lock.value.get("result_data").ok_or(Error::Invalid)?;
        let status = self
            .authority()
            .projection(tx, "STATUS", l.id)
            .await?
            .ok_or(Error::Unavailable)?;
        let funding_value = if let Some(s) = sale {
            if s.currency == Currency::Gold {
                let revision: String = sqlx::query_scalar(
                    "SELECT hold_revision::text FROM bazaar_authority_gold_sales WHERE id=$1",
                )
                .bind(s.id)
                .fetch_one(&mut **tx)
                .await?;
                Value::Object(vec![
                    ("currency".into(), string("GOLD")),
                    ("reservation_id".into(), string(s.reservation)),
                    ("hold_revision".into(), string(revision)),
                    ("gross_amount".into(), string(s.amount)),
                ])
            } else {
                funding(s)
            }
        } else {
            Value::Null
        };
        self.issue(
            tx,
            l,
            l.owner,
            None,
            Command::Bind,
            operation,
            vec![
                (
                    "character_id",
                    transfer.get("character_id").ok_or(Error::Invalid)?.clone(),
                ),
                (
                    "lock_id",
                    facts.get("lock_id").ok_or(Error::Invalid)?.clone(),
                ),
                (
                    "expected_lock_revision",
                    status
                        .get("custody_revision")
                        .ok_or(Error::Invalid)?
                        .clone(),
                ),
                ("transfer_operation_id", string(operation)),
                ("transfer_binding_digest", string(digest(&raw))),
                ("purpose", string(purpose)),
                ("sale_id", sale.map_or(Value::Null, |s| string(s.id))),
                ("funding", funding_value),
            ],
        )
        .await?;
        let bind:Option<Uuid>=sqlx::query_scalar("SELECT operation_id FROM bazaar_game_outbox WHERE listing_id=$1 AND command='BindBazaarCharacterTransfer' AND intent::jsonb->>'transfer_operation_id'=$2").bind(l.id).bind(operation.to_string()).fetch_optional(&mut **tx).await?;
        let Some(bind) = bind else {
            return Err(Error::Unavailable);
        };
        let Some((intent, receipt)) = self.authority().retained(tx, bind).await? else {
            return Ok(());
        };
        if !receipt.committed {
            return Err(Error::Denied);
        }
        if !self.authority().fresh(tx).await? {
            return Err(Error::Unavailable);
        }
        super::characters::verify_bound_custody(&status, &intent, &receipt, &signed)?;
        if let Some(sale) = sale.filter(|sale| sale.currency == Currency::Coins) {
            check_handoff_payer(tx, sale.buyer).await?;
        }
        publish_transfer(tx, l.id, purpose, operation, &transfer, &raw).await
    }
    pub(super) async fn unlock(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        l: &Listing,
    ) -> Result<(), Error> {
        let Some((_, lock, _)) = lock_record(self.authority(), tx, l.id).await? else {
            return Err(Error::Unavailable);
        };
        let facts = lock.value.get("result_data").ok_or(Error::Invalid)?;
        let status = self
            .authority()
            .projection(tx, "STATUS", l.id)
            .await?
            .ok_or(Error::Unavailable)?;
        self.issue(
            tx,
            l,
            l.owner,
            None,
            Command::Unlock,
            l.id,
            vec![
                (
                    "character_id",
                    facts.get("character_id").ok_or(Error::Invalid)?.clone(),
                ),
                (
                    "lock_id",
                    facts.get("lock_id").ok_or(Error::Invalid)?.clone(),
                ),
                (
                    "expected_lock_revision",
                    status
                        .get("custody_revision")
                        .ok_or(Error::Invalid)?
                        .clone(),
                ),
            ],
        )
        .await?;
        Ok(())
    }
    // Called only for an expired active auction under the listing, party and
    // issuer locks. Persist the return decision before waiting for Game so a
    // later account reinstatement cannot send the auction down both paths.
    pub(super) async fn close_refused(
        &self,
        tx: &mut PgConnection,
        listing: &Listing,
        buyer: Uuid,
    ) -> Result<bool, Error> {
        let accounts = self.accounts(None);
        let mut refused = false;
        for actor in [listing.owner, buyer] {
            refused |= !accounts
                .state(tx, actor)
                .await
                .map_err(core_error)?
                .is_some_and(|state| state.allows_trade());
        }
        if !refused {
            return Ok(false);
        }
        if listing.form != Form::Auction
            || !self.authority().handoff_unissued(tx, listing.id).await?
        {
            return Err(Error::Denied);
        }
        for actor in [listing.owner, buyer] {
            if !accounts.safe_return(tx, actor).await.map_err(core_error)? {
                return Err(Error::Denied);
            }
        }
        let other_obligations: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM bazaar_settlements WHERE listing_id=$1)
                 OR EXISTS(SELECT 1 FROM bazaar_item_sales WHERE listing_id=$1)
                 OR EXISTS(SELECT 1 FROM bazaar_authority_gold_sales WHERE listing_id=$1)
                 OR EXISTS(SELECT 1 FROM bazaar_offers WHERE listing_id=$1 AND state='pending')",
        )
        .bind(listing.id)
        .fetch_one(&mut *tx)
        .await?;
        if other_obligations {
            return Err(Error::Denied);
        }
        sqlx::query(
            "UPDATE bazaar_authority_assets SET cancel_requested=true,
                refusal_code='CLOSE_PARTICIPANT_INELIGIBLE' WHERE listing_id=$1",
        )
        .bind(listing.id)
        .execute(tx)
        .await?;
        Ok(true)
    }

    pub(super) async fn return_unsold(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        l: &Listing,
    ) -> Result<(), Error> {
        if l.leader.is_some() {
            return Err(Error::Denied);
        }
        if l.state == State::Active && l.form == Form::Auction {
            sqlx::query(
                "UPDATE bazaar_authority_assets SET close_reason='unsold'
                 WHERE listing_id=$1 AND close_reason IS NULL AND NOT cancel_requested
                   AND refusal_code IS NULL AND $2<=clock_timestamp()
                   AND NOT EXISTS (SELECT FROM bazaar_funding_reversals WHERE listing_id=$1)
                   AND NOT EXISTS (SELECT FROM bazaar_bids WHERE listing_id=$1)",
            )
            .bind(l.id)
            .bind(l.ends_at)
            .execute(&mut **tx)
            .await?;
        }
        self.stage_return(tx, l).await?;
        if self
            .authority()
            .cancellation_ready(tx, l)
            .await
            .map_err(core_error)?
        {
            self.finish_cancellation(tx, l).await?;
            if l.kind == Kind::Character && l.form == Form::Auction && l.state == State::Active {
                // Once custody is proven, the legacy expiry no longer describes this listing.
                sqlx::query(
                    "UPDATE bazaar_authority_assets SET refusal_code=NULL
                     WHERE listing_id=$1 AND NOT cancel_requested
                       AND refusal_code='CHAR_CMD_INTENT_EXPIRED'",
                )
                .bind(l.id)
                .execute(&mut **tx)
                .await?;
            }
        }
        Ok(())
    }
    pub(super) async fn stage_return(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        l: &Listing,
    ) -> Result<(), Error> {
        if l.kind == Kind::Character {
            self.transfer(tx, l, "BAZAAR_ESCROW_RETURN", None).await?;
        } else {
            let Some((_, escrow)) = self.latest(tx, l.id, Command::Escrow).await? else {
                return Err(Error::Unavailable);
            };
            let d = escrow.value.get("result_data").ok_or(Error::Invalid)?;
            self.issue(
                tx,
                l,
                l.owner,
                None,
                Command::Return,
                l.id,
                vec![
                    (
                        "escrow_id",
                        d.get("escrow_id").ok_or(Error::Invalid)?.clone(),
                    ),
                    (
                        "expected_escrow_revision",
                        d.get("escrow_revision").ok_or(Error::Invalid)?.clone(),
                    ),
                    (
                        "seller_character_id",
                        d.get("seller_character_id").ok_or(Error::Invalid)?.clone(),
                    ),
                    ("escrow_receipt_digest", string(escrow.digest())),
                ],
            )
            .await?;
        }
        Ok(())
    }

    async fn recover_refused_character(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        listing: &Listing,
        refusal: &str,
    ) -> Result<(), Error> {
        match self.refused_character_custody(tx, listing, refusal).await? {
            RefusedCharacterCustody::RejectedClosed | RefusedCharacterCustody::UnlockedClosed => {
                if listing.state == State::Draft {
                    self.cancel_listing(tx, listing.id).await?;
                }
            }
            RefusedCharacterCustody::SellerLock => self.unlock(tx, listing).await?,
            RefusedCharacterCustody::RejectedBind { bind, transfer } => {
                self.retire_refused_bind(tx, bind, transfer).await?;
                self.unlock(tx, listing).await?;
            }
            RefusedCharacterCustody::ExpiredBind { bind, transfer } => {
                self.retire_refused_bind(tx, bind, transfer).await?;
                if super::characters::cancelling_legacy_escrow_expiry(tx, listing.id).await? {
                    self.unlock(tx, listing).await?;
                } else {
                    sqlx::query(
                        "UPDATE bazaar_authority_assets SET refusal_code=NULL WHERE listing_id=$1",
                    )
                    .bind(listing.id)
                    .execute(&mut **tx)
                    .await?;
                    // Stage the retry before releasing the listing lock to cancellation.
                    self.transfer(tx, listing, "BAZAAR_LISTING_ESCROW", None)
                        .await?;
                }
            }
            RefusedCharacterCustody::Escrowed => self.stage_return(tx, listing).await?,
            RefusedCharacterCustody::UnpublishedBind { bind, transfer } => {
                crate::lifecycle::report_refused_unpublished_bind(
                    tx,
                    listing.id,
                    bind,
                    transfer,
                    self.authority().fence.recovery_generation,
                )
                .await?;
            }
            RefusedCharacterCustody::Fenced => {}
        }
        Ok(())
    }

    async fn refused_character_custody(
        &self,
        db: &mut PgConnection,
        listing: &Listing,
        refusal: &str,
    ) -> Result<RefusedCharacterCustody, Error> {
        use RefusedCharacterCustody::*;
        let locks: Vec<Uuid> = sqlx::query_scalar(
            "SELECT o.operation_id FROM bazaar_game_outbox o
             WHERE o.listing_id=$1 AND o.command='LockBazaarCharacter'
               AND (EXISTS(SELECT 1 FROM bazaar_authority_dispatch d WHERE d.operation_id=o.operation_id)
                 OR EXISTS(SELECT 1 FROM bazaar_authority_receipts r WHERE r.operation_id=o.operation_id)
                 OR EXISTS(SELECT 1 FROM bazaar_authority_conflicts c WHERE c.operation_id=o.operation_id))",
        )
        .bind(listing.id)
        .fetch_all(&mut *db)
        .await?;
        let mut acquired = None;
        for operation in locks {
            let Some((_, receipt)) = self.authority().retained(db, operation).await? else {
                return Ok(Fenced);
            };
            if receipt.committed && acquired.replace(receipt).is_some() {
                return Ok(Fenced);
            }
        }
        let no_transfer = super::characters::never_transferred(db, listing.id).await?;
        let Some(lock) = acquired else {
            return Ok(if no_transfer { RejectedClosed } else { Fenced });
        };
        let lock_id = lock
            .value
            .get("result_data")
            .and_then(|data| data.get("lock_id"));
        if self
            .latest(db, listing.id, Command::Unlock)
            .await?
            .is_some_and(|(_, receipt)| {
                receipt.committed
                    && lock_id.is_some()
                    && receipt
                        .value
                        .get("result_data")
                        .and_then(|data| data.get("lock_id"))
                        == lock_id
            })
        {
            return Ok(UnlockedClosed);
        }
        if no_transfer {
            return Ok(SellerLock);
        }
        if refusal == "CHAR_CMD_INTENT_EXPIRED" {
            sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
                .execute(&mut *db)
                .await?;
            if let Some((bind, transfer)) =
                self.authority().expired_escrow_bind(db, listing.id).await?
            {
                return Ok(ExpiredBind { bind, transfer });
            }
        }
        if let Some((bind, transfer)) = self
            .authority()
            .bind_refused(db, listing.id, "BAZAAR_LISTING_ESCROW")
            .await?
        {
            return Ok(RejectedBind { bind, transfer });
        }
        if proof(self.authority(), db, listing.id, "BAZAAR_LISTING_ESCROW")
            .await?
            .is_some()
        {
            return Ok(
                if self
                    .authority()
                    .cancellation_ready(db, listing)
                    .await
                    .map_err(core_error)?
                {
                    SellerLock
                } else {
                    Escrowed
                },
            );
        }
        let unpublished: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT o.operation_id,t.operation_id FROM bazaar_all_transfers t
             JOIN bazaar_game_outbox o ON o.listing_id=t.listing_id AND o.command='BindBazaarCharacterTransfer'
                  AND o.intent::jsonb->>'transfer_operation_id'=t.operation_id::text
             WHERE t.listing_id=$1 AND t.purpose='BAZAAR_LISTING_ESCROW'
               AND NOT EXISTS(SELECT 1 FROM character_commands c WHERE c.id=t.operation_id)
             ORDER BY o.source_revision DESC",
        ).bind(listing.id).fetch_all(&mut *db).await?;
        for (bind, transfer) in unpublished {
            if self
                .authority()
                .retained(db, bind)
                .await?
                .is_some_and(|(_, receipt)| receipt.committed)
            {
                return Ok(UnpublishedBind { bind, transfer });
            }
        }
        Ok(Fenced)
    }

    async fn finish_cancellation(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        l: &Listing,
    ) -> Result<(), Error> {
        if l.kind == Kind::Character {
            self.unlock(tx, l).await?;
        }
        self.cancel_listing(tx, l.id).await
    }

    async fn cancel_listing(&self, db: &mut PgConnection, listing: Uuid) -> Result<(), Error> {
        crate::lifecycle::write_listing(
            db,
            listing,
            crate::lifecycle::Event::Listing(State::Cancelled),
        )
        .await
        .map_err(core_error)
    }
}
pub(super) async fn clear_cancelled_leader(
    db: &mut PgConnection,
    listing: Uuid,
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE bazaar_listings SET leader=NULL,leader_max=NULL,reservation=NULL,updated_at=now()
         WHERE id=$1",
    )
    .bind(listing)
    .execute(db)
    .await?;
    Ok(())
}

async fn check_handoff_payer(db: &mut PgConnection, buyer: Uuid) -> Result<(), Error> {
    oteryn_wallet::check_payer_in(db, buyer)
        .await
        .map_err(super::super::coin_ports::wallet_error)
        .map_err(core_error)
}

fn funding(s: &Settlement) -> Value {
    Value::Object(vec![
        ("currency".into(), string("COINS")),
        ("reservation_id".into(), string(s.reservation)),
        ("hold_revision".into(), Value::Null),
        ("gross_amount".into(), string(s.amount)),
    ])
}

pub(crate) async fn listing_batch(pool: &PgPool, generation: u64) -> Result<Vec<Uuid>, Error> {
    let cursor = crate::scheduling::cursor(pool, "listings").await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT l.id FROM bazaar_listings l JOIN bazaar_authority_assets a ON a.listing_id=l.id
         WHERE l.state='awaiting_delivery'
            OR (l.state='annulled' AND NOT EXISTS (
                  SELECT 1 FROM bazaar_game_outbox o JOIN bazaar_authority_receipts r USING(operation_id)
                  WHERE o.listing_id=l.id AND o.command='UnlockBazaarCharacter'
                    AND r.outcome='COMMITTED' AND r.recovery_generation=$1::text::numeric
                    AND NOT EXISTS(SELECT 1 FROM bazaar_authority_conflicts c WHERE c.operation_id=o.operation_id)
                    AND EXISTS(SELECT 1 FROM bazaar_authority_decisions d
                        WHERE d.operation_id=o.operation_id AND d.recovery_generation=r.recovery_generation)
                ))
            OR (l.state='draft' AND (a.refusal_code IS NULL OR (l.kind='character' AND EXISTS(
                SELECT 1 FROM bazaar_game_outbox o WHERE o.listing_id=l.id
                 AND o.command IN ('LockBazaarCharacter','BindBazaarCharacterTransfer')
            )) OR EXISTS(
                SELECT 1 FROM bazaar_game_outbox o WHERE o.listing_id=l.id
                 AND o.command IN ('ReturnBazaarItem','UnlockBazaarCharacter','PayoutBazaarGold')
            )))
            OR (l.state='active' AND (l.ends_at<=now() OR a.cancel_requested)
                AND (a.cancel_requested OR NOT EXISTS (SELECT 1 FROM bazaar_auction_payment_windows p
                                WHERE p.listing_id=l.id AND p.deadline>now()
                                  AND p.original_reserve<p.price AND p.price<=$3))
                AND (a.refusal_code IS NULL OR a.cancel_requested OR EXISTS(
                    SELECT 1 FROM bazaar_game_outbox o WHERE o.listing_id=l.id
                     AND (o.command IN ('ReturnBazaarItem','UnlockBazaarCharacter','PayoutBazaarGold')
                          OR (l.kind='character' AND l.form='auction' AND l.leader IS NULL
                              AND a.refusal_code='CHAR_CMD_INTENT_EXPIRED'
                              AND o.command='BindBazaarCharacterTransfer'
                              AND o.intent::jsonb->>'purpose'='BAZAAR_ESCROW_RETURN'))
                )))
            OR (l.kind='item' AND l.state='cancelled' AND EXISTS(
                SELECT 1 FROM bazaar_game_outbox o
                JOIN bazaar_authority_receipts r USING(operation_id)
                JOIN bazaar_authority_decisions d
                  ON d.operation_id=o.operation_id AND d.recovery_generation=r.recovery_generation
                JOIN bazaar_game_projections p
                  ON p.source_authority=d.source_authority AND p.kind='STATUS' AND p.subject=l.id
                 WHERE o.listing_id=l.id AND o.command='EscrowBazaarItem'
                   AND r.recovery_generation=$1::text::numeric AND r.outcome='COMMITTED'
                   AND NOT EXISTS(SELECT 1 FROM bazaar_authority_conflicts c WHERE c.operation_id=o.operation_id)
                   AND p.projection_epoch=(SELECT projection_epoch FROM bazaar_game_issuer WHERE singleton)
                   AND p.canonical_body::jsonb->>'state'='ESCROWED'
                   AND NOT EXISTS(SELECT 1 FROM bazaar_game_quarantine q
                       WHERE q.source_authority=p.source_authority AND q.kind=p.kind AND q.subject=p.subject)
            ))
            OR (l.kind='character' AND l.state IN ('completed','cancelled') AND (
                ((l.state='completed' OR a.refusal_code IS NULL)
                 AND (a.refusal_code IS NULL OR EXISTS(
                    SELECT 1 FROM bazaar_game_outbox o WHERE o.listing_id=l.id
                     AND o.command IN ('ReturnBazaarItem','UnlockBazaarCharacter','PayoutBazaarGold')
                 ))
                 AND NOT EXISTS(
                    SELECT 1 FROM bazaar_game_outbox o JOIN bazaar_authority_receipts r USING(operation_id)
                    WHERE o.listing_id=l.id AND o.command='UnlockBazaarCharacter'
                      AND r.outcome='COMMITTED' AND r.recovery_generation=$1::text::numeric
                      AND NOT EXISTS(SELECT 1 FROM bazaar_authority_conflicts c WHERE c.operation_id=o.operation_id)
                      AND EXISTS(SELECT 1 FROM bazaar_authority_decisions d
                          WHERE d.operation_id=o.operation_id AND d.recovery_generation=r.recovery_generation)
                ))
                OR (l.state='cancelled' AND a.refusal_code IS NOT NULL AND EXISTS(
                    SELECT 1 FROM bazaar_game_outbox lock_intent
                    JOIN bazaar_authority_receipts acquired USING(operation_id)
                    WHERE lock_intent.listing_id=l.id AND lock_intent.command='LockBazaarCharacter'
                      AND acquired.outcome='COMMITTED' AND acquired.recovery_generation=$1::text::numeric
                      AND NOT EXISTS(SELECT 1 FROM bazaar_authority_conflicts c
                          WHERE c.operation_id=lock_intent.operation_id)
                      AND EXISTS(SELECT 1 FROM bazaar_authority_decisions d
                          WHERE d.operation_id=lock_intent.operation_id AND d.recovery_generation=acquired.recovery_generation)
                      AND NOT EXISTS(
                          SELECT 1 FROM bazaar_game_outbox unlock_intent
                          JOIN bazaar_authority_receipts released USING(operation_id)
                          WHERE unlock_intent.listing_id=l.id AND unlock_intent.command='UnlockBazaarCharacter'
                            AND released.outcome='COMMITTED' AND released.recovery_generation=acquired.recovery_generation
                            AND released.receipt::jsonb->'result_data'->>'lock_id'=acquired.receipt::jsonb->'result_data'->>'lock_id'
                            AND NOT EXISTS(SELECT 1 FROM bazaar_authority_conflicts c
                                WHERE c.operation_id=unlock_intent.operation_id)
                            AND EXISTS(SELECT 1 FROM bazaar_authority_decisions d
                                WHERE d.operation_id=unlock_intent.operation_id AND d.recovery_generation=released.recovery_generation)
                      )
                ))
            ))
         ORDER BY (l.id <= $2),l.id LIMIT 24",
    )
    .bind(generation.to_string())
    .bind(cursor)
    .bind(oteryn_wallet::MAX_BALANCE)
    .fetch_all(pool)
    .await?;
    if let Some(last) = ids.last() {
        crate::scheduling::advance(pool, "listings", *last).await?;
    }
    Ok(ids)
}

async fn transfer_published(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    operation: Uuid,
    raw: &[u8],
) -> Result<bool, Error> {
    let existing: Option<String> =
        sqlx::query_scalar("SELECT intent_json FROM character_commands WHERE id=$1")
            .bind(operation)
            .fetch_optional(&mut **tx)
            .await?;
    match existing {
        Some(existing) if existing.as_bytes() != raw => Err(Error::Conflict),
        Some(_) => Ok(true),
        None => Ok(false),
    }
}

pub(crate) async fn publish_transfer(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    listing: Uuid,
    purpose: &str,
    operation: Uuid,
    transfer: &Value,
    raw: &[u8],
) -> Result<(), Error> {
    if transfer_published(tx, operation, raw).await? {
        return Ok(());
    }
    sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
        .execute(&mut **tx)
        .await?;
    let revision = number(transfer, "source_revision")?;
    // Re-read the publication head on every retry. Legacy staged revisions
    // may be behind it: publish their original bytes for pending-list resync
    // and terminal reconciliation, never renumber a digest-bound operation.
    let _head: Option<i64> =
        sqlx::query_scalar("SELECT max(source_revision) FROM character_commands")
            .fetch_one(&mut **tx)
            .await?;
    let blocked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bazaar_current_transfers t WHERE t.source_revision<$1 AND (t.intent::jsonb->>'expires_at_source')::bigint>extract(epoch FROM clock_timestamp()) AND NOT EXISTS(SELECT 1 FROM character_commands c WHERE c.id=t.operation_id))").bind(i64::try_from(revision).map_err(|_|Error::Invalid)?).fetch_one(&mut **tx).await?;
    if blocked {
        return Err(Error::Unavailable);
    }
    let backlog: i64 =
        sqlx::query_scalar("SELECT count(*) FROM character_commands WHERE state='PENDING'")
            .fetch_one(&mut **tx)
            .await?;
    if backlog >= 40 {
        return Err(Error::Unavailable);
    }
    let row = sqlx::query(
        "SELECT decision_id,binding,intent FROM bazaar_all_transfers WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&mut **tx)
    .await?;
    crate::lifecycle::publish_transfer_intent(
        tx,
        crate::lifecycle::TransferPublication {
            operation,
            revision: i64::try_from(revision).map_err(|_| Error::Invalid)?,
            decision: row.try_get("decision_id")?,
            key: format!("bazaar-transfer:{listing}:{purpose}:{operation}"),
            from: id(text(transfer, "expected_from_account_id")?)?,
            to: id(text(transfer, "to_account_id")?)?,
            binding: row.try_get("binding")?,
            intent: row.try_get("intent")?,
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod fairness_tests {
    use super::*;
    #[tokio::test]
    async fn postgres_blocked_listing_and_gold_batches_rotate()
    -> Result<(), Box<dyn std::error::Error>> {
        let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
        let started = std::time::Instant::now();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?)
            .await?;
        oteryn_db::migrate(&pool).await?;
        sqlx::raw_sql("CREATE TEMP TABLE bazaar_listings (LIKE public.bazaar_listings INCLUDING DEFAULTS); CREATE TEMP TABLE bazaar_authority_assets (LIKE public.bazaar_authority_assets INCLUDING DEFAULTS); CREATE TEMP TABLE bazaar_authority_gold_bids (LIKE public.bazaar_authority_gold_bids INCLUDING DEFAULTS)").execute(&pool).await?;
        let mut ready = Uuid::nil();
        for _ in 0..25 {
            ready = Uuid::now_v7();
            sqlx::query("INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at) VALUES($1,$2,'item','auction','coins',100,false,'awaiting_delivery',now())")
                .bind(ready).bind(Uuid::now_v7()).execute(&pool).await?;
            sqlx::query("INSERT INTO bazaar_authority_assets(listing_id,request_id,world_id,seller_character_id,asset_id,expected_revision,session_hash,quantity,publication_consent,input_binding) VALUES($1,$1,$1,$1,$1,1,$2,1,true,'scheduler-test')")
                .bind(ready).bind([1_u8;32].as_slice()).execute(&pool).await?;
            sqlx::query("INSERT INTO bazaar_authority_gold_bids(request_id,listing_id,buyer,character_id,maximum,hold_operation_id) VALUES($1,$1,$1,$1,100,$1)")
                .bind(ready).execute(&pool).await?;
        }
        // A definitive delivery refusal remains schedulable for safe compensation.
        sqlx::query("UPDATE bazaar_authority_assets SET refusal_code='CHAR_CMD_BAZAAR_DESTINATION_UNAVAILABLE' WHERE listing_id=$1")
            .bind(ready).execute(&pool).await?;
        assert_eq!(listing_batch(&pool, 3).await?.len(), 24);
        assert!(listing_batch(&pool, 3).await?.contains(&ready));
        assert_eq!(
            super::super::gold_worker::gold_batch(&pool).await?.len(),
            24
        );
        assert!(
            super::super::gold_worker::gold_batch(&pool)
                .await?
                .contains(&ready)
        );
        eprintln!(
            "postgres_blocked_listing_and_gold_batches_rotate: {:?}",
            started.elapsed()
        );
        Ok(())
    }
}
