//! Runs the operator command against isolated PostgreSQL wallet ledgers.
use sqlx::{AssertSqlSafe, PgPool};
use std::process::Command;
use uuid::Uuid;

const BUYER: Uuid = Uuid::from_u128(1);
const SELLER: Uuid = Uuid::from_u128(2);
const HOLD: Uuid = Uuid::from_u128(20);
const SALE: Uuid = Uuid::from_u128(21);
const CAPTURE: Uuid = Uuid::from_u128(22);

struct Report {
    success: bool,
    stdout: String,
}

async fn reconcile_lots(
    account: Uuid,
    seed: impl AsyncFnOnce(&PgPool, &str) -> Result<(), Box<dyn std::error::Error>>,
) -> Result<Report, Box<dyn std::error::Error>> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = oteryn_db::lazy_pool(&url)?;
    let schema = format!("reconcile_cli_{}", Uuid::now_v7().simple());
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped_url = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let pool = oteryn_db::lazy_pool(&scoped_url)?;
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let result = async {
        oteryn_db::migrate(&pool).await?;
        seed(&pool, &scoped_url).await?;
        command(&scoped_url, account, true)
    }
    .await;
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}

fn command(url: &str, account: Uuid, maturity: bool) -> Result<Report, Box<dyn std::error::Error>> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
    command
        .args(["admin-cli", "wallet", "reconcile-lots", "--account"])
        .arg(account.to_string())
        .env_clear()
        .env("OTERYN_ENV", "testing")
        .env("OTERYN_DATABASE_URL", url);
    if maturity {
        command.env("OTERYN_COIN_MATURITY_ENABLED", "true");
    }
    let output = command.output()?;
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(Report {
        success: output.status.success(),
        stdout: String::from_utf8(output.stdout)?,
    })
}

fn assert_clean(report: Report) {
    assert!(report.success, "{}", report.stdout);
    assert_eq!(
        report.stdout,
        "Wallet lot reconciliation: 1 account(s) checked, 0 violation(s)\n"
    );
}

const OPENING_COINS: &str = "
    INSERT INTO wallet_accounts (account_id) VALUES ('00000000-0000-0000-0000-000000000001');
    INSERT INTO wallet_operations (id, kind, account_id, amount) VALUES
        ('00000000-0000-0000-0000-000000000010', 'adjustment', '00000000-0000-0000-0000-000000000001', 100);
    INSERT INTO wallet_entries (id, operation_id, account_id, available_delta, reserved_delta)
        SELECT uuidv7(), id, account_id, amount, 0 FROM wallet_operations;
";

