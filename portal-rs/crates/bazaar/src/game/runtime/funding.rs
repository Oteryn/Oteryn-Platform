use super::*;
use crate::{Evidence, Reservation, State, lifecycle::Event};
use oteryn_wallet::op_auth::{self, Binding, Effect};
use sqlx::{Acquire, Postgres, Transaction};

#[derive(sqlx::FromRow)]
struct PaymentWindow {
    buyer: Uuid,
    reservation: Uuid,
    price: i64,
    original_reserve: i64,
    deadline: OffsetDateTime,
    forfeit_key: Uuid,
}

fn funds(runtime: &Runtime) -> CoinReservations {
    CoinReservations {
        authority: runtime.authority().clone(),
    }
}

async fn wallet_locks(db: &mut PgConnection, buyer: Uuid, seller: Uuid) -> Result<(), sqlx::Error> {
    // Both identities and the issuer are already locked. Keep the Wallet
    // lock order even if a seller has lost eligibility since auction creation.
    let accounts = [buyer, seller];
    sqlx::query(
        "INSERT INTO wallet_accounts(account_id)
         SELECT account_id FROM unnest($1::uuid[]) AS ids(account_id) ORDER BY account_id
         ON CONFLICT DO NOTHING",
    )
    .bind(&accounts[..])
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "SELECT account_id FROM wallet_accounts WHERE account_id=ANY($1) ORDER BY account_id FOR UPDATE",
    ).bind(&accounts[..]).fetch_all(db).await?;
    Ok(())
}

async fn window(
    db: &mut PgConnection,
    listing: Uuid,
) -> Result<Option<PaymentWindow>, sqlx::Error> {
    sqlx::query_as("SELECT * FROM bazaar_auction_payment_windows WHERE listing_id=$1")
        .bind(listing)
        .fetch_optional(db)
        .await
}

async fn deadline_elapsed(
    db: &mut PgConnection,
    deadline: OffsetDateTime,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT clock_timestamp()>=$1")
        .bind(deadline)
        .fetch_one(db)
        .await
}

// The browser may have started confirming this operation before a restart.
pub(super) async fn has_operation(
    db: &mut PgConnection,
    request: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT FROM wallet_op_authorizations WHERE operation_id=$1)")
        .bind(request)
        .fetch_one(db)
        .await
}

#[derive(Debug, PartialEq, Eq)]
struct BidFunding {
    scoped: bool,
    automatic: bool,
}

impl BidFunding {
    // Only a consistent legacy bid can carry legacy terms. Any partial or
    // stale binding leaves the balance for a fresh scoped confirmation.
    fn resolve(evidence: Option<(bool, bool, bool)>) -> Self {
        let (consistent, scoped, approved) = evidence.unwrap_or_default();
        Self {
            scoped: !consistent || scoped,
            automatic: consistent && (!scoped || approved),
        }
    }
}

#[test]
fn automatic_funding_requires_consistent_bid_evidence() {
    let manual = BidFunding {
        scoped: true,
        automatic: false,
    };
    assert_eq!(BidFunding::resolve(None), manual);
    assert_eq!(BidFunding::resolve(Some((false, false, true))), manual);
    assert_eq!(BidFunding::resolve(Some((true, true, false))), manual);
    assert_eq!(
        BidFunding::resolve(Some((true, true, true))),
        BidFunding {
            scoped: true,
            automatic: true
        }
    );
    assert_eq!(
        BidFunding::resolve(Some((true, false, false))),
        BidFunding {
            scoped: false,
            automatic: true
        }
    );
}

