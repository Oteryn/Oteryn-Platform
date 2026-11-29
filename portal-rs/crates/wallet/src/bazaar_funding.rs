//! Lot accounting for the mature-only Bazaar coin rail.
use crate::{
    Error, Refusal, ledger,
    maturity::{Spend, allocate, balance_at, clock, snapshot},
};
use sqlx::PgConnection;
use time::OffsetDateTime;
use uuid::Uuid;

// Both Bazaar funding and payer reversals use the eligible allocation order.
// Only a reversal can draw pending coins, starting with its own purchase.
async fn allocate_lots(
    db: &mut PgConnection,
    operation: Uuid,
    account: Uuid,
    coins: i64,
    as_of: OffsetDateTime,
    reversed: Option<Uuid>,
) -> Result<(), Error> {
    let balance = balance_at(db, account, Some(as_of)).await?;
    if coins > balance.available {
        return Err(Refusal::InsufficientFunds.into());
    }
    if reversed.is_none() && coins > balance.transferable {
        // Use the standard refusal, including the next sufficient maturity
        // date. The allocator returns before writing in this case.
        return allocate(db, operation, account, coins, Spend::Eligible, Some(as_of)).await;
    }
    sqlx::query(
        "WITH inventory AS (
            SELECT l.purchase_id,l.remaining,l.matures_at>$4 AS pending,
                   row_number() OVER (ORDER BY
                       (l.matures_at>$4) DESC,
                       (l.matures_at>$4 AND l.purchase_id=$5) DESC NULLS LAST,
                       (l.matures_at<=$4 AND a.id IS NOT NULL) DESC,
                       CASE WHEN l.matures_at<=$4 THEN l.matures_at END,
                       l.purchased_at,COALESCE(a.purchase_id,l.purchase_id),a.id) AS position
            FROM wallet_purchase_lots l
            LEFT JOIN wallet_bazaar_sale_allocations a ON a.seller_lot_id=l.purchase_id
            WHERE l.account_id=$2 AND l.remaining>0
                AND ($5 IS NOT NULL OR (l.matures_at<=$4 AND NOT EXISTS (
                    SELECT 1 FROM bazaar_reversal_waits w WHERE w.order_id=l.purchase_id)))
        ), prefix AS (
            SELECT *,COALESCE(sum(remaining) OVER (
                ORDER BY position ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
            ),0)::bigint AS prior FROM inventory
        ), debited AS (
            UPDATE wallet_purchase_lots l SET remaining=l.remaining-least(p.remaining,$3-p.prior)
            FROM prefix p WHERE l.purchase_id=p.purchase_id AND p.prior<$3
            RETURNING l.purchase_id,least(p.remaining,$3-p.prior) AS coins,p.pending,p.position
        ), totals AS (
            SELECT $3-COALESCE(sum(coins),0)::bigint AS untracked,count(*)+1 AS last FROM debited
        )
        INSERT INTO wallet_lot_allocations(operation_id,position,purchase_id,coins,was_pending)
        SELECT $1,position,purchase_id,coins,pending FROM debited
        UNION ALL SELECT $1,last,NULL,untracked,false FROM totals WHERE untracked>0",
    )
    .bind(operation)
    .bind(account)
    .bind(coins)
    .bind(as_of)
    .bind(reversed)
    .execute(db)
    .await?;
    Ok(())
}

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
    allocate_lots(db, operation, account, coins, as_of, None).await?;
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
    let lots: Vec<(Option<Uuid>, i64)> = sqlx::query_as(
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
        SELECT purchase_id,coins FROM taken ORDER BY position",
    )
    .bind(reservation)
    .bind(account)
    .bind(operation)
    .bind(coins)
    .bind(release)
    .fetch_all(&mut *db)
    .await?;
    if lots.iter().map(|&(_, n)| n).sum::<i64>() != coins {
        return Err(Refusal::TransferStateUnknown.into());
    }
    if release {
        return_lots(db, operation, account, coins, lots).await?;
    }
    snapshot(db, operation, account, Some(as_of)).await
}

