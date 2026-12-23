//! Coin debt (owner decision 2026-11-14). A purchase reversal the balance could
//! not cover is recorded by payments as a held reversal: its `coins - debited`
//! less what credits have since repaid (`coin_outstanding_debts`) is still owed.
//! Every coin credit pays that debt first, oldest first, in the credit's
//! transaction and under the wallet account lock the credit already holds.
//! While anything is owed, outgoing transfers and market listings are refused.
//! The debt rows are read through the view only; no payments code is called.
use crate::{Error, Refusal};
use sqlx::PgConnection;
use uuid::Uuid;

/// Coins the account still owes, 0 when none. The caller holds the wallet
/// account lock when the answer decides a mutation.
pub async fn outstanding_debt(connection: &mut PgConnection, account: Uuid) -> Result<i64, Error> {
    let owed: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(owed),0)::bigint FROM coin_outstanding_debts WHERE account_id=$1 AND owed>0",
    )
    .bind(account)
    .fetch_one(connection)
    .await?;
    Ok(owed)
}

/// Refuse an outgoing effect while debt is outstanding.
pub(crate) async fn unlocked(connection: &mut PgConnection, account: Uuid) -> Result<(), Error> {
    if outstanding_debt(connection, account).await? > 0 {
        return Err(Refusal::DebtOutstanding.into());
    }
    Ok(())
}

/// Oldest debts a single credit can settle under the wallet lock.
pub(crate) async fn repayable_debts(
    tx: &mut PgConnection,
    account: Uuid,
    coins: i64,
) -> Result<Vec<(Uuid, Option<Uuid>, i64)>, Error> {
    // Refusal rolls back an ordinary credit that would exceed its work budget.
    let mut debts = oldest_debts(tx, account, 129).await?;
    if debts.len() > 128 {
        let covered: i128 = debts
            .iter()
            .take(128)
            .map(|(_, _, owed)| i128::from(*owed))
            .sum();
        if covered < i128::from(coins) {
            return Err(Refusal::TransferStateUnknown.into());
        }
        debts.truncate(128);
    }
    Ok(debts)
}

async fn oldest_debts(
    tx: &mut PgConnection,
    account: Uuid,
    limit: i64,
) -> Result<Vec<(Uuid, Option<Uuid>, i64)>, Error> {
    Ok(sqlx::query_as(
        "SELECT reversal_id,order_id,owed FROM coin_outstanding_debts
         WHERE account_id=$1 AND owed>0 ORDER BY created_at,reversal_id LIMIT $2",
    )
    .bind(account)
    .bind(limit)
    .fetch_all(tx)
    .await?)
}

/// A verified, paid package must deliver even if intervening repayments mean
/// its credit now needs more rows. Apply bounded batches under the same lock
/// and transaction, with at most one debt row per coin in the paid package.
pub(crate) async fn settle_paid_topup(
    tx: &mut PgConnection,
    credit: Uuid,
    account: Uuid,
    coins: i64,
) -> Result<i64, Error> {
    let mut remaining = coins;
    while remaining > 0 {
        let debts = oldest_debts(tx, account, 128).await?;
        let last_batch = debts.len() < 128;
        remaining -= settle_batch(tx, credit, account, remaining, debts).await?;
        if last_batch {
            break;
        }
    }
    Ok(coins - remaining)
}

/// Pay the account's debt from a credit of `coins` that was just entered under
/// operation `credit`, with the wallet account row already locked. The held
/// reversals are locked oldest first; each one paid gets a settlement row and
/// an audit row. One `debt_settlement` operation takes the total back from the
/// balance, never more than the credit, so the balance cannot go negative.
/// Returns the coins applied. A credit requiring more than 128 debt rows
/// refuses atomically; smaller credits can continue repaying the bounded prefix.
pub(crate) async fn settle(
    tx: &mut PgConnection,
    credit: Uuid,
    account: Uuid,
    coins: i64,
) -> Result<i64, Error> {
    let debts = repayable_debts(tx, account, coins).await?;
    settle_batch(tx, credit, account, coins, debts).await
}