async fn winning_bid_funding(
    db: &mut PgConnection,
    listing: &Listing,
    buyer: Uuid,
) -> Result<BidFunding, sqlx::Error> {
    // The latest accepted maximum for the winner determines the intent.
    // Existing funded bids without a proof keep their original terms.
    let funding = sqlx::query_as(
        "SELECT b.maximum IS NOT DISTINCT FROM $5 AND b.maximum >= $4
                  AND (r.request_id IS NULL OR (r.maximum=b.maximum AND r.listing_id=b.listing_id
                       AND r.buyer=b.account)) AS consistent,
             r.funding_authorization IS NOT NULL OR p.operation_id IS NOT NULL AS scoped,
             COALESCE(r.funding_authorization=p.operation_id
                  AND p.effect='bazaar_bid' AND p.consumed_at IS NOT NULL
                  AND p.sender_id=$2 AND p.recipient_id=$3 AND p.amount=b.maximum
                  AND p.context=concat(b.listing_id,':',r.character_id)
                  AND p.security_generation=a.native_security_generation,false) AS approved
         FROM (SELECT *, CASE WHEN pg_input_is_valid(idempotency_key,'uuid')
                               THEN idempotency_key::uuid END AS operation
               FROM bazaar_bids WHERE listing_id=$1 AND account=$2
               ORDER BY id DESC LIMIT 1) b
         JOIN accounts a ON a.id=b.account
         LEFT JOIN bazaar_authority_bid_requests r ON r.request_id=b.operation
         LEFT JOIN wallet_op_authorizations p ON p.operation_id=b.operation",
    )
    .bind(listing.id)
    .bind(buyer)
    .bind(listing.owner)
    .bind(listing.price)
    .bind(listing.leader_max)
    .fetch_optional(db)
    .await?;
    Ok(BidFunding::resolve(funding))
}

pub(super) async fn scoped_payment_required(
    db: &mut PgConnection,
    listing: &Listing,
    buyer: Uuid,
) -> Result<bool, sqlx::Error> {
    let required_at_open: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT FROM bazaar_auction_payment_windows p
             JOIN audit_log a ON a.request_id=p.forfeit_key
             WHERE p.listing_id=$1 AND a.action='bazaar.payment_window_scoped'
               AND a.target=p.listing_id::text AND a.actor=p.buyer
         )",
    )
    .bind(listing.id)
    .fetch_one(&mut *db)
    .await?;
    Ok(required_at_open || winning_bid_funding(db, listing, buyer).await?.scoped)
}