#[tokio::test]
async fn reconcile_lots_accepts_open_pre_cutover_market_hold()
-> Result<(), Box<dyn std::error::Error>> {
    let report = reconcile_lots(BUYER, async |pool, _| {
        sqlx::raw_sql(OPENING_COINS).execute(pool).await?;
        sqlx::raw_sql("
            INSERT INTO wallet_operations (id, kind, account_id, amount, reason) VALUES
                ('00000000-0000-0000-0000-000000000011', 'reserve', '00000000-0000-0000-0000-000000000001', 30, 'gold-price:400');
            INSERT INTO wallet_entries (id, operation_id, account_id, available_delta, reserved_delta)
                SELECT uuidv7(), id, account_id, -amount, amount FROM wallet_operations WHERE kind = 'reserve';
            INSERT INTO wallet_reservations (id, account_id, amount)
                SELECT id, account_id, amount FROM wallet_operations WHERE kind = 'reserve';
        ").execute(pool).await?;
        Ok(())
    }).await?;
    assert_clean(report);
    Ok(())
}

// Capture slices are 20 untracked and two 40-coin purchases. Of the 90
// proceeds, the first 30 pay debt: 18 untracked and 12 from the first lot.
const SALE_WITH_DEBT: &str = "
    INSERT INTO wallet_accounts (account_id) VALUES
        ('00000000-0000-0000-0000-000000000001'), ('00000000-0000-0000-0000-000000000002');
    INSERT INTO accounts (id, email, password_hash, status, locale) VALUES
        ('00000000-0000-0000-0000-000000000001', 'buyer@example.invalid', 'unused', 'active', 'en');
    INSERT INTO bazaar_listings (id, owner, kind, form, currency, price, accept_offers, state, ends_at, mature_coin_funding)
        VALUES ('00000000-0000-0000-0000-000000000014', '00000000-0000-0000-0000-000000000002',
                'character', 'auction', 'coins', 100, false, 'completed', now(), true);
    INSERT INTO bazaar_settlements (id, listing_id, buyer, seller, currency, amount, commission, seller_net, reservation, idempotency_key, completed_at)
        SELECT '00000000-0000-0000-0000-000000000015', id, '00000000-0000-0000-0000-000000000001', owner,
               'coins', 100, 10, 90, id, 'fixture', now() FROM bazaar_listings WHERE id = '00000000-0000-0000-0000-000000000014';
    INSERT INTO wallet_operations (id, kind, account_id, counterparty_id, amount, reference_id) VALUES
        ('00000000-0000-0000-0000-000000000012', 'transfer', '00000000-0000-0000-0000-000000000001', '00000000-0000-0000-0000-000000000002', 30, NULL),
        ('00000000-0000-0000-0000-000000000013', 'transfer_reversal', '00000000-0000-0000-0000-000000000001', '00000000-0000-0000-0000-000000000002', 30, '00000000-0000-0000-0000-000000000012'),
        ('00000000-0000-0000-0000-000000000016', 'capture', '00000000-0000-0000-0000-000000000001', '00000000-0000-0000-0000-000000000002', 100, '00000000-0000-0000-0000-000000000015'),
        ('00000000-0000-0000-0000-000000000017', 'top_up', '00000000-0000-0000-0000-000000000001', NULL, 40, NULL),
        ('00000000-0000-0000-0000-000000000018', 'top_up', '00000000-0000-0000-0000-000000000001', NULL, 40, NULL);
    INSERT INTO wallet_transfers (id, sender_id, recipient_id, amount)
        SELECT id, account_id, counterparty_id, amount FROM wallet_operations WHERE kind = 'transfer';
    INSERT INTO wallet_transfer_reversals (id, transfer_id, actor_id, debited)
        SELECT id, reference_id, account_id, 0 FROM wallet_operations WHERE kind = 'transfer_reversal';
    INSERT INTO wallet_purchase_lots (purchase_id, account_id, credit_operation_id, provider, capture_id, method_code,
        sandbox, purchased_at, matures_at, hold_days, policy_revision, credited, remaining)
        SELECT id, account_id, id, 'fixture', id::text, 'card', true,
               now() - interval '720 hours', now(), 30, 'fixture', amount, 0
        FROM wallet_operations WHERE kind = 'top_up';
    INSERT INTO wallet_lot_allocations (operation_id, position, purchase_id, coins, was_pending) VALUES
        ('00000000-0000-0000-0000-000000000016', 1, NULL, 20, false),
        ('00000000-0000-0000-0000-000000000016', 2, '00000000-0000-0000-0000-000000000017', 40, false),
        ('00000000-0000-0000-0000-000000000016', 3, '00000000-0000-0000-0000-000000000018', 40, false);
";

#[tokio::test]
async fn reconcile_lots_accepts_inherited_proceeds_after_capture_debt()
-> Result<(), Box<dyn std::error::Error>> {
    let report = reconcile_lots(SELLER, async |pool, _| {
        let mut tx = pool.begin().await?;
        sqlx::raw_sql(SALE_WITH_DEBT).execute(&mut *tx).await?;
        oteryn_wallet::bazaar_funding::credit_sale_in(&mut tx, CAPTURE, SALE, SELLER, 100, 90)
            .await?;
        tx.commit().await?;
        Ok(())
    })
    .await?;
    assert_clean(report);
    Ok(())
}

#[tokio::test]
async fn reconcile_lots_reports_missing_untracked_bazaar_backing()
-> Result<(), Box<dyn std::error::Error>> {
    let reserve = Uuid::from_u128(30);
    let report = reconcile_lots(BUYER, async |pool, url| {
        let mut tx = pool.begin().await?;
        sqlx::raw_sql(OPENING_COINS).execute(&mut *tx).await?;
        sqlx::raw_sql(
            "INSERT INTO wallet_operations (id, kind, account_id, amount) VALUES
                 ('00000000-0000-0000-0000-000000000012', 'top_up', '00000000-0000-0000-0000-000000000001', 40);
             INSERT INTO wallet_entries (id, operation_id, account_id, available_delta, reserved_delta)
                 SELECT uuidv7(), id, account_id, amount, 0 FROM wallet_operations WHERE kind = 'top_up';
             INSERT INTO wallet_purchase_lots (purchase_id, account_id, credit_operation_id, provider, capture_id,
                 method_code, sandbox, purchased_at, matures_at, hold_days, policy_revision, credited, remaining)
                 SELECT id, account_id, id, 'fixture', id::text, 'card', true,
                        now() - interval '720 hours', now(), 30, 'fixture', amount, amount
                 FROM wallet_operations WHERE kind = 'top_up';",
        )
        .execute(&mut *tx)
        .await?;
        for (operation, amount) in [(reserve, 90), (Uuid::from_u128(31), 10)] {
            sqlx::query(
                "INSERT INTO wallet_operations (id, kind, account_id, amount, reference_id)
                         VALUES ($1, 'reserve', $2, $3, $4)",
            )
            .bind(operation)
            .bind(BUYER)
            .bind(amount)
            .bind(HOLD)
            .execute(&mut *tx)
            .await?;
            oteryn_wallet::bazaar_funding::reserve_in(&mut tx, operation, (HOLD, BUYER), amount)
                .await?;
        }
        let release = Uuid::from_u128(32);
        sqlx::query(
            "INSERT INTO wallet_operations (id, kind, account_id, amount, reference_id)
             VALUES ($1, 'release', $2, 10, $3)",
        )
        .bind(release)
        .bind(BUYER)
        .bind(HOLD)
        .execute(&mut *tx)
        .await?;
        oteryn_wallet::bazaar_funding::dispose_in(&mut tx, release, (HOLD, BUYER), 10, true)
            .await?;
        sqlx::query("INSERT INTO bazaar_coin_holds (id, account_id, amount) VALUES ($1, $2, 90)")
            .bind(HOLD)
            .bind(BUYER)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        assert_clean(command(url, BUYER, true)?);
        sqlx::query(
            "ALTER TABLE wallet_lot_allocations DISABLE TRIGGER wallet_lot_allocations_immutable",
        )
        .execute(pool)
        .await?;
        let deleted = sqlx::query(
            "DELETE FROM wallet_lot_allocations WHERE operation_id = $1 AND purchase_id IS NULL",
        )
        .bind(reserve)
        .execute(pool)
        .await?;
        assert_eq!(deleted.rows_affected(), 1);
        assert_clean(command(url, BUYER, false)?);
        Ok(())
    })
    .await?;
    assert!(!report.success, "{}", report.stdout);
    assert_eq!(report.stdout.lines().count(), 2, "{}", report.stdout);
    assert!(
        report.stdout.contains(&format!(
            "bazaar hold allocation mismatch hold={HOLD} held=90 backed=40"
        )),
        "{}",
        report.stdout
    );
    Ok(())
}
