use crate::{Error, Refusal, ledger};
use sqlx::PgConnection;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

pub fn coin_maturity_enabled() -> bool {
    std::env::var("OTERYN_COIN_MATURITY_ENABLED").as_deref() == Ok("true")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaturityBalance {
    pub as_of: Option<OffsetDateTime>,
    pub available: i64,
    pub pending: i64,
    pub transferable: i64,
    pub reserved: i64,
}

/// Settings bound to a quote before payment. Method codes are provider-specific.
#[derive(Debug, Clone, Copy)]
pub struct PurchasePolicy<'a> {
    pub revision: &'a str,
    pub hold_days: i16,
    pub trust_age_days: i32,
    pub trust_purchases: i64,
    pub trusted_at_quote: bool,
    pub method_allows_trust: bool,
}

/// Evidence from a verified capture, never a browser-supplied purchase time.
#[derive(Debug, Clone, Copy)]
pub struct PurchaseCapture<'a> {
    pub purchase_id: Uuid,
    pub provider: &'a str,
    pub capture_id: &'a str,
    pub method_code: &'a str,
    pub purchased_at: OffsetDateTime,
    pub sandbox: bool,
}

pub(crate) async fn clock(db: &mut PgConnection) -> Result<OffsetDateTime, Error> {
    Ok(sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(db)
        .await?)
}

pub(crate) async fn clock_if(
    db: &mut PgConnection,
    enabled: bool,
) -> Result<Option<OffsetDateTime>, Error> {
    // Rollback stops issuance. The allocator follows the retained inventory
    // even when issuance is disabled. Older upgrade fixtures lack the table.
    if !enabled {
        let has_inventory: bool =
            sqlx::query_scalar("SELECT to_regclass('wallet_purchase_lots') IS NOT NULL")
                .fetch_one(&mut *db)
                .await?;
        if !has_inventory
            || !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM wallet_purchase_lots)
                     OR EXISTS(SELECT 1 FROM wallet_lot_allocations)",
            )
            .fetch_one(&mut *db)
            .await?
        {
            return Ok(None);
        }
    }
    Ok(Some(clock(db).await?))
}

/// Read account trust under the caller's identity and wallet locks. The payment
/// intent and reversal records include chargebacks even after a prior refund.
pub async fn purchase_trust_in(
    db: &mut PgConnection,
    account: Uuid,
    as_of: OffsetDateTime,
    age_days: i32,
    purchases: i64,
) -> Result<bool, Error> {
    if age_days < 0 || purchases <= 0 {
        return Err(Refusal::PurchaseEvidenceRequired.into());
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM accounts a WHERE a.id=$1 AND a.status='active'
               AND a.created_at <= $2::timestamptz - $3::integer * interval '24 hours'
               AND EXISTS (SELECT 1 FROM account_mfa_totp m WHERE m.account_id=a.id AND m.confirmed)
               AND NOT EXISTS (
                   SELECT 1 FROM payment_intents i
                   WHERE i.account_id=a.id AND i.state='chargeback'
               )
               AND NOT EXISTS (
                   SELECT 1 FROM coin_purchase_reversals r
                   WHERE r.payer_account_id=a.id AND r.kind='chargeback'
               )
               AND $4::bigint <= (SELECT count(*) FROM (
                   SELECT 1 FROM wallet_purchase_lots l
                   JOIN payment_intents i ON i.id=l.credit_operation_id AND i.account_id=l.account_id
                   WHERE l.account_id=a.id AND NOT l.sandbox AND l.matures_at <= $2
                     AND i.state='succeeded'
                     AND NOT EXISTS (SELECT 1 FROM coin_purchase_reversals r WHERE r.order_id=l.purchase_id)
                   LIMIT $4
               ) qualifying)
         )",
    )
    .bind(account)
    .bind(as_of)
    .bind(age_days)
    .bind(purchases)
    .fetch_one(db)
    .await?)
}

/// A validated decision at credit time, sampled with the wallet row locked.
#[derive(Debug)]
pub struct PurchaseLot<'a> {
    capture: PurchaseCapture<'a>,
    account: Uuid,
    revision: &'a str,
    as_of: OffsetDateTime,
    matures_at: OffsetDateTime,
    hold_days: i16,
}