impl Runtime {
    pub(super) async fn close_tibia_auction(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        listing: &Listing,
    ) -> Result<(), crate::Error> {
        let buyer = listing.leader.ok_or(crate::Error::IllegalTransition)?;
        let reservation = listing.reservation.ok_or(crate::Error::IllegalTransition)?;
        let funds = funds(self);
        wallet_locks(tx, buyer, listing.owner).await?;
        let original_reserve: i64 = sqlx::query_scalar(
            "SELECT amount FROM bazaar_coin_holds WHERE id=$1 AND account_id=$2
             AND NOT completed AND settlement_id IS NULL FOR UPDATE",
        )
        .bind(reservation)
        .bind(buyer)
        .fetch_one(&mut **tx)
        .await?;
        let deadline = listing
            .ends_at
            .checked_add(Duration::hours(self.config.payment_window_hours.into()))
            .ok_or(crate::Error::InvalidInput)?;
        let elapsed = deadline_elapsed(tx, deadline).await?;
        let problem = self.payment_problem(tx, listing).await?;
        // A missing escrow proof can clear while time remains. A seller
        // failure or a window that never opened takes the safe return path.
        if problem == Some("escrow_unavailable") && !elapsed {
            return Ok(());
        }
        if let Some(problem) = problem.or(elapsed.then_some("window_unavailable")) {
            self.fail_funding(tx, listing, deadline, problem).await?;
            return Ok(());
        }
        let forfeit_key = oteryn_core::new_id();
        sqlx::query(
            "INSERT INTO bazaar_auction_payment_windows
                (listing_id,buyer,reservation,price,original_reserve,deadline,forfeit_key)
             VALUES ($1,$2,$3,$4,$5,$6,$7)",
        )
        .bind(listing.id)
        .bind(buyer)
        .bind(reservation)
        .bind(listing.price)
        .bind(original_reserve)
        .bind(deadline)
        .bind(forfeit_key)
        .execute(&mut **tx)
        .await?;
        let bid_funding = winning_bid_funding(tx, listing, buyer).await?;
        if op_auth::enabled() || bid_funding.scoped {
            // Keep the opening decision with the immutable window. The shared
            // append-only audit log indexes request_id, here the window's key.
            sqlx::query(
                "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 VALUES($1,'bazaar.payment_window_scoped',$2::uuid::text,'null',
                        jsonb_build_object('reservation',$3::uuid,'price',$4::bigint,'deadline',$5::timestamptz),$6)",
            )
            .bind(buyer)
            .bind(listing.id)
            .bind(reservation)
            .bind(listing.price)
            .bind(deadline)
            .bind(forfeit_key)
            .execute(&mut **tx)
            .await?;
        }
        if original_reserve > listing.price {
            funds
                .reserve(
                    tx,
                    Reservation {
                        id: reservation,
                        listing_id: listing.id,
                        account: buyer,
                        currency: Currency::Coins,
                        amount: listing.price,
                    },
                )
                .await?;
        }
        if deadline_elapsed(tx, deadline).await? {
            self.fail_funding(tx, listing, deadline, "window_unavailable")
                .await?;
            return Ok(());
        }
        if original_reserve < listing.price && !bid_funding.automatic {
            return Ok(());
        }
        self.try_automatic_payment(tx, listing, buyer, reservation)
            .await
    }

    async fn try_automatic_payment(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        listing: &Listing,
        buyer: Uuid,
        reservation: Uuid,
    ) -> Result<(), crate::Error> {
        let mut attempt = tx.begin().await?;
        match self
            .secure_auction_price(&mut attempt, listing, buyer, reservation)
            .await
        {
            Ok(()) => attempt.commit().await?,
            Err(
                crate::Error::Denied
                | crate::Error::InsufficientFunds
                | crate::Error::CoinsPendingMaturity
                | crate::Error::OutgoingGuard(_),
            ) => {
                attempt.rollback().await?;
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }

    async fn secure_auction_price(
        &self,
        db: &mut PgConnection,
        listing: &Listing,
        buyer: Uuid,
        reservation: Uuid,
    ) -> Result<(), crate::Error> {
        funds(self)
            .reserve(
                db,
                Reservation {
                    id: reservation,
                    listing_id: listing.id,
                    account: buyer,
                    currency: Currency::Coins,
                    amount: listing.price,
                },
            )
            .await?;
        self.core(None)
            .settle_locked(db, listing, &format!("close:{}", listing.id))
            .await?;
        Ok(())
    }

    pub(super) async fn pay_auction(
        &self,
        actor: Uuid,
        hash: [u8; 32],
        id: Uuid,
        request: Uuid,
        browser: Option<&oteryn_web::session::BrowserSession>,
    ) -> Result<(), Error> {
        self.pay_auction_with_session(actor, hash, id, request, op_auth::enabled(), browser)
            .await
    }

    #[cfg(test)]
    pub(in crate::game) async fn pay_auction_with_authorization(
        &self,
        actor: Uuid,
        hash: [u8; 32],
        id: Uuid,
        request: Uuid,
        scoped: bool,
    ) -> Result<(), Error> {
        self.pay_auction_with_session(actor, hash, id, request, scoped, None)
            .await
    }

    async fn pay_auction_with_session(
        &self,
        actor: Uuid,
        hash: [u8; 32],
        id: Uuid,
        request: Uuid,
        scoped: bool,
        browser: Option<&oteryn_web::session::BrowserSession>,
    ) -> Result<(), Error> {
        self.config.current()?;
        let mut tx = self.pool.begin().await?;
        crate::locking::listing_gate(&mut tx).await?;
        super::lock_control_request(&mut tx, request).await?;
        let listing: Listing =
            sqlx::query_as("SELECT * FROM bazaar_listings WHERE id=$1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Error::NotFound)?;
        if listing.leader != Some(actor)
            || !crate::repository::tibia_funding(&mut tx, &listing)
                .await
                .map_err(core_error)?
        {
            return Err(Error::Denied);
        }
        crate::locking::accounts(&mut tx, &[listing.owner, actor]).await?;
        self.authority().lock(&mut tx).await?;
        let window = window(&mut tx, id).await?.ok_or(Error::Denied)?;
        if window.buyer != actor
            || window.price != listing.price
            || Some(window.reservation) != listing.reservation
        {
            return Err(Error::Conflict);
        }
        let prior: Option<bool> = sqlx::query_scalar(
            "SELECT listing_id=$2 AND actor=$3 AND action='pay'
                 AND payment_reservation IS NOT DISTINCT FROM $4
                 AND payment_price IS NOT DISTINCT FROM $5
                 AND payment_deadline IS NOT DISTINCT FROM $6
             FROM bazaar_authority_browser_requests WHERE request_id=$1",
        )
        .bind(request)
        .bind(id)
        .bind(actor)
        .bind(window.reservation)
        .bind(window.price)
        .bind(window.deadline)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(exact) = prior {
            return if exact { Ok(()) } else { Err(Error::Conflict) };
        }
        let scoped = scoped || scoped_payment_required(&mut tx, &listing, actor).await?;
        if matches!(listing.state, State::AwaitingDelivery | State::Completed) {
            return if scoped { Err(Error::Conflict) } else { Ok(()) };
        }
        let remaining = window.price - window.original_reserve.min(window.price);
        if listing.state != State::Active
            || remaining == 0
            || window.price > oteryn_wallet::MAX_BALANCE
        {
            return Err(Error::Denied);
        }
        wallet_locks(&mut tx, actor, listing.owner).await?;
        if deadline_elapsed(&mut tx, window.deadline).await? {
            return Err(Error::Denied);
        }
        let scoped = scoped || has_operation(&mut tx, request).await?;
        if !scoped
            && !self
                .accounts(Some(hash))
                .state(&mut tx, actor)
                .await
                .map_err(core_error)?
                .is_some_and(crate::AccountState::allows_listing)
        {
            return Err(Error::Denied);
        }
        if scoped {
            if !oteryn_wallet::value_eligible_in(&mut tx, actor).await? {
                return Err(Error::Denied);
            }
            let context = format!("{id}:{}:{}", window.reservation, window.price);
            let binding = Binding {
                operation: request,
                effect: Effect::BazaarPayment,
                sender: actor,
                recipient: listing.owner,
                amount: remaining,
                context: &context,
            };
            op_auth::consume_in(&mut tx, &binding, &hash)
                .await
                .map_err(super::super::coin_ports::wallet_error)
                .map_err(core_error)?;
        }
        if let Some(problem) = self
            .payment_problem(&mut tx, &listing)
            .await
            .map_err(core_error)?
        {
            if scoped || problem == "escrow_unavailable" {
                // Preserve the payment window and reserve so the buyer can retry.
                // The worker handles escrow failure at expiry. A scoped refusal
                // also rolls back authorization.
                return Err(Error::Unavailable);
            }
            self.fail_funding(&mut tx, &listing, window.deadline, problem)
                .await
                .map_err(core_error)?;
            if let Some(session) = browser
                && !session.live_in(&mut tx).await?
            {
                return Err(Error::Denied);
            }
            tx.commit().await?;
            return Err(Error::Unavailable);
        }
        self.secure_auction_price(&mut tx, &listing, actor, window.reservation)
            .await
            .map_err(core_error)?;
        sqlx::query(
            "INSERT INTO bazaar_authority_browser_requests
                (request_id,listing_id,actor,action,payment_reservation,payment_price,payment_deadline)
             VALUES($1,$2,$3,'pay',$4,$5,$6)",
        ).bind(request).bind(id).bind(actor).bind(window.reservation).bind(window.price).bind(window.deadline)
         .execute(&mut *tx).await?;
        if let Some(session) = browser
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await.map_err(|e| {
            match e.as_database_error().and_then(|db| db.code()).as_deref() {
                Some("PBA01") => Error::Denied,
                _ => Error::Database(e),
            }
        })
    }

    /// Keep the existing listing custody state until the seller's return is
    /// verified. The payment window closes bidding and owns the funding phase.
    pub(super) async fn advance_payment_window(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        listing: &Listing,
    ) -> Result<bool, Error> {
        if sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM bazaar_auction_funding_failures WHERE listing_id=$1)",
        )
        .bind(listing.id)
        .fetch_one(&mut **tx)
        .await?
        {
            self.return_unsold(tx, listing).await?;
            return Ok(true);
        }
        let Some(window) = window(tx, listing.id).await? else {
            return Ok(false);
        };
        if annulment_exists(tx, listing.id).await? {
            if self
                .authority()
                .cancellation_ready(tx, listing)
                .await
                .map_err(core_error)?
            {
                self.unlock(tx, listing).await?;
                crate::lifecycle::write_listing(tx, listing.id, Event::Listing(State::Annulled))
                    .await
                    .map_err(core_error)?;
            } else {
                self.stage_return(tx, listing).await?;
            }
        } else {
            let elapsed = deadline_elapsed(tx, window.deadline).await?;
            let fully_reserved = window.original_reserve >= window.price;
            let unpayable = window.price > oteryn_wallet::MAX_BALANCE;
            if elapsed || fully_reserved || unpayable {
                wallet_locks(tx, window.buyer, listing.owner).await?;
                let problem = self
                    .payment_problem(tx, listing)
                    .await
                    .map_err(core_error)?;
                if let Some(problem) = problem.filter(|p| *p != "escrow_unavailable" || elapsed) {
                    self.fail_funding(tx, listing, window.deadline, problem)
                        .await
                        .map_err(core_error)?;
                } else if elapsed {
                    // Store can authorize existing scoped windows during rollback.
                    if fully_reserved {
                        self.fail_funding(tx, listing, window.deadline, "window_unavailable")
                            .await
                            .map_err(core_error)?;
                    } else {
                        self.expire_payment_window(tx, listing, window).await?;
                    }
                } else if problem.is_none() && !deadline_elapsed(tx, window.deadline).await? {
                    self.try_automatic_payment(tx, listing, window.buyer, window.reservation)
                        .await
                        .map_err(core_error)?;
                }
            }
        }
        Ok(true)
    }

    async fn payment_problem(
        &self,
        db: &mut PgConnection,
        listing: &Listing,
    ) -> Result<Option<&'static str>, crate::Error> {
        if listing.price > oteryn_wallet::MAX_BALANCE {
            return Ok(Some("window_unavailable"));
        }
        if !self
            .accounts(None)
            .state(db, listing.owner)
            .await?
            .is_some_and(crate::AccountState::allows_trade)
        {
            return Ok(Some("seller_unavailable"));
        }
        if !self
            .authority()
            .settlement_escrow_ready(db, listing)
            .await?
        {
            return Ok(Some("escrow_unavailable"));
        }
        let total: i64 = sqlx::query_scalar(
            "SELECT COALESCE(sum(available_delta::numeric+reserved_delta),0)::bigint
             FROM wallet_entries WHERE account_id=$1",
        )
        .bind(listing.owner)
        .fetch_one(&mut *db)
        .await?;
        let incoming = oteryn_wallet::incoming_capacity_in(db, listing.owner)
            .await
            .map_err(super::super::coin_ports::wallet_error)?;
        let net = listing.price - listing.currency.commission(listing.price)?;
        if i128::from(total) + i128::from(incoming) + i128::from(net)
            > i128::from(oteryn_wallet::MAX_BALANCE)
        {
            return Ok(Some("seller_capacity"));
        }
        Ok(None)
    }

    async fn fail_funding(
        &self,
        db: &mut PgConnection,
        listing: &Listing,
        deadline: OffsetDateTime,
        reason: &str,
    ) -> Result<(), crate::Error> {
        let buyer = listing.leader.ok_or(crate::Error::IllegalTransition)?;
        let reservation = listing.reservation.ok_or(crate::Error::IllegalTransition)?;
        funds(self).release(db, reservation, buyer).await?;
        super::super::listing_deposit::refund(db, listing.id).await?;
        sqlx::query(
            "INSERT INTO bazaar_auction_funding_failures(listing_id,buyer,reservation,reason,deadline)
             VALUES($1,$2,$3,$4,$5)",
        ).bind(listing.id).bind(buyer).bind(reservation).bind(reason).bind(deadline)
            .execute(&mut *db).await?;
        sqlx::query("UPDATE bazaar_authority_assets SET cancel_requested=true WHERE listing_id=$1")
            .bind(listing.id)
            .execute(&mut *db)
            .await?;
        sqlx::query(
            "UPDATE bazaar_listings SET leader=NULL,leader_max=NULL,reservation=NULL WHERE id=$1",
        )
        .bind(listing.id)
        .execute(db)
        .await?;
        Ok(())
    }

    async fn expire_payment_window(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        listing: &Listing,
        window: PaymentWindow,
    ) -> Result<(), Error> {
        if listing.leader != Some(window.buyer)
            || listing.reservation != Some(window.reservation)
            || listing.price != window.price
        {
            return Err(Error::Conflict);
        }
        let forfeited = oteryn_wallet::forfeit_reservation_to_house_in(
            tx,
            window.forfeit_key,
            (window.reservation, window.buyer),
            "bazaar-auction-nonpayment",
        )
        .await
        .map_err(super::super::coin_ports::wallet_error)
        .map_err(core_error)?;
        if forfeited != window.original_reserve.min(window.price) {
            return Err(Error::Conflict);
        }
        if super::super::coin_ports::tracked_hold(tx, window.reservation, window.buyer).await? {
            oteryn_wallet::bazaar_funding::dispose_in(
                tx,
                window.forfeit_key,
                (window.reservation, window.buyer),
                forfeited,
                false,
            )
            .await
            .map_err(super::super::coin_ports::wallet_error)
            .map_err(core_error)?;
        }
        let refund = super::super::listing_deposit::refund(tx, listing.id)
            .await
            .map_err(core_error)?;
        sqlx::query(
            "INSERT INTO bazaar_auction_annulments
                (listing_id,forfeited,forfeit_operation,refund_operation,no_refund_reason,return_operation)
             VALUES ($1,$2,$3,$4,$5,$6)",
        )
        .bind(listing.id)
        .bind(forfeited)
        .bind(window.forfeit_key)
        .bind(refund)
        .bind(refund.is_none().then_some("zero_listing_deposit"))
        .bind(oteryn_core::new_id())
        .execute(&mut **tx)
        .await?;
        // The next worker transaction stages the return from this durable
        // disposition, before acquiring any Wallet lock.
        Ok(())
    }
}

