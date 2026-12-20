//! Lot accounting for the mature-only Bazaar coin rail.
use crate::{
    Error, Refusal, ledger,
    maturity::{ReturnedLot, Spend, allocate, clock, return_lots, snapshot},
};
use sqlx::PgConnection;
use uuid::Uuid;

/// Increase the existing hold by exactly this amount.
pub async fn reserve_in(
    db: &mut PgConnection,
    operation: Uuid,
    (reservation, account): (Uuid, Uuid),
    coins: i64,
) -> Result<(), Error> {
    let as_of = clock(db).await?;
    let fenced: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM bazaar_reversal_waits w
          JOIN wallet_purchase_lots l ON l.purchase_id=w.order_id WHERE l.account_id=$1)",
    )
    .bind(account)
    .fetch_one(&mut *db)
    .await?;
    if fenced {
        return Err(Refusal::TransferStateUnknown.into());
    }
    allocate(
        db,
        operation,
        account,
        coins,
        Spend::BazaarFunding,
        Some(as_of),
    )
    .await?;
    ledger::entry(db, operation, account, -coins, coins).await?;
    sqlx::query(
        "INSERT INTO wallet_bazaar_reserve_sources(operation_id,reservation,account_id)
         VALUES($1,$2,$3)",
    )
    .bind(operation)
    .bind(reservation)
    .bind(account)
    .execute(&mut *db)
    .await?;
    snapshot(db, operation, account, Some(as_of)).await
}

/// Release from the newest allocation, or consume the oldest for capture
/// and forfeit. Legacy holds have no allocations and use the original path.
pub async fn dispose_in(
    db: &mut PgConnection,
    operation: Uuid,
    (reservation, account): (Uuid, Uuid),
    coins: i64,
    release: bool,
) -> Result<(), Error> {
    let as_of = clock(db).await?;
    let lots: Vec<ReturnedLot> = sqlx::query_as(
        "WITH inventory AS (
            SELECT a.operation_id,a.position,a.purchase_id,a.coins-COALESCE((
                SELECT sum(d.coins)::bigint FROM wallet_lot_allocations d
                WHERE d.source_operation_id=a.operation_id AND d.source_position=a.position
            ),0) AS unused,
            row_number() OVER (ORDER BY
                CASE WHEN $5 THEN -s.funding_order ELSE s.funding_order END,
                CASE WHEN $5 THEN -a.position ELSE a.position END) AS priority
            FROM wallet_bazaar_reserve_sources s JOIN wallet_lot_allocations a USING(operation_id)
            WHERE s.reservation=$1 AND s.account_id=$2
        ), prefix AS (
            SELECT *,COALESCE(sum(unused) OVER (
                ORDER BY priority ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
            ),0)::bigint AS prior FROM inventory WHERE unused>0
        ), taken AS (
            INSERT INTO wallet_lot_allocations
                (operation_id,position,purchase_id,coins,was_pending,source_operation_id,source_position)
            SELECT $3,priority,purchase_id,least(unused,$4-prior),false,operation_id,position
            FROM prefix WHERE prior<$4 RETURNING position,purchase_id,coins
        )
        SELECT purchase_id,coins,false AS reversed,false AS recovery_recorded
        FROM taken ORDER BY position",
    )
    .bind(reservation)
    .bind(account)
    .bind(operation)
    .bind(coins)
    .bind(release)
    .fetch_all(&mut *db)
    .await?;
    if lots.iter().map(|lot| lot.coins).sum::<i64>() != coins {
        return Err(Refusal::TransferStateUnknown.into());
    }
    if release {
        // Bazaar releases funding before the payer reversal claws it back.
        return_lots(db, account, operation, coins, -coins, lots, None).await?;
    }
    snapshot(db, operation, account, Some(as_of)).await
}