impl<'a> PurchaseLot<'a> {
    /// The caller holds the identity and wallet rows until the credit commits.
    pub async fn decide_in(
        db: &mut PgConnection,
        account: Uuid,
        capture: PurchaseCapture<'a>,
        policy: PurchasePolicy<'a>,
    ) -> Result<Self, Error> {
        let as_of = clock(db).await?;
        let valid_code =
            |value: &str| (1..=128).contains(&value.len()) && !value.chars().any(char::is_control);
        if capture.purchase_id.is_nil()
            || !valid_code(capture.provider)
            || !valid_code(capture.capture_id)
            || !valid_code(capture.method_code)
            || !valid_code(policy.revision)
            || capture.purchased_at > as_of
            || !matches!(policy.hold_days, 30 | 180)
        {
            return Err(Refusal::PurchaseEvidenceRequired.into());
        }
        let duplicate: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM wallet_purchase_lots
                           WHERE purchase_id=$1 OR (provider=$2 AND capture_id=$3))",
        )
        .bind(capture.purchase_id)
        .bind(capture.provider)
        .bind(capture.capture_id)
        .fetch_one(&mut *db)
        .await?;
        if duplicate {
            return Err(Refusal::PurchaseEvidenceRequired.into());
        }
        let trusted = !capture.sandbox
            && policy.method_allows_trust
            && policy.trusted_at_quote
            && purchase_trust_in(
                db,
                account,
                as_of,
                policy.trust_age_days,
                policy.trust_purchases,
            )
            .await?;
        let hold_days = if trusted { 0 } else { policy.hold_days };
        let matures_at = capture
            .purchased_at
            .checked_add(Duration::days(i64::from(hold_days)))
            .ok_or(Refusal::PurchaseEvidenceRequired)?;
        Ok(Self {
            capture,
            account,
            revision: policy.revision,
            as_of,
            matures_at,
            hold_days,
        })
    }

    /// Write the lot only after the existing audited top-up and debt settlement.
    /// The caller rolls the whole credit back if the lot or snapshot cannot commit.
    pub async fn record_in(self, db: &mut PgConnection, operation: Uuid) -> Result<(), Error> {
        let inserted = sqlx::query(
            "INSERT INTO wallet_purchase_lots (
                purchase_id, account_id, credit_operation_id, provider, capture_id,
                method_code, sandbox, purchased_at, matures_at, hold_days, policy_revision,
                credited, remaining
             )
             SELECT $1,$2,o.id,$4,$5,$6,$7,$8,$9,$10,$11,o.amount,
                    o.amount - COALESCE((
                        SELECT sum(d.amount)::bigint FROM wallet_operations d
                        WHERE d.kind='debt_settlement' AND d.reference_id=o.id AND d.account_id=$2
                    ),0)
             FROM wallet_operations o JOIN wallet_entries e ON e.operation_id=o.id AND e.account_id=$2
             WHERE o.id=$3 AND o.account_id=$2 AND o.kind='top_up' AND e.available_delta=o.amount",
        )
        .bind(self.capture.purchase_id)
        .bind(self.account)
        .bind(operation)
        .bind(self.capture.provider)
        .bind(self.capture.capture_id)
        .bind(self.capture.method_code)
        .bind(self.capture.sandbox)
        .bind(self.capture.purchased_at)
        .bind(self.matures_at)
        .bind(self.hold_days)
        .bind(self.revision)
        .execute(&mut *db)
        .await?
        .rows_affected();
        if inserted != 1 {
            return Err(Refusal::PurchaseEvidenceRequired.into());
        }
        snapshot(db, operation, self.account, Some(self.as_of)).await
    }
}

pub(crate) async fn balance_at(
    db: &mut PgConnection,
    account: Uuid,
    as_of: Option<OffsetDateTime>,
) -> Result<MaturityBalance, Error> {
    let balance = ledger::balance(db, account).await?;
    let (tracked, pending) = if let Some(as_of) = as_of {
        sqlx::query_as(
            "SELECT COALESCE(sum(remaining),0)::bigint,
                    COALESCE(sum(remaining) FILTER (WHERE matures_at>$2),0)::bigint
             FROM wallet_purchase_lots WHERE account_id=$1 AND remaining>0",
        )
        .bind(account)
        .bind(as_of)
        .fetch_one(db)
        .await?
    } else {
        (0, 0)
    };
    if !(0..=balance.available).contains(&tracked) || !(0..=tracked).contains(&pending) {
        return Err(Refusal::TransferStateUnknown.into());
    }
    Ok(MaturityBalance {
        as_of,
        available: balance.available,
        transferable: balance.available - pending,
        pending,
        reserved: balance.reserved,
    })
}

pub(crate) async fn snapshot(
    db: &mut PgConnection,
    operation: Uuid,
    account: Uuid,
    as_of: Option<OffsetDateTime>,
) -> Result<(), Error> {
    if let Some(as_of) = as_of {
        let balance = balance_at(db, account, Some(as_of)).await?;
        sqlx::query(
            "INSERT INTO wallet_maturity_receipts (operation_id,account_id,as_of,available,pending,reserved)
             VALUES ($1,$2,$3,$4,$5,$6)",
        )
        .bind(operation)
        .bind(account)
        .bind(as_of)
        .bind(balance.available)
        .bind(balance.pending)
        .bind(balance.reserved)
        .execute(db)
        .await?;
    }
    Ok(())
}

