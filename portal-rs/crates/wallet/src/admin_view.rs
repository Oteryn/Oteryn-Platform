use crate::{Error, MaturityBalance, maturity};
use sqlx::{Postgres, Row, Transaction};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const LOTS_PER_PAGE: usize = 100;

#[derive(Debug)]
pub struct Lot {
    pub purchase_id: Uuid,
    pub provider: String,
    pub method_code: String,
    pub matures_at: OffsetDateTime,
    pub remaining: i64,
}

#[derive(Debug)]
pub struct Snapshot {
    pub balance: MaturityBalance,
    pub lots: Vec<Lot>,
    pub next: Option<Uuid>,
    pub outgoing_frozen: bool,
    pub recovery_hold_active: bool,
    pub recovery_hold_until: Option<OffsetDateTime>,
}

/// Read one account's Wallet without opening a Wallet or taking write locks.
/// The caller must authorize access and supply a repeatable-read transaction
/// so the balance, lot page and guards all reflect the same committed state.
pub async fn read_in(
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
    after: Option<Uuid>,
) -> Result<Option<Snapshot>, Error> {
    let db = &mut **tx;
    // Match outgoing::check's policy on this schema. A lifted event is excluded
    // by key even when an unreviewed event has an older timestamp.
    let hours = std::env::var("OTERYN_WALLET_SENSITIVE_HOLD_HOURS")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(24);
    let guards: Option<(OffsetDateTime, bool, Option<OffsetDateTime>)> = sqlx::query_as(
        "SELECT transaction_timestamp(),
                COALESCE(g.frozen_at IS NOT NULL AND g.unfrozen_at IS NULL, false),
                (SELECT max(c.changed_at) FROM wallet_credential_changes c
                 WHERE $2 AND c.account_id=a.id AND NOT EXISTS (
                     SELECT FROM wallet_lifted_credential_events l
                     WHERE l.account_id=c.account_id AND l.event_key=c.event_key))
         FROM accounts a LEFT JOIN wallet_outgoing_guards g ON g.account_id=a.id
         WHERE a.id=$1",
    )
    .bind(account)
    .bind(hours != 0)
    .fetch_optional(&mut *db)
    .await?;
    let Some((as_of, outgoing_frozen, changed_at)) = guards else {
        return Ok(None);
    };
    let recovery_hold_until =
        changed_at.map(|changed| changed.saturating_add(Duration::hours(i64::from(hours))));
    let balance = maturity::balance_at(db, account, Some(as_of)).await?;
    let rows = sqlx::query(
        "SELECT purchase_id,provider,method_code,matures_at,remaining
         FROM wallet_purchase_lots
         WHERE account_id=$1 AND remaining>0
           AND ($2::uuid IS NULL OR (matures_at,purchased_at,purchase_id) >
               (SELECT matures_at,purchased_at,purchase_id FROM wallet_purchase_lots
                WHERE purchase_id=$2 AND account_id=$1))
         ORDER BY matures_at,purchased_at,purchase_id LIMIT $3",
    )
    .bind(account)
    .bind(after)
    .bind((LOTS_PER_PAGE + 1) as i64)
    .fetch_all(db)
    .await?;
    let mut lots = rows
        .into_iter()
        .map(|row| {
            Ok(Lot {
                purchase_id: row.try_get("purchase_id")?,
                provider: row.try_get("provider")?,
                method_code: row.try_get("method_code")?,
                matures_at: row.try_get("matures_at")?,
                remaining: row.try_get("remaining")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    let next = if lots.len() > LOTS_PER_PAGE {
        lots.truncate(LOTS_PER_PAGE);
        lots.last().map(|lot| lot.purchase_id)
    } else {
        None
    };
    Ok(Some(Snapshot {
        balance,
        lots,
        next,
        outgoing_frozen,
        recovery_hold_active: recovery_hold_until.is_some_and(|until| until > as_of),
        recovery_hold_until,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{AssertSqlSafe, PgPool, postgres::PgPoolOptions};

    #[tokio::test]
    async fn postgres_staff_snapshot_reads_lots_balances_and_guards()
    -> Result<(), Box<dyn std::error::Error>> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let root = PgPool::connect(&url).await?;
        let schema = format!("wallet_admin_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await?;
        let pool = PgPoolOptions::new()
            .after_connect({
                let search_path = format!("SET search_path TO {schema}");
                move |connection, _| {
                    let search_path = search_path.clone();
                    Box::pin(async move {
                        sqlx::query(AssertSqlSafe(search_path))
                            .execute(connection)
                            .await?;
                        Ok(())
                    })
                }
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;

        let account = Uuid::now_v7();
        let actor = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale)
             VALUES ($1,'player@example.test','fixture','active','en'),
                    ($2,'staff@example.test','fixture','active','en')",
        )
        .bind(account)
        .bind(actor)
        .execute(&pool)
        .await?;

        let mut view = pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *view)
            .await?;
        assert!(read_in(&mut view, Uuid::now_v7(), None).await?.is_none());
        let empty = read_in(&mut view, account, None)
            .await?
            .ok_or("empty wallet")?;
        assert_eq!(empty.balance.available, 0);
        assert!(empty.lots.is_empty());
        assert!(!empty.outgoing_frozen);
        assert!(!empty.recovery_hold_active);

        let mut write = pool.begin().await?;
        sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES ($1)")
            .bind(account)
            .execute(&mut *write)
            .await?;
        let matured = Uuid::now_v7();
        let pending = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount)
             VALUES ($2,'top_up',$1,50), ($3,'top_up',$1,30), ($4,'reserve',$1,10)",
        )
        .bind(account)
        .bind(matured)
        .bind(pending)
        .bind(Uuid::now_v7())
        .execute(&mut *write)
        .await?;
        sqlx::query(
            "INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
             SELECT uuidv7(),id,account_id,CASE WHEN kind='reserve' THEN -amount ELSE amount END,
                    CASE WHEN kind='reserve' THEN amount ELSE 0 END
             FROM wallet_operations WHERE account_id=$1",
        )
        .bind(account)
        .execute(&mut *write)
        .await?;
        sqlx::query(
            "INSERT INTO wallet_purchase_lots (
                 purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,
                 sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
             VALUES ($2,$1,$2,'provider-a','capture-a','card',false,
                     now()-interval '744 hours',now()-interval '24 hours',30,'fixture',50,40),
                    ($3,$1,$3,'provider-b','capture-b','blik',false,
                     now()-interval '24 hours',now()+interval '696 hours',30,'fixture',30,30)",
        )
        .bind(account)
        .bind(matured)
        .bind(pending)
        .execute(&mut *write)
        .await?;
        let changed_at: OffsetDateTime = sqlx::query_scalar(
            "INSERT INTO account_recovery_key_events(account_id,kind) VALUES ($1,'used')
             RETURNING created_at",
        )
        .bind(account)
        .fetch_one(&mut *write)
        .await?;
        crate::freeze_outgoing_in(
            &mut write,
            Uuid::now_v7(),
            account,
            actor,
            "review",
            "Staff review",
        )
        .await?;
        write.commit().await?;

        let same_view = read_in(&mut view, account, None).await?.ok_or("wallet")?;
        assert_eq!(same_view.balance.available, 0);
        assert!(same_view.lots.is_empty());
        assert!(!same_view.outgoing_frozen);
        assert!(!same_view.recovery_hold_active);
        view.commit().await?;

        let mut view = pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *view)
            .await?;
        let snapshot = read_in(&mut view, account, None).await?.ok_or("wallet")?;
        assert_eq!(snapshot.balance.transferable, 40);
        assert_eq!(snapshot.balance.pending, 30);
        assert_eq!(snapshot.balance.reserved, 10);
        assert!(snapshot.outgoing_frozen);
        assert!(snapshot.recovery_hold_active);
        assert_eq!(
            snapshot.recovery_hold_until,
            Some(changed_at + Duration::hours(24))
        );
        assert_eq!(
            snapshot
                .lots
                .iter()
                .map(|lot| (
                    lot.purchase_id,
                    lot.provider.as_str(),
                    lot.method_code.as_str(),
                    lot.remaining,
                ))
                .collect::<Vec<_>>(),
            [
                (matured, "provider-a", "card", 40),
                (pending, "provider-b", "blik", 30)
            ]
        );
        let after = read_in(&mut view, account, Some(matured))
            .await?
            .ok_or("wallet")?;
        assert_eq!(after.lots.len(), 1);
        assert_eq!(after.lots[0].purchase_id, pending);
        assert_eq!(after.balance, snapshot.balance);
        view.commit().await?;

        pool.close().await;
        sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        Ok(())
    }
}