/// Credit settled proceeds and retain directly funded seller tranches for
/// reversal. The inherited lots use the ordinary wallet remainder machinery.
pub async fn credit_sale_in(
    db: &mut PgConnection,
    capture: Uuid,
    sale: Uuid,
    seller: Uuid,
    gross: i64,
    net: i64,
) -> Result<(), Error> {
    let debt = ledger::credit_deltas(db, capture, seller, net, 0).await?;
    record_sale_allocations(db, capture, sale, seller, gross, net, debt).await
}

/// Complete a receipt-verified handoff with the capacity reserved for it.
pub async fn credit_reserved_sale_in(
    db: &mut PgConnection,
    capture: Uuid,
    sale: Uuid,
    seller: Uuid,
    gross: i64,
    net: i64,
) -> Result<(), Error> {
    let debt = ledger::credit_reserved_payout(db, capture, sale, seller, net).await?;
    record_sale_allocations(db, capture, sale, seller, gross, net, debt).await
}

async fn record_sale_allocations(
    db: &mut PgConnection,
    capture: Uuid,
    sale: Uuid,
    seller: Uuid,
    gross: i64,
    net: i64,
    mut debt: i64,
) -> Result<(), Error> {
    let as_of = clock(db).await?;
    let lots: Vec<(i64, Option<Uuid>, i64)> = sqlx::query_as(
        "SELECT a.position,CASE WHEN inherited.id IS NULL THEN a.purchase_id END,a.coins
         FROM wallet_lot_allocations a
         LEFT JOIN wallet_bazaar_sale_allocations inherited ON inherited.seller_lot_id=a.purchase_id
         WHERE a.operation_id=$1 ORDER BY a.position",
    )
    .bind(capture)
    .fetch_all(&mut *db)
    .await?;
    let mut before = 0i64;
    for (position, purchase, coins) in lots {
        let end = before + coins;
        let share = (i128::from(end) * i128::from(net) / i128::from(gross)
            - i128::from(before) * i128::from(net) / i128::from(gross)) as i64;
        let repaid = debt.min(share);
        debt -= repaid;
        let allocation = Uuid::now_v7();
        let inherited = (share > 0 && purchase.is_some()).then_some(allocation);
        if let (Some(purchase), Some(lot)) = (purchase, inherited) {
            sqlx::query(
                "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
                     VALUES($1,'settlement',$2,$3,$4,'bazaar-proceeds-lot')",
            )
            .bind(lot)
            .bind(seller)
            .bind(share)
            .bind(capture)
            .execute(&mut *db)
            .await?;
            sqlx::query(
                "INSERT INTO wallet_purchase_lots
                     (purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,
                      sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
                     SELECT $1,$2,$1,'bazaar-inherited',$1::uuid::text,l.method_code,true,
                            l.purchased_at,l.matures_at,l.hold_days,l.policy_revision,$3,$4
                     FROM wallet_purchase_lots l WHERE l.purchase_id=$5 AND l.matures_at<=$6",
            )
            .bind(lot)
            .bind(seller)
            .bind(share)
            .bind(share - repaid)
            .bind(purchase)
            .bind(as_of)
            .execute(&mut *db)
            .await?;
        }
        sqlx::query(
            "INSERT INTO wallet_bazaar_sale_allocations
             (id,sale_id,capture_operation_id,position,purchase_id,seller_lot_id,gross_before,gross,net)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",
        )
        .bind(allocation).bind(sale).bind(capture).bind(position).bind(purchase)
        .bind(inherited).bind(before).bind(coins).bind(share).execute(&mut *db).await?;
        before = end;
    }
    if before != gross || debt != 0 {
        return Err(Refusal::TransferStateUnknown.into());
    }
    snapshot(db, capture, seller, Some(as_of)).await
}

/// A verified provider reinstatement returns the original debit's allocations
/// through the Wallet debt and maturity rules, including a linked lot that
/// repaid seller debt when a reservation was released.
pub async fn restore_chargeback_in(
    db: &mut PgConnection,
    account: Uuid,
    source: Uuid,
    debit: Option<Uuid>,
    coins: i64,
) -> Result<(), Error> {
    if coins <= 0 {
        return Err(Refusal::InvalidAmount.into());
    }
    ledger::lock(db, account).await?;
    if let Some(debit) = debit {
        let valid: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT FROM wallet_operations WHERE id=$1 AND account_id=$2 AND kind='adjustment'
                   AND reason IN ('coin-purchase-reversal','bazaar-seller-chargeback') AND amount<=-$3
             )",
        )
        .bind(debit)
        .bind(account)
        .bind(coins)
        .fetch_one(&mut *db)
        .await?;
        if !valid {
            return Err(Refusal::TransferStateUnknown.into());
        }
    }
    let linked_repayment = if debit.is_none() {
        linked_repayment_in(db, account, source, coins).await?
    } else {
        None
    };
    let operation = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
         VALUES($1,'adjustment',$2,$3,$4,'stripe-dispute-reinstatement')",
    )
    .bind(operation)
    .bind(account)
    .bind(coins)
    .bind(source)
    .execute(&mut *db)
    .await?;
    let as_of = clock(db).await?;
    if let Some(debit) = debit {
        crate::maturity::restore(db, account, operation, debit, coins, 0, as_of).await?;
    } else {
        let paid = ledger::credit_deltas(db, operation, account, coins, 0).await?;
        if let Some((purchase, linked)) = linked_repayment {
            sqlx::query(
                "UPDATE wallet_purchase_lots SET remaining=remaining+$2 WHERE purchase_id=$1",
            )
            .bind(purchase)
            .bind((linked - paid).max(0))
            .execute(&mut *db)
            .await?;
        }
    }
    snapshot(db, operation, account, Some(as_of)).await
}