/// An immutable snapshot for the authorized operation reader, including on replay.
pub async fn purchase_maturity_receipt_in(
    db: &mut PgConnection,
    operation: Uuid,
    account: Uuid,
) -> Result<Option<MaturityBalance>, Error> {
    // Legacy receipt reads can run before the maturity migration during upgrade.
    let has_receipts: bool =
        sqlx::query_scalar("SELECT to_regclass('wallet_maturity_receipts') IS NOT NULL")
            .fetch_one(&mut *db)
            .await?;
    if !has_receipts {
        return Ok(None);
    }
    let row: Option<(OffsetDateTime, i64, i64, i64)> = sqlx::query_as(
        "SELECT r.as_of,r.available,r.pending,r.reserved FROM wallet_maturity_receipts r
         WHERE r.operation_id=$1 AND r.account_id=$2",
    )
    .bind(operation)
    .bind(account)
    .fetch_optional(db)
    .await?;
    Ok(
        row.map(|(as_of, available, pending, reserved)| MaturityBalance {
            as_of: Some(as_of),
            available,
            pending,
            transferable: available - pending,
            reserved,
        }),
    )
}

#[derive(Clone, Copy)]
pub(crate) enum Spend {
    OwnUse,
    Eligible,
    PurchaseReversal(Option<Uuid>),
}

/// Debit lots under the wallet lock. Let the original ledger entry enforce
/// the balance ceiling, even for pre-activation accounts with no lots.
pub(crate) async fn allocate(
    db: &mut PgConnection,
    operation: Uuid,
    account: Uuid,
    coins: i64,
    spend: Spend,
    as_of: Option<OffsetDateTime>,
) -> Result<(), Error> {
    let Some(as_of) = as_of else {
        return Ok(());
    };
    let balance = balance_at(db, account, Some(as_of)).await?;
    if coins > balance.available {
        return Err(Refusal::InsufficientFunds.into());
    }
    let own_use = !matches!(spend, Spend::Eligible);
    if !own_use && coins > balance.transferable {
        let eligible_at = sqlx::query_scalar(
            "SELECT matures_at FROM (
                 SELECT matures_at, sum(remaining) OVER (ORDER BY matures_at) AS running
                 FROM wallet_purchase_lots WHERE account_id=$1 AND matures_at>$2 AND remaining>0
             ) dates WHERE running >= $3 ORDER BY matures_at LIMIT 1",
        )
        .bind(account)
        .bind(as_of)
        .bind(coins - balance.transferable)
        .fetch_one(db)
        .await?;
        return Err(Refusal::CoinsPendingMaturity {
            transferable: balance.transferable,
            eligible_at,
        }
        .into());
    }
    // Every selected row covers at least one coin. The prefix excludes all
    // subsequent lots and ends with the untracked eligible remainder.
    sqlx::query(
        "WITH inventory AS (
             SELECT l.purchase_id,l.remaining,l.matures_at>$4 AS pending,
                    row_number() OVER (
                        ORDER BY (l.matures_at>$4) DESC,
                                 COALESCE(l.purchase_id=$6 AND l.matures_at>$4,false) DESC,
                                 CASE WHEN l.matures_at<=$4 THEN l.matures_at END,
                                 l.purchased_at,l.purchase_id
                    ) AS position
             FROM wallet_purchase_lots l
             WHERE l.account_id=$2 AND l.remaining>0 AND ($5 OR l.matures_at<=$4)
         ), prefix AS (
             SELECT *, COALESCE(sum(remaining) OVER (
                 ORDER BY position ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
             ),0)::bigint AS prior FROM inventory
         ), picked AS (
             SELECT purchase_id,least(remaining,$3-prior) AS coins,pending,position
             FROM prefix WHERE prior<$3
         ), debited AS (
             UPDATE wallet_purchase_lots l SET remaining=l.remaining-p.coins
             FROM picked p WHERE l.purchase_id=p.purchase_id
             RETURNING l.purchase_id,p.coins,p.pending,p.position
         ), totals AS (
             SELECT $3-COALESCE(sum(coins),0)::bigint AS untracked,count(*)+1 AS last
             FROM debited
         )
         INSERT INTO wallet_lot_allocations (operation_id,position,purchase_id,coins,was_pending)
         SELECT $1,position,purchase_id,coins,pending FROM debited
         UNION ALL SELECT $1,last,NULL,untracked,false FROM totals WHERE untracked>0",
    )
    .bind(operation)
    .bind(account)
    .bind(coins)
    .bind(as_of)
    .bind(own_use)
    .bind(match spend {
        Spend::PurchaseReversal(purchase) => purchase,
        _ => None,
    })
    .execute(db)
    .await?;
    Ok(())
}