/// Prefer the debt attached to an encumbered tranche before using its return
/// to pay unrelated debt. All remaining proceeds follow the normal debt order.
async fn return_lots(
    db: &mut PgConnection,
    operation: Uuid,
    account: Uuid,
    gross: i64,
    mut lots: Vec<(Option<Uuid>, i64)>,
) -> Result<(), Error> {
    let purchases: Vec<_> = lots.iter().filter_map(|(purchase, _)| *purchase).collect();
    let linked: Vec<(Uuid, Uuid, i64)> = sqlx::query_as(
        "SELECT a.seller_lot_id,d.reversal_id,d.owed
         FROM wallet_bazaar_sale_allocations a
         JOIN bazaar_chargeback_allocations c ON c.sale_allocation_id=a.id
         JOIN coin_outstanding_debts d ON d.reversal_id=c.id
         WHERE a.seller_lot_id=ANY($1) AND d.account_id=$2 AND d.owed>0
         ORDER BY d.created_at,d.reversal_id",
    )
    .bind(purchases)
    .bind(account)
    .fetch_all(&mut *db)
    .await?;
    let mut remaining = gross;
    let mut payments = std::collections::BTreeMap::new();
    for (purchase, id, owed) in linked {
        let mut repaid = 0;
        for (_, coins) in lots.iter_mut().filter(|(lot, _)| *lot == Some(purchase)) {
            let applied = (*coins).min(owed - repaid);
            *coins -= applied;
            repaid += applied;
        }
        if repaid > 0 {
            payments.insert(id, (None, owed, repaid));
            remaining -= repaid;
        }
    }
    let mut other_debt = if payments.is_empty() {
        ledger::credit_deltas(db, operation, account, gross, -gross).await?
    } else {
        let surplus = remaining;
        for (id, order, owed) in crate::debt::repayable_debts(db, account, remaining).await? {
            let payment = payments.entry(id).or_insert((order, owed, 0));
            let applied = remaining.min(owed - payment.2);
            payment.2 += applied;
            remaining -= applied;
            if remaining == 0 {
                break;
            }
        }
        ledger::entry(db, operation, account, gross, -gross).await?;
        let settlement = Uuid::now_v7();
        let total = gross - remaining;
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id)
             VALUES($1,'debt_settlement',$2,$3,$4)",
        )
        .bind(settlement)
        .bind(account)
        .bind(total)
        .bind(operation)
        .execute(&mut *db)
        .await?;
        ledger::entry(db, settlement, account, -total, 0).await?;
        for (id, (order, owed, coins)) in payments {
            if coins == 0 {
                continue;
            }
            sqlx::query(
                "INSERT INTO coin_debt_settlements
                 (id,reversal_id,account_id,credit_operation_id,settlement_operation_id,coins,owed_before)
                 VALUES($1,$2,$3,$4,$5,$6,$7)",
            ).bind(Uuid::now_v7()).bind(id).bind(account).bind(operation).bind(settlement)
             .bind(coins).bind(owed).execute(&mut *db).await?;
            sqlx::query(
                "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 VALUES(NULL,'wallet.coin_debt_settled',$1,jsonb_build_object('owed',$2::bigint),
                   jsonb_build_object('owed',$2::bigint-$3::bigint,'applied',$3::bigint,
                     'account_id',$4::uuid,'order_id',$5::uuid,'credit_operation_id',$6::uuid,
                     'settlement_operation_id',$7::uuid),$6)",
            )
            .bind(id.to_string())
            .bind(owed)
            .bind(coins)
            .bind(account)
            .bind(order)
            .bind(operation)
            .bind(settlement)
            .execute(&mut *db)
            .await?;
        }
        surplus - remaining
    };
    for (purchase, coins) in lots {
        let repaid = coins.min(other_debt);
        other_debt -= repaid;
        if let Some(purchase) = purchase.filter(|_| coins > repaid) {
            sqlx::query(
                "UPDATE wallet_purchase_lots SET remaining=remaining+$2 WHERE purchase_id=$1",
            )
            .bind(purchase)
            .bind(coins - repaid)
            .execute(&mut *db)
            .await?;
        }
    }
    Ok(())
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
    let as_of = clock(db).await?;
    let mut debt = ledger::credit_deltas(db, capture, seller, net, 0).await?;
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
    let as_of = clock(db).await?;
    let remaining: i64 = sqlx::query_scalar(
        "SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1 AND account_id=$2",
    )
    .bind(lot)
    .bind(seller)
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
             VALUES($1,'adjustment',$2,-$3::bigint,$4,'bazaar-seller-chargeback')",
        )
        .bind(operation)
        .bind(seller)
        .bind(debited)
        .bind(lot)
        .execute(&mut *db)
        .await?;
        sqlx::query(
            "INSERT INTO wallet_lot_allocations(operation_id,position,purchase_id,coins,was_pending)
             SELECT $1,1,purchase_id,$3,matures_at>$4 FROM wallet_purchase_lots WHERE purchase_id=$2",
        )
        .bind(operation).bind(lot).bind(debited).bind(as_of).execute(&mut *db).await?;
        ledger::entry(db, operation, seller, -debited, 0).await?;
        snapshot(db, operation, seller, Some(as_of)).await?;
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
        allocate_lots(db, operation, account, debited, as_of, Some(purchase)).await?;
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