/// Reconstruct the linked portion from immutable release allocations and debt
/// settlements. The release pays linked debts in creation order before it
/// uses any surplus for ordinary repayment. Restore the tail of repayments.
async fn linked_repayment_in(
    db: &mut PgConnection,
    account: Uuid,
    source: Uuid,
    coins: i64,
) -> Result<Option<(Uuid, i64)>, Error> {
    Ok(sqlx::query_as(
        "WITH target AS (
             SELECT a.sale_allocation_id,l.purchase_id
             FROM bazaar_capture_reversal_allocations a
             JOIN wallet_bazaar_sale_allocations s ON s.id=a.sale_allocation_id
             JOIN wallet_purchase_lots l ON l.purchase_id=s.seller_lot_id
             WHERE a.id=$1 AND a.seller=$2 AND l.account_id=$2
         ), related AS (
             SELECT a.id,a.created_at FROM target t
             JOIN bazaar_chargeback_allocations a USING(sale_allocation_id)
             UNION ALL
             SELECT a.id,a.created_at FROM target t
             JOIN bazaar_capture_reversal_allocations a USING(sale_allocation_id)
         ), prior_returns AS (
             SELECT COALESCE(sum(o.amount),0)::bigint AS coins
             FROM wallet_operations o
             WHERE o.reference_id=$1 AND o.account_id=$2 AND o.reason='stripe-dispute-reinstatement'
               AND NOT EXISTS (SELECT FROM wallet_lot_allocations a
                               WHERE a.operation_id=o.id AND a.source_operation_id IS NOT NULL)
         ), repayments AS (
             SELECT s.coins,
                    COALESCE(sum(s.coins) OVER (
                        ORDER BY s.created_at DESC,s.id DESC ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
                    ),0)::bigint AS later,
                    least(s.coins,greatest(0,
                        (SELECT COALESCE(sum(a.coins),0)::bigint FROM wallet_lot_allocations a
                         WHERE a.operation_id=s.credit_operation_id AND a.purchase_id=t.purchase_id
                           AND a.source_operation_id IS NOT NULL)
                        - (SELECT COALESCE(sum(earlier.coins),0)::bigint
                           FROM coin_debt_settlements earlier JOIN related r ON r.id=earlier.reversal_id
                           WHERE earlier.credit_operation_id=s.credit_operation_id
                             AND (r.created_at,r.id) < (own.created_at,own.id))
                    )) AS linked
             FROM target t CROSS JOIN coin_debt_settlements s
             JOIN related own ON own.id=s.reversal_id
             WHERE s.reversal_id=$1 AND s.account_id=$2
         )
         SELECT purchase_id,COALESCE(sum(
             greatest(0,least(linked,$3+p.coins-later-(r.coins-linked))) -
             greatest(0,least(linked,p.coins-later-(r.coins-linked)))
         ),0)::bigint
         FROM target CROSS JOIN repayments r CROSS JOIN prior_returns p GROUP BY purchase_id",
    )
    .bind(source)
    .bind(account)
    .bind(coins)
    .fetch_optional(db)
    .await?)
}