async fn settle_batch(
    tx: &mut PgConnection,
    credit: Uuid,
    account: Uuid,
    coins: i64,
    debts: Vec<(Uuid, Option<Uuid>, i64)>,
) -> Result<i64, Error> {
    let reversals: Vec<_> = debts
        .iter()
        .filter_map(|(reversal, order, _)| order.map(|_| *reversal))
        .collect();
    // Fully repaid historical reversals do not consume the credit work budget.
    sqlx::query("SELECT id FROM coin_purchase_reversals WHERE id=ANY($1) ORDER BY created_at,id LIMIT 128 FOR UPDATE")
        .bind(&reversals).fetch_all(&mut *tx).await?;
    let mut remaining = coins;
    let mut reversal_ids = Vec::new();
    let mut order_ids = Vec::new();
    let mut amounts_owed = Vec::new();
    let mut payments = Vec::new();
    for (reversal, order, owed) in debts {
        if remaining == 0 {
            break;
        }
        let applied = remaining.min(owed);
        remaining -= applied;
        reversal_ids.push(reversal);
        order_ids.push(order);
        amounts_owed.push(owed);
        payments.push(applied);
    }
    let total = coins - remaining;
    if total == 0 {
        return Ok(0);
    }
    let settlement = Uuid::now_v7();
    sqlx::query("INSERT INTO wallet_operations (id,kind,account_id,amount,reference_id) VALUES ($1,'debt_settlement',$2,$3,$4)")
        .bind(settlement).bind(account).bind(total).bind(credit)
        .execute(&mut *tx).await?;
    crate::ledger::insert_entry(tx, settlement, account, -total, 0).await?;
    sqlx::query(
        "WITH payments AS (
            SELECT * FROM unnest($4::uuid[],$5::uuid[],$6::bigint[],$7::bigint[])
                AS p(reversal,order_id,owed,coins)
         ), debts AS (
            INSERT INTO coin_debt_settlements
                (id,reversal_id,account_id,credit_operation_id,settlement_operation_id,coins,owed_before)
            SELECT uuidv7(),reversal,$1,$2,$3,coins,owed FROM payments
         )
         INSERT INTO audit_log (actor,action,target,before,after,request_id)
         SELECT NULL,'wallet.coin_debt_settled',reversal::text,jsonb_build_object('owed',owed),
                jsonb_build_object('owed',owed-coins,'applied',coins,'account_id',$1::uuid,
                 'order_id',order_id,'credit_operation_id',$2::uuid,'settlement_operation_id',$3::uuid),$2
         FROM payments",
    )
    .bind(account)
    .bind(credit)
    .bind(settlement)
    .bind(reversal_ids)
    .bind(order_ids)
    .bind(amounts_owed)
    .bind(payments)
    .execute(&mut *tx)
    .await?;
    Ok(total)
}

/// Refuse a new spend under the caller's wallet account lock. Committed replays
/// and safe returns stay available.
pub async fn check_payer_in(connection: &mut PgConnection, account: Uuid) -> Result<(), Error> {
    check_reserved_payer_in(connection, account).await?;
    check_spendable_balance_in(connection, account).await
}

/// Apply the outgoing guard when consuming an existing reservation. These
/// captures retain the reservation's original authorization against debt.
pub(crate) async fn check_reserved_payer_in(
    connection: &mut PgConnection,
    account: Uuid,
) -> Result<(), Error> {
    crate::market_inventory::check_account(connection, account).await?;
    crate::outgoing::check(connection, account).await
}

/// Own purchases still need an unencumbered balance.
pub(crate) async fn check_spendable_balance_in(
    connection: &mut PgConnection,
    account: Uuid,
) -> Result<(), Error> {
    let held: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM coin_purchase_holds WHERE account_id=$1)")
            .bind(account)
            .fetch_one(&mut *connection)
            .await?;
    if held {
        return Err(Refusal::DebtOutstanding.into());
    }
    unlocked(connection, account).await
}

/// For a module that moves coins inside its own transaction (bazaar): the
/// caller's open transaction, with the wallet account row already locked
/// `FOR UPDATE`, refuses an outgoing coin effect of `account` while it owes
/// coins (`Refusal::DebtOutstanding`).
pub async fn unlocked_in(connection: &mut PgConnection, account: Uuid) -> Result<(), Error> {
    unlocked(connection, account).await
}