async fn annulment_exists(db: &mut PgConnection, id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bazaar_auction_annulments WHERE listing_id=$1)")
        .bind(id)
        .fetch_one(db)
        .await
}

/// Only a current-generation reconciliation can close a published sale as
/// undelivered. An original operation with ambiguous execution stays in custody.
pub(in crate::game) async fn funding_reversal_resolved(
    db: &mut PgConnection,
    listing: Uuid,
    generation: u64,
) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM bazaar_funding_reversals WHERE listing_id=$1)
            AND NOT EXISTS(SELECT 1 FROM bazaar_all_transfers t
                LEFT JOIN bazaar_authority_transfer_retirements r USING(operation_id)
                WHERE t.listing_id=$1 AND t.purpose='BAZAAR_SETTLEMENT'
                    AND (r.recovery_generation IS DISTINCT FROM $2::text::numeric
                         OR EXISTS(SELECT 1 FROM bazaar_authority_conflicts c
                                   WHERE c.operation_id=r.evidence_operation_id)))",
    )
    .bind(listing)
    .bind(generation.to_string())
    .fetch_one(db)
    .await?)
}

impl Runtime {
    pub(super) async fn reconcile_funding_reversal(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        listing: &Listing,
    ) -> Result<bool, Error> {
        if !matches!(listing.state, State::Active | State::AwaitingDelivery) {
            return Ok(false);
        }
        let applied: Option<bool> = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM coin_purchase_reversals r WHERE r.order_id=f.order_id)
             FROM bazaar_funding_reversals f WHERE f.listing_id=$1",
        )
        .bind(listing.id)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(applied) = applied {
            if applied {
                sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
                    .execute(&mut **tx)
                    .await?;
            }
            if applied && listing.state == State::Active {
                super::super::listing_deposit::refund(tx, listing.id)
                    .await
                    .map_err(core_error)?;
                self.return_unsold(tx, listing).await?;
            } else if applied
                && funding_reversal_resolved(
                    tx,
                    listing.id,
                    self.authority().fence.recovery_generation,
                )
                .await?
            {
                super::super::listing_deposit::refund(tx, listing.id)
                    .await
                    .map_err(core_error)?;
                self.return_settled(tx, listing).await?;
            }
            return Ok(true);
        }
        if listing.state != State::AwaitingDelivery {
            return Ok(false);
        }
        let purchase: Option<Uuid> = sqlx::query_scalar(
            "SELECT f.purchase_id FROM bazaar_live_funding f
             WHERE f.listing_id=$1 AND EXISTS(
                 SELECT 1 FROM bazaar_reversal_waits w WHERE w.order_id=f.purchase_id)
             ORDER BY f.purchase_id LIMIT 1",
        )
        .bind(listing.id)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(purchase) = purchase else {
            return Ok(false);
        };
        const SETTLEMENT: &str = "BAZAAR_SETTLEMENT";
        let operation =
            super::characters::reconcile_transfer(self.authority(), tx, listing.id, SETTLEMENT)
                .await?;
        if let Some(operation) = operation {
            let published: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM character_commands WHERE id=$1)")
                    .bind(operation)
                    .fetch_one(&mut **tx)
                    .await?;
            if published {
                // The original ownership command can still commit, so allow
                // the regular receipt/capture path to resolve it.
                return Ok(false);
            }
            let bind: Option<Uuid> = sqlx::query_scalar(
                "SELECT operation_id FROM bazaar_game_outbox WHERE listing_id=$1
                 AND command='BindBazaarCharacterTransfer'
                 AND intent::jsonb->>'transfer_operation_id'=$2
                 ORDER BY source_revision DESC LIMIT 1",
            )
            .bind(listing.id)
            .bind(operation.to_string())
            .fetch_optional(&mut **tx)
            .await?;
            let Some(bind) = bind else { return Ok(true) };
            let Some((intent, _)) = self.authority().retained(tx, bind).await? else {
                return Ok(true);
            };
            // Bind is terminal and the ownership command was never published.
            // No further dispatch can execute this transfer.
            let transfer = super::characters::staged(self.authority(), tx, operation).await?;
            let raw = canonical::encode(&transfer).map_err(|_| Error::Invalid)?;
            if text(&intent.value, "transfer_binding_digest")? != digest(&raw) {
                return Err(Error::Conflict);
            }
            crate::lifecycle::retire_transfer(
                tx,
                operation,
                bind,
                self.authority().fence.recovery_generation,
            )
            .await?;
        }
        sqlx::query(
            "INSERT INTO bazaar_funding_reversals(listing_id,order_id) VALUES($1,$2)
             ON CONFLICT DO NOTHING",
        )
        .bind(listing.id)
        .bind(purchase)
        .execute(&mut **tx)
        .await?;
        Ok(true)
    }
}
