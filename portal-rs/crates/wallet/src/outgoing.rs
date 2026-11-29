use crate::{Error, MaturityBalance, Refusal, ledger, maturity};
use sqlx::{PgConnection, Postgres, Transaction};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const HOLD_HOURS: &str = "OTERYN_WALLET_SENSITIVE_HOLD_HOURS";

pub(crate) async fn check(connection: &mut PgConnection, account: Uuid) -> Result<(), Error> {
    let hours = std::env::var(HOLD_HOURS)
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(24);
    let (frozen, changed_at, now): (bool, Option<OffsetDateTime>, OffsetDateTime) = sqlx::query_as(
        "SELECT COALESCE(g.frozen_at IS NOT NULL AND g.unfrozen_at IS NULL, false),
                (SELECT max(c.changed_at) FROM wallet_credential_changes c
                 WHERE $2 AND c.account_id=$1 AND NOT EXISTS (
                    SELECT FROM wallet_lifted_credential_events lifted
                    WHERE lifted.account_id=c.account_id AND lifted.event_key=c.event_key)),
                clock_timestamp()
         FROM (VALUES ($1::uuid)) a(id) LEFT JOIN wallet_outgoing_guards g ON g.account_id=a.id",
    )
    .bind(account)
    .bind(hours != 0)
    .fetch_one(connection)
    .await?;
    if frozen {
        return Err(Refusal::OutgoingFrozen.into());
    }
    if let Some(changed_at) = changed_at {
        let until = changed_at.saturating_add(Duration::hours(i64::from(hours)));
        if until > now {
            return Err(Refusal::SensitiveHold { until }.into());
        }
    }
    Ok(())
}

/// Explain a recovery refusal using the balance under the same Wallet lock.
pub(crate) async fn recovery_deadline(
    db: &mut PgConnection,
    account: Uuid,
    amount: Option<i64>,
    until: OffsetDateTime,
) -> Result<(MaturityBalance, OffsetDateTime), Error> {
    let as_of = maturity::clock(db).await?;
    let balance = maturity::balance_at(db, account, Some(as_of)).await?;
    let mut deadline = until;
    if let Some(amount) =
        amount.filter(|amount| *amount > balance.transferable && *amount <= balance.available)
    {
        let matures_at: OffsetDateTime = sqlx::query_scalar(
            "SELECT matures_at FROM (
                 SELECT matures_at,sum(remaining) OVER (ORDER BY matures_at) AS running
                 FROM wallet_purchase_lots WHERE account_id=$1 AND matures_at>$2 AND remaining>0
             ) dates WHERE running >= $3 ORDER BY matures_at LIMIT 1",
        )
        .bind(account)
        .bind(as_of)
        .bind(amount - balance.transferable)
        .fetch_one(db)
        .await?;
        deadline = deadline.max(matures_at);
    }
    Ok((balance, deadline))
}

pub(crate) async fn check_browser_transfer(
    db: &mut PgConnection,
    sender: Uuid,
    amount: i64,
    coin_maturity: bool,
) -> Result<(), Error> {
    let check = check(db, sender).await;
    if let Err(Error::Refused(Refusal::SensitiveHold { until })) = &check
        && coin_maturity
    {
        let (balance, eligible_at) = recovery_deadline(db, sender, Some(amount), *until).await?;
        if amount > balance.available {
            return Err(Refusal::InsufficientFunds.into());
        }
        if amount > balance.transferable {
            return Err(Refusal::CoinsPendingMaturity {
                transferable: balance.transferable,
                eligible_at,
            }
            .into());
        }
    }
    check
}

fn validate_reason(reason: &str) -> Result<(), Error> {
    if !(1..=1000).contains(&reason.trim().chars().count()) {
        return Err(Refusal::InvalidReason.into());
    }
    Ok(())
}

async fn lock_target(connection: &mut PgConnection, account: Uuid) -> Result<(), Error> {
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
        .bind(account)
        .fetch_optional(&mut *connection)
        .await?
        .ok_or(Refusal::UnknownAccount)?;
    ledger::lock(connection, account).await
}