/// Debit available coins inside the caller's transaction. The caller locks the
/// wallet row and claims the operation ID before calling this function.
pub async fn debit_in(
    connection: &mut PgConnection,
    operation: Uuid,
    account: Uuid,
    coins: i64,
) -> Result<(), Error> {
    if coins <= 0 {
        return Err(Refusal::InvalidAmount.into());
    }
    check_payer_in(connection, account).await?;
    let as_of = crate::maturity::clock_if(connection, crate::coin_maturity_enabled()).await?;
    crate::maturity::allocate(
        connection,
        operation,
        account,
        coins,
        crate::maturity::Spend::Eligible,
        as_of,
    )
    .await?;
    crate::ledger::entry(connection, operation, account, -coins, 0).await?;
    crate::maturity::snapshot(connection, operation, account, as_of).await
}

/// [`debit_in`] for the account's own use (the coin maturity amendment, such as
/// featuring its own listing): immature purchase coins are spent first and the
/// account recovery hold does not apply. Purchase hold, coin debt, staff freeze
/// and provider loss still refuse. With coin maturity off and no pending lot it
/// is exactly [`debit_in`], as for a reservation. Same preconditions.
pub async fn debit_own_use_in(
    connection: &mut PgConnection,
    operation: Uuid,
    account: Uuid,
    coins: i64,
) -> Result<(), Error> {
    if coins <= 0 {
        return Err(Refusal::InvalidAmount.into());
    }
    let maturity = crate::coin_maturity_enabled();
    let as_of = crate::maturity::clock_if(connection, maturity).await?;
    // Without a clock there is no purchase inventory at all.
    let own_use = maturity
        || match as_of {
            Some(as_of) => {
                sqlx::query_scalar(
                    "SELECT EXISTS(SELECT FROM wallet_purchase_lots
                     WHERE account_id=$1 AND remaining>0 AND matures_at>$2)",
                )
                .bind(account)
                .bind(as_of)
                .fetch_one(&mut *connection)
                .await?
            }
            None => false,
        };
    if !own_use {
        return debit_in(connection, operation, account, coins).await;
    }
    crate::market_inventory::check_account(connection, account).await?;
    check_spendable_balance_in(connection, account).await?;
    crate::outgoing::check_rollback_own_use(connection, account).await?;
    crate::maturity::allocate(
        connection,
        operation,
        account,
        coins,
        crate::maturity::Spend::OwnUse,
        as_of,
    )
    .await?;
    crate::ledger::entry(connection, operation, account, -coins, 0).await?;
    crate::maturity::snapshot(connection, operation, account, as_of).await
}

/// For a module that moves coins inside its own transaction (bazaar): enter a
/// credit of `coins` to `account` under the caller's wallet operation
/// `operation`, then pay the account's debt from it as every wallet credit
/// does. Same preconditions as [`unlocked_in`]; the caller's operation id is
/// its idempotency key and the caller commits or rolls back.
pub async fn credit_in(
    connection: &mut PgConnection,
    operation: Uuid,
    account: Uuid,
    coins: i64,
) -> Result<(), Error> {
    if coins <= 0 {
        return Err(Refusal::InvalidAmount.into());
    }
    let as_of = crate::maturity::clock_if(connection, crate::coin_maturity_enabled()).await?;
    let deposit = if as_of.is_some() {
        sqlx::query_scalar(
            "SELECT reference_id FROM wallet_operations
             WHERE id=$1 AND account_id=$2 AND amount=$3 AND reason='bazaar-listing-deposit-refund'",
        )
        .bind(operation)
        .bind(account)
        .bind(coins)
        .fetch_optional(&mut *connection)
        .await?
    } else {
        None
    };
    if let (Some(as_of), Some(deposit)) = (as_of, deposit) {
        crate::maturity::restore(connection, account, operation, deposit, coins, 0, as_of).await?;
    } else {
        crate::ledger::credit(connection, operation, account, coins).await?;
    }
    crate::maturity::snapshot(connection, operation, account, as_of).await
}
