#[path = "../../wallet/tests/maturity_support/mod.rs"]
mod database;
mod maturity_support;

use database::{Database, TestResult};
use maturity_support::{BUYER, Game, SELLER};
use oteryn_bazaar::State;
use std::process::Command;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const CHILD: &str = "BAZAAR_MATURITY_ACCEPTANCE_CHILD";
const FLAG: &str = "OTERYN_COIN_MATURITY_ENABLED";

async fn run_case(test: &str, maturity: bool) -> TestResult {
    // This flag is process-wide. Re-exec only this test so both modes can run
    // in the same Cargo invocation without mutating another test's environment.
    if std::env::var(CHILD).as_deref() != Ok(test) {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["--exact", test, "--nocapture"])
            .env(CHILD, test);
        if maturity {
            command.env(FLAG, "true");
        } else {
            command.env_remove(FLAG);
        }
        let status = command.status()?;
        assert!(status.success(), "{test} subprocess exited with {status}");
        return Ok(());
    }

    assert_eq!(oteryn_wallet::coin_maturity_enabled(), maturity);
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?;
    let result = sale(&db, maturity).await;
    let cleanup = db.close().await;
    result.and(cleanup)
}

#[tokio::test]
async fn bazaar_reoffer_reserves_equal_timestamp_lots_by_purchase_id() -> TestResult {
    run_case(
        "bazaar_reoffer_reserves_equal_timestamp_lots_by_purchase_id",
        true,
    )
    .await
}

#[tokio::test]
async fn maturity_flag_unset_keeps_legacy_bazaar_release_and_settlement() -> TestResult {
    run_case(
        "maturity_flag_unset_keeps_legacy_bazaar_release_and_settlement",
        false,
    )
    .await
}

async fn sale(db: &Database, maturity: bool) -> TestResult {
    let purchased = db.clock().await?;
    db.account(SELLER).await?;
    db.account(BUYER).await?;
    let [lower, higher] = [
        Uuid::from_u128(0x0192a000_0000_7000_8000_000000000101),
        Uuid::from_u128(0x0192a000_0000_7000_8000_000000000102),
    ];
    for purchase in [higher, lower] {
        db.credit_purchase(BUYER, purchase, purchased, 100, maturity)
            .await?;
    }
    let wallet = db.wallet(maturity);
    let credited = wallet.maturity_balance(BUYER).await?;
    let expected_split = if maturity { (0, 200) } else { (200, 0) };
    assert_eq!((credited.transferable, credited.pending), expected_split);
    if maturity {
        db.set_clock(purchased + Duration::days(30)).await?;
    }
    let opening = wallet.maturity_balance(BUYER).await?;
    assert_eq!(
        (
            opening.available,
            opening.transferable,
            opening.pending,
            opening.reserved
        ),
        (200, 200, 0, 0)
    );
    let terms: Vec<(Uuid, OffsetDateTime, OffsetDateTime)> = sqlx::query_as(
        "SELECT purchase_id,purchased_at,matures_at FROM wallet_purchase_lots
         WHERE account_id=$1 ORDER BY purchase_id",
    )
    .bind(BUYER)
    .fetch_all(&db.pool)
    .await?;
    let matures = purchased + Duration::days(30);
    let expected_terms = if maturity {
        vec![(lower, purchased, matures), (higher, purchased, matures)]
    } else {
        vec![]
    };
    assert_eq!(terms, expected_terms);
    let expected = if maturity {
        vec![(lower, 100), (higher, 50)]
    } else {
        vec![]
    };

    let game = Game::open(db).await?;
    let listing = game.listing(db, db.clock().await?, 150).await?;
    assert_eq!(listing.state, State::Active);
    let first = game.market.offer(listing.id, BUYER, 150, "first").await?;
    let (first_operation, first_allocations) = allocations(db, first.id).await?;
    assert_eq!(first_allocations, expected);
    assert_eq!(wallet.balance(BUYER).await?.reserved, 150);
    game.market
        .reject_offer(listing.id, SELLER, first.id)
        .await?;
    let after_release = wallet.maturity_balance(BUYER).await?;
    assert_eq!(
        (
            after_release.available,
            after_release.transferable,
            after_release.pending,
            after_release.reserved
        ),
        (200, 200, 0, 0)
    );

    let second = game.market.offer(listing.id, BUYER, 150, "second").await?;
    let (second_operation, second_allocations) = allocations(db, second.id).await?;
    assert_ne!(second.id, first.id);
    assert_ne!(second_operation, first_operation);
    assert_eq!(second_allocations, expected);
    assert_eq!(
        game.market
            .offer(listing.id, BUYER, 150, "second")
            .await?
            .id,
        second.id
    );
    game.market
        .accept_offer(listing.id, SELLER, second.id)
        .await?;
    let sale = game.market.settle(listing.id, "payment").await?;
    assert_eq!(
        (
            sale.buyer,
            sale.seller,
            sale.amount,
            sale.commission,
            sale.seller_net
        ),
        (BUYER, SELLER, 150, 15, 135)
    );
    assert_eq!(wallet.balance(SELLER).await?.available, 0);
    assert_eq!(game.market.settle(listing.id, "payment").await?, sale);

    game.deliver(db, &sale).await?;
    game.market.complete_delivery(listing.id).await?;
    assert_eq!(game.market.get(listing.id).await?.state, State::Completed);
    let buyer = wallet.maturity_balance(BUYER).await?;
    let seller = wallet.maturity_balance(SELLER).await?;
    assert_eq!(
        (
            buyer.available,
            buyer.transferable,
            buyer.pending,
            buyer.reserved
        ),
        (50, 50, 0, 0)
    );
    assert_eq!(
        (
            seller.available,
            seller.transferable,
            seller.pending,
            seller.reserved
        ),
        (135, 135, 0, 0)
    );
    Ok(())
}

async fn allocations(db: &Database, reservation: Uuid) -> TestResult<(Uuid, Vec<(Uuid, i64)>)> {
    let operation = sqlx::query_scalar(
        "SELECT id FROM wallet_operations WHERE reference_id=$1 AND account_id=$2 AND kind='reserve'",
    )
    .bind(reservation)
    .bind(BUYER)
    .fetch_one(&db.pool)
    .await?;
    let lots = sqlx::query_as(
        "SELECT purchase_id,coins FROM wallet_lot_allocations WHERE operation_id=$1 ORDER BY position",
    )
    .bind(operation)
    .fetch_all(&db.pool)
    .await?;
    Ok((operation, lots))
}