/// Charge a seller only from the identified tranche. The caller records
/// the remaining liability as coin debt in the same transaction.
pub async fn claw_back_in(
    db: &mut PgConnection,
    operation: Uuid,
    seller: Uuid,
    lot: Option<Uuid>,
    coins: i64,
) -> Result<i64, Error> {
    let Some(lot) = lot else { return Ok(0) };
    debit_lot_in(
        db,
        operation,
        seller,
        lot,
        coins,
        "bazaar-seller-chargeback",
    )
    .await
}

pub async fn credit_withheld_capture_in(
    db: &mut PgConnection,
    account: Uuid,
    purchase: Uuid,
    reinstatement: Uuid,
    coins: i64,
) -> Result<(), Error> {
    if coins <= 0 {
        return Err(Refusal::InvalidAmount.into());
    }
    ledger::lock(db, account).await?;
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
         VALUES($1,'adjustment',$2,$3,$4,'stripe-dispute-reinstatement-withheld')",
    )
    .bind(reinstatement)
    .bind(account)
    .bind(coins)
    .bind(purchase)
    .execute(&mut *db)
    .await?;
    let repaid = ledger::credit_paid_restoration(db, reinstatement, account, coins).await?;
    let updated = sqlx::query(
        "UPDATE wallet_purchase_lots SET restored_withheld=restored_withheld+$3,
                 remaining=remaining+$4 WHERE purchase_id=$1 AND account_id=$2",
    )
    .bind(purchase)
    .bind(account)
    .bind(coins)
    .bind(coins - repaid)
    .execute(&mut *db)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(Refusal::PurchaseEvidenceRequired.into());
    }
    let as_of = clock(db).await?;
    snapshot(db, reinstatement, account, Some(as_of)).await
}

pub(crate) async fn debit_lot_in(
    db: &mut PgConnection,
    operation: Uuid,
    account: Uuid,
    lot: Uuid,
    coins: i64,
    reason: &str,
) -> Result<i64, Error> {
    let as_of = clock(db).await?;
    let remaining: i64 = sqlx::query_scalar(
        "SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1 AND account_id=$2",
    )
    .bind(lot)
    .bind(account)
    .fetch_one(&mut *db)
    .await?;
    let debited = remaining.min(coins);
    if debited > 0 {
        sqlx::query("UPDATE wallet_purchase_lots SET remaining=remaining-$2 WHERE purchase_id=$1")
            .bind(lot)
            .bind(debited)
            .execute(&mut *db)
            .await?;
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
             VALUES($1,'adjustment',$2,-$3::bigint,$4,$5)",
        )
        .bind(operation)
        .bind(account)
        .bind(debited)
        .bind(lot)
        .bind(reason)
        .execute(&mut *db)
        .await?;
        sqlx::query(
            "INSERT INTO wallet_lot_allocations(operation_id,position,purchase_id,coins,was_pending)
             SELECT $1,1,purchase_id,$3,matures_at>$4 FROM wallet_purchase_lots WHERE purchase_id=$2",
        )
        .bind(operation).bind(lot).bind(debited).bind(as_of).execute(&mut *db).await?;
        ledger::entry(db, operation, account, -debited, 0).await?;
        snapshot(db, operation, account, Some(as_of)).await?;
    }
    Ok(debited)
}

