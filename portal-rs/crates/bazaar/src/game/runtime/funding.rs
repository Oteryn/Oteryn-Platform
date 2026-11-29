use super::*;
use crate::{Evidence, Reservation, State, lifecycle::Event};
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

async fn wallet_locks(
    funds: &CoinReservations,
    db: &mut PgConnection,
    buyer: Uuid,
    seller: Uuid,
) -> Result<(), crate::Error> {
    let mut accounts = [buyer, seller];
    accounts.sort_unstable();
    funds.lock_accounts(db, &accounts).await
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

impl Runtime {
    pub(super) async fn close_tibia_auction(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        listing: &Listing,
    ) -> Result<(), crate::Error> {
        let buyer = listing.leader.ok_or(crate::Error::IllegalTransition)?;
        let reservation = listing.reservation.ok_or(crate::Error::IllegalTransition)?;
        let funds = funds(self);
        wallet_locks(&funds, tx, buyer, listing.owner).await?;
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
        .bind(oteryn_core::new_id())
        .execute(&mut **tx)
        .await?;
        if original_reserve > listing.price {
            funds
                .reserve(
                    tx,
                    Reservation {
                        id: reservation,
                        account: buyer,
                        currency: Currency::Coins,
                        amount: listing.price,
                    },
                )
                .await?;
        }
        if deadline_elapsed(tx, deadline).await? {
            return Ok(());
        }
        let mut attempt = tx.begin().await?;
        match self
            .secure_auction_price(&mut attempt, listing, buyer, reservation)
            .await
        {
            Ok(()) => attempt.commit().await?,
            Err(
                crate::Error::Denied
                | crate::Error::InsufficientFunds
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

    pub(in crate::game) async fn pay_auction(
        &self,
        actor: Uuid,
        hash: [u8; 32],
        id: Uuid,
    ) -> Result<(), Error> {
        self.config.current()?;
        let mut tx = self.pool.begin().await?;
        crate::locking::listing_gate(&mut tx).await?;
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
        if matches!(listing.state, State::AwaitingDelivery | State::Completed) {
            return Ok(());
        }
        if listing.state != State::Active {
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
        wallet_locks(&funds(self), &mut tx, actor, listing.owner)
            .await
            .map_err(core_error)?;
        if deadline_elapsed(&mut tx, window.deadline).await?
            || !self
                .accounts(Some(hash))
                .state(&mut tx, actor)
                .await
                .map_err(core_error)?
                .is_some_and(crate::AccountState::allows_listing)
        {
            return Err(Error::Denied);
        }
        if !self
            .authority()
            .escrow_ready(&mut tx, &listing)
            .await
            .map_err(core_error)?
        {
            return Err(Error::Unavailable);
        }
        self.secure_auction_price(&mut tx, &listing, actor, window.reservation)
            .await
            .map_err(core_error)?;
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
        } else if deadline_elapsed(tx, window.deadline).await? {
            self.expire_payment_window(tx, listing, window).await?;
        }
        Ok(true)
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
        wallet_locks(&funds(self), tx, window.buyer, listing.owner)
            .await
            .map_err(core_error)?;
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
        // Stage the usual receipt-bound return when the Game evidence is
        // available. The disposition retains its operation even if staging
        // must wait for the worker to reconcile authoritative custody.
        let mut stage = tx.begin().await?;
        match self.stage_return(&mut stage, listing).await {
            Ok(()) => stage.commit().await?,
            Err(Error::Unavailable | Error::Denied) => stage.rollback().await?,
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

async fn annulment_exists(db: &mut PgConnection, id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bazaar_auction_annulments WHERE listing_id=$1)")
        .bind(id)
        .fetch_one(db)
        .await
}