/// Freeze outgoing coins in the caller's staff authorization transaction.
pub async fn freeze_outgoing_in(
    tx: &mut Transaction<'_, Postgres>,
    request: Uuid,
    account: Uuid,
    actor: Uuid,
    reason_code: &str,
    note: &str,
) -> Result<(), Error> {
    validate_reason(note)?;
    if !(1..=64).contains(&reason_code.len())
        || !reason_code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(Refusal::InvalidReason.into());
    }
    lock_target(tx, account).await?;
    sqlx::query(
        "WITH prior AS MATERIALIZED (SELECT to_jsonb(g) AS state FROM wallet_outgoing_guards g WHERE account_id=$1),
              changed AS (
                INSERT INTO wallet_outgoing_guards AS g (account_id,frozen_by,frozen_at,freeze_reason_code,freeze_note)
                VALUES ($1,$2,clock_timestamp(),$3,$4)
                ON CONFLICT (account_id) DO UPDATE SET frozen_by=$2,frozen_at=EXCLUDED.frozen_at,
                    freeze_reason_code=$3,freeze_note=$4,unfrozen_by=NULL,unfrozen_at=NULL
                RETURNING to_jsonb(g) AS state
              )
         INSERT INTO audit_log (actor,action,target,before,after,request_id)
         SELECT $2,'wallet.outgoing_frozen',$1::uuid::text,COALESCE((SELECT state FROM prior),'null'),state,$5 FROM changed",
    )
    .bind(account).bind(actor).bind(reason_code).bind(note).bind(request)
    .execute(&mut **tx).await?;
    Ok(())
}

/// Clear an active staff freeze in the caller's staff authorization transaction.
pub async fn unfreeze_outgoing_in(
    tx: &mut Transaction<'_, Postgres>,
    request: Uuid,
    account: Uuid,
    actor: Uuid,
    reason: &str,
) -> Result<(), Error> {
    validate_reason(reason)?;
    lock_target(tx, account).await?;
    sqlx::query(
        "WITH prior AS MATERIALIZED (SELECT to_jsonb(g) AS state FROM wallet_outgoing_guards g WHERE account_id=$1),
              changed AS (
                UPDATE wallet_outgoing_guards g SET unfrozen_by=$2,unfrozen_at=clock_timestamp()
                WHERE account_id=$1 AND frozen_at IS NOT NULL AND unfrozen_at IS NULL
                RETURNING to_jsonb(g) AS state
              )
         INSERT INTO audit_log (actor,action,target,before,after,request_id)
         VALUES ($2,'wallet.outgoing_unfrozen',$1::uuid::text,COALESCE((SELECT state FROM prior),'null'),
                 COALESCE((SELECT state FROM changed),(SELECT state FROM prior),'{}')
                   || jsonb_build_object('reason',$3::text),$4)",
    )
    .bind(account).bind(actor).bind(reason).bind(request)
    .execute(&mut **tx).await?;
    Ok(())
}

/// Lift the recovery hold for recorded events in the caller's staff authorization
/// transaction. A later credential change can start a fresh hold.
pub async fn lift_recovery_hold_in(
    tx: &mut Transaction<'_, Postgres>,
    request: Uuid,
    account: Uuid,
    actor: Uuid,
    reason: &str,
) -> Result<(), Error> {
    validate_reason(reason)?;
    lock_target(tx, account).await?;
    sqlx::query(
        "WITH lifted AS (
            INSERT INTO wallet_lifted_credential_events (account_id,event_key)
            SELECT account_id,event_key FROM wallet_credential_changes WHERE account_id=$1
            ON CONFLICT DO NOTHING RETURNING event_key
         )
         INSERT INTO audit_log (actor,action,target,before,after,request_id)
         VALUES ($2,'wallet.recovery_hold_lifted',$1::uuid::text,'null',
                 jsonb_build_object('reason',$3::text,'credential_events_lifted',(SELECT count(*) FROM lifted)),$4)",
    )
    .bind(account).bind(actor).bind(reason).bind(request)
    .execute(&mut **tx).await?;
    Ok(())
}