/// Apply the portion of a verified purchase reversal that the payer owes.
pub async fn reverse_purchase_in(
    db: &mut PgConnection,
    operation: Uuid,
    account: Uuid,
    purchase: Uuid,
    coins: i64,
) -> Result<i64, Error> {
    let as_of = clock(db).await?;
    let debited = ledger::balance(db, account).await?.available.min(coins);
    if debited > 0 {
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
             VALUES($1,'adjustment',$2,-$3::bigint,$4,'coin-purchase-reversal')",
        )
        .bind(operation)
        .bind(account)
        .bind(debited)
        .bind(purchase)
        .execute(&mut *db)
        .await?;
        allocate(
            db,
            operation,
            account,
            debited,
            Spend::PurchaseReversal(Some(purchase)),
            Some(as_of),
        )
        .await?;
        ledger::entry(db, operation, account, -debited, 0).await?;
        snapshot(db, operation, account, Some(as_of)).await?;
    }
    Ok(debited)
}

/// Refund the original deposit even when the caller now runs with maturity
/// disabled. The listing's immutable refund binding supplies the operation ID.
pub async fn refund_deposit_in(
    db: &mut PgConnection,
    operation: Uuid,
    listing: Uuid,
    amount: i64,
) -> Result<(), Error> {
    let seller: Uuid = sqlx::query_scalar(
        "SELECT account_id FROM wallet_operations WHERE id=$1 AND reference_id=$1
         AND amount=-$2::bigint AND reason='bazaar-listing-deposit'",
    )
    .bind(listing)
    .bind(amount)
    .fetch_optional(&mut *db)
    .await?
    .ok_or(Refusal::ReservationMissing)?;
    ledger::lock(db, seller).await?;
    let inserted = sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
         VALUES($1,'adjustment',$2,$3,$4,'bazaar-listing-deposit-refund')
         ON CONFLICT(id) DO NOTHING",
    )
    .bind(operation)
    .bind(seller)
    .bind(amount)
    .bind(listing)
    .execute(&mut *db)
    .await?;
    if inserted.rows_affected() == 0 {
        let same: bool = sqlx::query_scalar(
            "SELECT account_id=$2 AND amount=$3 AND reference_id=$4
               AND reason='bazaar-listing-deposit-refund' FROM wallet_operations WHERE id=$1",
        )
        .bind(operation)
        .bind(seller)
        .bind(amount)
        .bind(listing)
        .fetch_one(&mut *db)
        .await?;
        return if same {
            Ok(())
        } else {
            Err(Refusal::TransferStateUnknown.into())
        };
    }
    let capacity = sqlx::query(
        "DELETE FROM wallet_incoming_capacity WHERE id=$1 AND account_id=$2 AND amount=$3",
    )
    .bind(listing)
    .bind(seller)
    .bind(amount)
    .execute(&mut *db)
    .await?;
    if capacity.rows_affected() != 1 {
        return Err(Refusal::ReservationMissing.into());
    }
    let tracked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM wallet_lot_allocations WHERE operation_id=$1)",
    )
    .bind(listing)
    .fetch_one(&mut *db)
    .await?;
    if !tracked && !crate::coin_maturity_enabled() {
        return ledger::credit(db, operation, seller, amount).await;
    }
    let as_of = clock(db).await?;
    crate::maturity::restore(db, seller, operation, listing, amount, 0, as_of).await?;
    snapshot(db, operation, seller, Some(as_of)).await
}

/// Attribute an existing pre-activation reserve to the untracked opening
/// balance, without posting another reserve or changing its original receipt.
pub async fn retain_legacy_reserve_in(
    db: &mut PgConnection,
    operation: Uuid,
    (reservation, account): (Uuid, Uuid),
    coins: i64,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO wallet_lot_allocations(operation_id,position,coins,was_pending)
         VALUES($1,1,$2,false)",
    )
    .bind(operation)
    .bind(coins)
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "INSERT INTO wallet_bazaar_reserve_sources(operation_id,reservation,account_id)
         VALUES($1,$2,$3)",
    )
    .bind(operation)
    .bind(reservation)
    .bind(account)
    .execute(db)
    .await?;
    Ok(())
}
