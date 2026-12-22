//! Read-only operator reconciliation of Wallet maturity lots and holds.

use sqlx::{PgPool, Row};
use std::{io::Write, process::ExitCode};
use uuid::Uuid;

pub const USAGE: &str = "Usage: oteryn-portal admin-cli wallet reconcile-lots [--account <id>]";

pub async fn run(args: &[String]) -> ExitCode {
    let account = match args {
        [] => Ok(None),
        [help] if help == "--help" => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        [flag, id] if flag == "--account" => Uuid::parse_str(id).map(Some).map_err(|_| ()),
        _ => Err(()),
    };
    let Ok(account) = account else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let Ok(config) = oteryn_core::Config::from_env() else {
        eprintln!("Portal configuration unavailable");
        return ExitCode::FAILURE;
    };
    let Ok(pool) = oteryn_db::lazy_pool(config.database_url()) else {
        eprintln!("Portal database unavailable");
        return ExitCode::FAILURE;
    };
    let result = reconcile(&pool, account, oteryn_wallet::coin_maturity_enabled()).await;
    pool.close().await;
    match result {
        Ok(report) => match report.print(&mut std::io::stdout().lock()) {
            Ok(code) => code,
            Err(error) => {
                eprintln!("Could not print wallet reconciliation: {error}");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("Wallet reconciliation failed: {error}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Default)]
struct Report {
    accounts: usize,
    violations: Vec<String>,
}

impl Report {
    fn print(&self, output: &mut impl Write) -> std::io::Result<ExitCode> {
        writeln!(
            output,
            "Wallet lot reconciliation: {} account(s) checked, {} violation(s)",
            self.accounts,
            self.violations.len()
        )?;
        for violation in &self.violations {
            writeln!(output, "{violation}")?;
        }
        Ok(if self.violations.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }
}

async fn reconcile(
    pool: &PgPool,
    account: Option<Uuid>,
    maturity: bool,
) -> Result<Report, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY;
         SET LOCAL statement_timeout = '3s'",
    )
    .execute(&mut *tx)
    .await?;
    let mut report = Report::default();
    let mut after: Option<Uuid> = None;
    loop {
        let rows = sqlx::query(CHECK_PAGE)
            .bind(account)
            .bind(after)
            .bind(maturity)
            .fetch_all(&mut *tx)
            .await?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let id = row.try_get("account_id")?;
            if Some(id) != after {
                report.accounts += 1;
                after = Some(id);
            }
            if let Some(violation) = row.try_get::<Option<String>, _>("violation")? {
                report.violations.push(format!("account={id} {violation}"));
            }
        }
    }
    tx.commit().await?;
    if let Some(account) = account
        && report.accounts == 0
    {
        report
            .violations
            .push(format!("account={account} wallet account missing"));
    }
    Ok(report)
}

// Remaining purchase lots cover the tracked portion of available funds. Earned,
// gifted and pre-activation coins are the untracked eligible remainder. Keep
// aggregate arithmetic numeric so corrupt totals still produce diagnostics.
const CHECK_PAGE: &str = "
WITH accounts AS MATERIALIZED (
    SELECT account_id FROM wallet_accounts
    WHERE account_id >= greatest(
        coalesce($1::uuid, '00000000-0000-0000-0000-000000000000'),
        coalesce($2::uuid, '00000000-0000-0000-0000-000000000000')
    )
      AND ($1::uuid IS NULL OR account_id = $1)
      AND ($2::uuid IS NULL OR account_id > $2)
    ORDER BY account_id LIMIT 128
), lots AS MATERIALIZED (
    SELECT l.account_id, l.purchase_id, l.credit_operation_id, l.matures_at,
           l.credited::numeric + l.restored_withheld AS credited, l.remaining
    FROM accounts a JOIN wallet_purchase_lots l USING (account_id)
), reservations AS MATERIALIZED (
    SELECT r.account_id, r.id, r.amount,
           r.status, CASE WHEN r.status = 'active' THEN r.amount::numeric - r.consumed ELSE 0 END AS held,
           backing.allocated, backing.live
    FROM accounts a JOIN wallet_reservations r USING (account_id)
    CROSS JOIN LATERAL (
        SELECT coalesce(sum(s.coins), 0) AS allocated,
               coalesce(sum(s.coins - d.used), 0) AS live
        FROM wallet_lot_allocations s
        CROSS JOIN LATERAL (
            SELECT coalesce(sum(coins), 0) AS used FROM wallet_lot_allocations
            WHERE source_operation_id = s.operation_id AND source_position = s.position
        ) d
        LEFT JOIN wallet_purchase_lots l USING (purchase_id)
        WHERE s.operation_id = r.id AND s.source_operation_id IS NULL
          AND (s.purchase_id IS NULL OR l.account_id = r.account_id)
    ) backing
), bazaar_backing AS (
    -- A source row establishes tracked issuance even if all its allocations are missing.
    SELECT h.account_id, h.id, h.amount,
           coalesce(sum(s.coins - d.used) FILTER (
               WHERE s.purchase_id IS NULL OR l.account_id = h.account_id
           ), 0) AS live
    FROM accounts a JOIN wallet_bazaar_reserve_sources b USING (account_id)
    JOIN bazaar_coin_holds h ON (h.id, h.account_id) = (b.reservation, b.account_id)
    LEFT JOIN wallet_lot_allocations s ON s.operation_id = b.operation_id
        AND s.source_operation_id IS NULL
    LEFT JOIN wallet_purchase_lots l USING (purchase_id)
    CROSS JOIN LATERAL (
        SELECT coalesce(sum(coins), 0) AS used FROM wallet_lot_allocations
        WHERE source_operation_id = s.operation_id AND source_position = s.position
    ) d
    WHERE $3
    GROUP BY h.account_id, h.id, h.amount
), balances AS (
    SELECT a.account_id, ledger.available, ledger.reserved, inventory.tracked,
           inventory.pending, inventory.matured,
           coalesce((SELECT sum(r.held) FROM reservations r WHERE r.account_id = a.account_id), 0)
             + coalesce((SELECT sum(h.amount) FROM bazaar_coin_holds h
                         WHERE h.account_id = a.account_id), 0) AS held
    FROM accounts a
    CROSS JOIN LATERAL (
        SELECT coalesce(sum(available_delta), 0) AS available,
               coalesce(sum(reserved_delta), 0) AS reserved
        FROM wallet_entries WHERE account_id = a.account_id
    ) ledger
    CROSS JOIN LATERAL (
        SELECT coalesce(sum(remaining), 0) AS tracked,
               coalesce(sum(remaining) FILTER (WHERE matures_at > transaction_timestamp()), 0) AS pending,
               coalesce(sum(remaining) FILTER (WHERE matures_at <= transaction_timestamp()), 0) AS matured
        FROM lots WHERE account_id = a.account_id
    ) inventory
), violations AS (
    SELECT account_id, format('balance mismatch available=%s reserved=%s tracked=%s pending=%s transferable=%s held=%s',
                              available, reserved, tracked, pending, matured + available - tracked, held) AS violation
    FROM balances
    WHERE available < 0 OR tracked < 0 OR tracked > available OR pending < 0 OR matured < 0
       OR reserved < 0 OR available + reserved > 9223372036854775807 OR reserved <> held
       OR matured + (available - tracked) + pending + held <> available + reserved

    UNION ALL
    SELECT account_id, format('negative lot purchase=%s remaining=%s', purchase_id, remaining)
    FROM lots WHERE remaining < 0

    UNION ALL
    SELECT l.account_id, format('%s lot purchase=%s remaining=%s minimum=%s maximum=%s',
                                CASE WHEN l.remaining > bounds.maximum THEN 'over-allocated'
                                     ELSE 'short' END,
                                l.purchase_id, l.remaining, bounds.minimum, bounds.maximum)
    FROM lots l
    LEFT JOIN wallet_bazaar_sale_allocations sale ON $3 AND sale.seller_lot_id = l.purchase_id
    CROSS JOIN LATERAL (
        SELECT l.credited - CASE WHEN sale.seller_lot_id IS NULL THEN debt.paid
            -- Capture proceeds repay debt in position order, including untracked slices.
            ELSE least(sale.net, greatest(0, debt.paid - (
                SELECT coalesce(sum(previous.net), 0) FROM wallet_bazaar_sale_allocations previous
                WHERE previous.sale_id = sale.sale_id AND previous.position < sale.position
            ))) END AS credited
        FROM (
            SELECT coalesce(sum(d.amount), 0) AS paid FROM wallet_operations d
            WHERE d.kind = 'debt_settlement' AND d.account_id = l.account_id
              AND d.reference_id = coalesce(sale.capture_operation_id, l.credit_operation_id)
        ) debt
    ) credit
    CROSS JOIN LATERAL (
        -- Refunds and releases may restore less than they consume from an allocation.
        -- Their recorded quantities bound the restoration, including when paying debt.
        SELECT coalesce(sum(s.coins) FILTER (WHERE s.source_operation_id IS NULL), 0) AS debited,
               coalesce(sum(s.coins) FILTER (WHERE s.source_operation_id IS NOT NULL AND
                   (o.kind IN ('release', 'transfer_reversal', 'store_reversal') OR
                    (o.kind = 'adjustment' AND o.reason IN ('allocation-refund', 'bazaar-listing-deposit-refund',
                                                          'stripe-dispute-reinstatement')))),
                   0) AS returnable
        FROM wallet_lot_allocations s
        JOIN wallet_operations o ON o.id = s.operation_id
        WHERE s.purchase_id = l.purchase_id
    ) history
    CROSS JOIN LATERAL (
        SELECT greatest(0, credit.credited - history.debited) AS minimum,
               least(credit.credited, credit.credited - history.debited + history.returnable) AS maximum
    ) bounds
    WHERE l.remaining >= 0 AND l.remaining NOT BETWEEN bounds.minimum AND bounds.maximum

    UNION ALL
    SELECT s.account_id, format('over-allocated source operation=%s position=%s allocated=%s disposed=%s',
                                s.operation_id, s.position, s.coins, d.used)
    FROM (
        SELECT l.account_id, s.operation_id, s.position, s.coins
        FROM lots l JOIN wallet_lot_allocations s USING (purchase_id)
        UNION ALL
        SELECT r.account_id, s.operation_id, s.position, s.coins
        FROM reservations r JOIN wallet_lot_allocations s ON s.operation_id = r.id
        WHERE s.purchase_id IS NULL
    ) s
    CROSS JOIN LATERAL (
        SELECT coalesce(sum(coins), 0) AS used FROM wallet_lot_allocations
        WHERE source_operation_id = s.operation_id AND source_position = s.position
    ) d
    WHERE d.used > s.coins

    UNION ALL
    SELECT account_id, format('reservation allocation mismatch reservation=%s original=%s allocated=%s held=%s backed=%s',
                              id, amount, allocated, held, live)
    FROM reservations
    WHERE (allocated <> amount OR live <> held)
      AND ((NOT $3 AND (status = 'active' OR allocated <> 0)) OR ($3 AND EXISTS (
          SELECT 1 FROM wallet_lot_allocations s WHERE s.operation_id = reservations.id
      )) OR EXISTS (
          SELECT 1 FROM wallet_maturity_receipts m WHERE m.operation_id = reservations.id
            AND m.account_id = reservations.account_id
      ))

    UNION ALL
    SELECT account_id, format('bazaar hold allocation mismatch hold=%s held=%s backed=%s',
                              id, amount, live)
    FROM bazaar_backing WHERE amount <> live
)
SELECT a.account_id, v.violation FROM accounts a LEFT JOIN violations v USING (account_id)
ORDER BY a.account_id, v.violation";

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{AssertSqlSafe, postgres::PgConnectOptions};

    const ACCOUNT: Uuid = Uuid::from_u128(1);
    const SEED: &str = "
        INSERT INTO wallet_accounts (account_id) VALUES ('00000000-0000-0000-0000-000000000001');
        INSERT INTO wallet_operations (id, kind, account_id, amount, reference_id) VALUES
            ('00000000-0000-0000-0000-000000000011', 'top_up', '00000000-0000-0000-0000-000000000001', 100, NULL),
            ('00000000-0000-0000-0000-000000000012', 'adjustment', '00000000-0000-0000-0000-000000000001', 20, NULL),
            ('00000000-0000-0000-0000-000000000013', 'reserve', '00000000-0000-0000-0000-000000000001', 30, NULL),
            ('00000000-0000-0000-0000-000000000014', 'settlement', '00000000-0000-0000-0000-000000000001', 10,
             '00000000-0000-0000-0000-000000000013');
        INSERT INTO wallet_entries (id, operation_id, account_id, available_delta, reserved_delta) VALUES
            ('00000000-0000-0000-0000-000000000021', '00000000-0000-0000-0000-000000000011',
             '00000000-0000-0000-0000-000000000001', 100, 0),
            ('00000000-0000-0000-0000-000000000022', '00000000-0000-0000-0000-000000000012',
             '00000000-0000-0000-0000-000000000001', 20, 0),
            ('00000000-0000-0000-0000-000000000023', '00000000-0000-0000-0000-000000000013',
             '00000000-0000-0000-0000-000000000001', -30, 30),
            ('00000000-0000-0000-0000-000000000024', '00000000-0000-0000-0000-000000000014',
             '00000000-0000-0000-0000-000000000001', 0, -10);
        INSERT INTO wallet_purchase_lots (
            purchase_id, account_id, credit_operation_id, provider, capture_id, method_code,
            sandbox, purchased_at, matures_at, hold_days, policy_revision, credited, remaining
        ) VALUES (
            '00000000-0000-0000-0000-000000000031', '00000000-0000-0000-0000-000000000001',
            '00000000-0000-0000-0000-000000000011', 'fixture', 'capture', 'card', true,
            now(), now() + interval '720 hours', 30, 'fixture', 100, 70
        );
        INSERT INTO wallet_reservations (id, account_id, amount, consumed) VALUES
            ('00000000-0000-0000-0000-000000000013', '00000000-0000-0000-0000-000000000001', 30, 10);
        INSERT INTO wallet_maturity_receipts (operation_id, account_id, as_of, available, pending, reserved) VALUES
            ('00000000-0000-0000-0000-000000000013', '00000000-0000-0000-0000-000000000001', now(), 90, 70, 30);
        INSERT INTO wallet_lot_allocations (operation_id, position, purchase_id, coins, was_pending) VALUES
            ('00000000-0000-0000-0000-000000000013', 1, '00000000-0000-0000-0000-000000000031', 30, true);
        INSERT INTO wallet_lot_allocations (
            operation_id, position, purchase_id, coins, was_pending, source_operation_id, source_position
        ) VALUES (
            '00000000-0000-0000-0000-000000000014', 1, '00000000-0000-0000-0000-000000000031', 10, true,
            '00000000-0000-0000-0000-000000000013', 1
        );";

    async fn run_case(
        corruption: &'static str,
        account: Option<Uuid>,
    ) -> Result<(ExitCode, String), Box<dyn std::error::Error>> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let root = PgPool::connect(&url).await?;
        let schema = format!("wallet_reconcile_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await?;
        let result = async {
            let options = url
                .parse::<PgConnectOptions>()?
                .options([("search_path", &schema)]);
            let pool = PgPool::connect_with(options).await?;
            let result = async {
                oteryn_db::migrate(&pool).await?;
                sqlx::raw_sql(SEED).execute(&pool).await?;
                if !corruption.is_empty() {
                    sqlx::raw_sql(corruption).execute(&pool).await?;
                }
                let report = reconcile(&pool, account, true).await?;
                let mut output = Vec::new();
                let code = report.print(&mut output)?;
                Ok((code, String::from_utf8(output)?))
            }
            .await;
            pool.close().await;
            result
        }
        .await;
        oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
        result
    }

    #[tokio::test]
    async fn clean_ledger_passes() -> Result<(), Box<dyn std::error::Error>> {
        let (code, output) = run_case("", None).await?;
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(
            output,
            "Wallet lot reconciliation: 2 account(s) checked, 0 violation(s)\n"
        );
        Ok(())
    }

    #[tokio::test]
    async fn restored_withheld_increases_lot_capacity() -> Result<(), Box<dyn std::error::Error>> {
        let (code, output) = run_case(
            "UPDATE wallet_purchase_lots SET restored_withheld = 1, remaining = 71;",
            Some(ACCOUNT),
        )
        .await?;
        assert_eq!(code, ExitCode::SUCCESS, "{output}");
        Ok(())
    }

    #[tokio::test]
    async fn stripe_reinstated_allocations_count_toward_lot_bounds()
    -> Result<(), Box<dyn std::error::Error>> {
        let (code, output) = run_case(
            "INSERT INTO wallet_operations (id,kind,account_id,amount,reason) VALUES
                 ('00000000-0000-0000-0000-000000000015','adjustment',
                  '00000000-0000-0000-0000-000000000001',10,'stripe-dispute-reinstatement'),
                 ('00000000-0000-0000-0000-000000000016','adjustment',
                  '00000000-0000-0000-0000-000000000001',-10,'coin-purchase-reversal');
             INSERT INTO wallet_entries (id,operation_id,account_id,available_delta,reserved_delta) VALUES
                 ('00000000-0000-0000-0000-000000000025','00000000-0000-0000-0000-000000000015',
                  '00000000-0000-0000-0000-000000000001',10,0),
                 ('00000000-0000-0000-0000-000000000026','00000000-0000-0000-0000-000000000016',
                  '00000000-0000-0000-0000-000000000001',-10,0);
             INSERT INTO wallet_lot_allocations (operation_id,position,purchase_id,coins,was_pending) VALUES
                 ('00000000-0000-0000-0000-000000000016',1,
                  '00000000-0000-0000-0000-000000000031',10,true);
             INSERT INTO wallet_lot_allocations
                 (operation_id,position,purchase_id,coins,was_pending,source_operation_id,source_position) VALUES
                 ('00000000-0000-0000-0000-000000000015',1,'00000000-0000-0000-0000-000000000031',10,true,
                  '00000000-0000-0000-0000-000000000016',1);",
            Some(ACCOUNT),
        )
        .await?;
        assert_eq!(code, ExitCode::SUCCESS, "{output}");
        Ok(())
    }

    #[tokio::test]
    async fn store_reversal_allocations_count_toward_lot_bounds()
    -> Result<(), Box<dyn std::error::Error>> {
        let (code, output) = run_case(
            "INSERT INTO wallet_operations (id,kind,account_id,amount,reference_id) VALUES
                 ('00000000-0000-0000-0000-000000000015','store_purchase',
                  '00000000-0000-0000-0000-000000000001',-10,NULL),
                 ('00000000-0000-0000-0000-000000000016','store_reversal',
                  '00000000-0000-0000-0000-000000000001',10,'00000000-0000-0000-0000-000000000015');
             INSERT INTO wallet_entries (id,operation_id,account_id,available_delta,reserved_delta) VALUES
                 ('00000000-0000-0000-0000-000000000025','00000000-0000-0000-0000-000000000015',
                  '00000000-0000-0000-0000-000000000001',-10,0),
                 ('00000000-0000-0000-0000-000000000026','00000000-0000-0000-0000-000000000016',
                  '00000000-0000-0000-0000-000000000001',10,0);
             INSERT INTO wallet_lot_allocations (operation_id,position,purchase_id,coins,was_pending) VALUES
                 ('00000000-0000-0000-0000-000000000015',1,
                  '00000000-0000-0000-0000-000000000031',10,true);
             INSERT INTO wallet_lot_allocations
                 (operation_id,position,purchase_id,coins,was_pending,source_operation_id,source_position) VALUES
                 ('00000000-0000-0000-0000-000000000016',1,'00000000-0000-0000-0000-000000000031',10,true,
                  '00000000-0000-0000-0000-000000000015',1);",
            Some(ACCOUNT),
        )
        .await?;
        assert_eq!(code, ExitCode::SUCCESS, "{output}");
        Ok(())
    }

    #[tokio::test]
    async fn over_allocated_lot_fails() -> Result<(), Box<dyn std::error::Error>> {
        let (code, output) = run_case(
            "UPDATE wallet_purchase_lots SET remaining = 71;",
            Some(ACCOUNT),
        )
        .await?;
        assert_eq!(code, ExitCode::FAILURE);
        assert_eq!(output.lines().count(), 2);
        assert!(
            output.contains("over-allocated lot purchase=00000000-0000-0000-0000-000000000031")
        );
        assert!(output.contains("remaining=71 minimum=70 maximum=70"));
        Ok(())
    }

    #[tokio::test]
    async fn remaining_lots_exceeding_available_fail() -> Result<(), Box<dyn std::error::Error>> {
        let (code, output) = run_case(
            "UPDATE wallet_purchase_lots SET remaining = 91;",
            Some(ACCOUNT),
        )
        .await?;
        assert_eq!(code, ExitCode::FAILURE);
        assert!(output.contains(
            "balance mismatch available=90 reserved=20 tracked=91 pending=91 transferable=-1 held=20"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn negative_lot_fails() -> Result<(), Box<dyn std::error::Error>> {
        let (code, output) = run_case(
            "ALTER TABLE wallet_purchase_lots DROP CONSTRAINT wallet_purchase_lots_remaining_with_restoration_check;
             UPDATE wallet_purchase_lots SET remaining = -1;",
            Some(ACCOUNT),
        )
        .await?;
        assert_eq!(code, ExitCode::FAILURE);
        assert!(
            output.contains(
                "negative lot purchase=00000000-0000-0000-0000-000000000031 remaining=-1"
            )
        );
        Ok(())
    }

    #[tokio::test]
    async fn orphan_reservation_fails() -> Result<(), Box<dyn std::error::Error>> {
        let (code, output) = run_case(
            "ALTER TABLE wallet_lot_allocations DISABLE TRIGGER wallet_lot_allocations_immutable;
             DELETE FROM wallet_lot_allocations;",
            Some(ACCOUNT),
        )
        .await?;
        assert_eq!(code, ExitCode::FAILURE);
        assert_eq!(output.lines().count(), 3);
        assert!(output.contains(
            "reservation allocation mismatch reservation=00000000-0000-0000-0000-000000000013"
        ));
        assert!(output.contains("original=30 allocated=0 held=20 backed=0"));
        Ok(())
    }
}