/// Consume a prefix of a refundable debit or reservation. A partial market
/// fill advances that prefix without returning any of the lots to availability.
pub(crate) async fn disposition(
    db: &mut PgConnection,
    source: Uuid,
    operation: Uuid,
    coins: i64,
    as_of: OffsetDateTime,
) -> Result<Vec<ReturnedLot>, Error> {
    let rows: Vec<ReturnedLot> = sqlx::query_as(
        "WITH inventory AS (
             SELECT a.position,a.purchase_id,a.was_pending,
                    a.coins - COALESCE((
                        SELECT sum(d.coins)::bigint FROM wallet_lot_allocations d
                        WHERE d.source_operation_id=a.operation_id AND d.source_position=a.position
                    ),0) AS unused
             FROM wallet_lot_allocations a WHERE a.operation_id=$1
         ), prefix AS (
             SELECT *,COALESCE(sum(unused) OVER (
                 ORDER BY position ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
             ),0)::bigint AS prior FROM inventory WHERE unused>0
         ), disposition AS (
             INSERT INTO wallet_lot_allocations (
                 operation_id,position,purchase_id,coins,was_pending,source_operation_id,source_position
             )
             SELECT $2,position + (SELECT COALESCE(max(position),0) FROM wallet_lot_allocations
                                    WHERE operation_id=$2),
                    purchase_id,least(unused,$3-prior),was_pending,$1,position
             FROM prefix WHERE prior<$3
             RETURNING position,purchase_id,coins
         )
         SELECT d.purchase_id,d.coins,
                (COALESCE(i.state IN ('refunded','chargeback'),false) OR r.id IS NOT NULL) AS reversed,
                COALESCE(r.outcome IN ('debited','held'),false) AS recovery_recorded
         FROM disposition d LEFT JOIN wallet_purchase_lots l USING (purchase_id)
         LEFT JOIN payment_intents i ON i.id=l.credit_operation_id
         LEFT JOIN coin_purchase_reversals r ON r.order_id=l.purchase_id
         ORDER BY l.matures_at>$4 DESC NULLS LAST,d.position",
    )
    .bind(source)
    .bind(operation)
    .bind(coins)
    .bind(as_of)
    .fetch_all(&mut *db)
    .await?;
    let has_allocations: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM wallet_lot_allocations WHERE operation_id=$1)",
    )
    .bind(source)
    .fetch_one(&mut *db)
    .await?;
    if has_allocations && rows.iter().map(|lot| lot.coins).sum::<i64>() != coins {
        return Err(Refusal::InsufficientFunds.into());
    }
    Ok(rows)
}

// The query orders currently immature quantities first for debt recovery.
#[derive(sqlx::FromRow)]
pub(crate) struct ReturnedLot {
    purchase_id: Option<Uuid>,
    coins: i64,
    reversed: bool,
    recovery_recorded: bool,
}

pub(crate) async fn restore(
    db: &mut PgConnection,
    account: Uuid,
    operation: Uuid,
    source: Uuid,
    coins: i64,
    reserved_delta: i64,
    as_of: OffsetDateTime,
) -> Result<(), Error> {
    let lots = disposition(db, source, operation, coins, as_of).await?;
    return_lots(db, account, operation, coins, reserved_delta, lots, None).await
}

/// Released coins pay the outstanding liability through the ordinary debt
/// journal. Amounts already recovered elsewhere cannot be recovered again.
/// Any surplus from a reversed purchase returns as ordinary balance.
pub(crate) async fn return_lots(
    db: &mut PgConnection,
    account: Uuid,
    operation: Uuid,
    coins: i64,
    reserved_delta: i64,
    mut lots: Vec<ReturnedLot>,
    reopening: Option<Uuid>,
) -> Result<(), Error> {
    // A terminal intent without a debit-bearing reversal record cannot
    // establish that any of the returned coins are surplus. The cancellable
    // holds reopened before clawback are covered by the reversal in flight.
    let mut gross = coins;
    lots.retain(|lot| {
        if lot.reversed && !lot.recovery_recorded && lot.purchase_id != reopening {
            gross -= lot.coins;
            return false;
        }
        true
    });
    let mut debt = ledger::credit_deltas(db, operation, account, gross, reserved_delta).await?;
    for lot in lots {
        let recovered = lot.coins.min(debt);
        debt -= recovered;
        if let Some(purchase) = lot.purchase_id
            && (!lot.reversed || reopening == Some(purchase))
            && lot.coins > recovered
        {
            sqlx::query(
                "UPDATE wallet_purchase_lots SET remaining=remaining+$2 WHERE purchase_id=$1",
            )
            .bind(purchase)
            .bind(lot.coins - recovered)
            .execute(&mut *db)
            .await?;
        }
    }
    Ok(())
}
