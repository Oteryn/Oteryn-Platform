use crate::{Error, MaturityBalance, Refusal, ledger, maturity};
use sqlx::{PgConnection, Postgres, Transaction};
use time::OffsetDateTime;
use uuid::Uuid;

pub(crate) async fn check(connection: &mut PgConnection, account: Uuid) -> Result<(), Error> {
    check_with_recovery_hold(connection, account, true).await
}

/// Retained own-use reservations during rollback still respect staff freezes.
pub(crate) async fn check_rollback_own_use(
    connection: &mut PgConnection,
    account: Uuid,
) -> Result<(), Error> {
    check_with_recovery_hold(connection, account, false).await
}

async fn check_with_recovery_hold(
    connection: &mut PgConnection,
    account: Uuid,
    enforce_recovery_hold: bool,
) -> Result<(), Error> {
    let (frozen, until, now): (bool, Option<OffsetDateTime>, OffsetDateTime) = sqlx::query_as(
        "SELECT COALESCE(g.frozen_at IS NOT NULL AND g.unfrozen_at IS NULL, false),
                wallet_recovery_hold_deadline($1), clock_timestamp()
         FROM (VALUES ($1::uuid)) a(id) LEFT JOIN wallet_outgoing_guards g ON g.account_id=a.id",
    )
    .bind(account)
    .fetch_one(&mut *connection)
    .await?;
    if frozen {
        return Err(Refusal::OutgoingFrozen.into());
    }
    if enforce_recovery_hold && let Some(until) = until.filter(|until| *until > now) {
        return Err(Refusal::SensitiveHold { until }.into());
    }
    check_provider_loss(connection, account).await
}

/// Keep spend authorization fenced while verified principal loss cannot be
/// assigned, including disputes that need separate debit proof. Bazaar waits
/// already fence the source lot and must leave the existing handoff completable.
pub(crate) async fn check_provider_loss(db: &mut PgConnection, account: Uuid) -> Result<(), Error> {
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT FROM coin_purchase_orders o
            JOIN stripe_capture_evidence c ON c.order_id=o.id
            JOIN stripe_verified_events e ON e.environment=c.environment AND e.merchant=c.merchant
            WHERE o.payer_account_id=$1 AND o.state='paid'
              AND NOT EXISTS (SELECT FROM bazaar_reversal_waits w WHERE w.order_id=o.id)
              AND e.outcome IN ('pending','review','rejected','illegal_transition')
              AND e.effect->>'payment_intent'=c.payment_intent
              AND e.effect->'amount'->>'currency'=c.currency
              AND (e.effect->'amount'->>'minor_units')::bigint > 0
              AND ((e.effect->'action'->'Refund'->>'capture'=c.capture_id
                    AND (e.effect->'amount'->>'minor_units')::bigint <= c.minor_units
                    AND (e.effect->'action'->'Refund'->>'charge_amount')::bigint=c.minor_units)
                OR (e.effect->'action'->'Dispute'->>'capture'=c.capture_id
                    AND e.effect->'action'->'Dispute'->>'status'='lost'))
        )",
    )
    .bind(account)
    .fetch_one(db)
    .await?;
    if pending {
        return Err(Refusal::PurchaseEvidenceRequired.into());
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
    if amount.is_some_and(|amount| amount > balance.available) {
        return Err(Refusal::InsufficientFunds.into());
    }
    let mut deadline = until;
    if let Some(amount) = amount.filter(|amount| *amount > balance.transferable) {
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

/// List the events covered by a staff review snapshot.
pub async fn recovery_events_in(
    db: &mut PgConnection,
    account: Uuid,
) -> Result<Vec<String>, Error> {
    Ok(sqlx::query_scalar(
        "SELECT event_key FROM wallet_credential_changes c
         WHERE c.account_id=$1 AND c.hold_until>clock_timestamp() AND NOT EXISTS (
             SELECT FROM wallet_lifted_credential_events lifted
             WHERE lifted.account_id=$1 AND lifted.event_key=c.event_key
         ) ORDER BY event_key",
    )
    .bind(account)
    .fetch_all(db)
    .await?)
}

/// Lift only the credential events present in the review snapshot.
pub async fn lift_recovery_hold_in(
    tx: &mut Transaction<'_, Postgres>,
    request: Uuid,
    account: Uuid,
    actor: Uuid,
    reason: &str,
    reviewed: &[String],
) -> Result<(), Error> {
    validate_reason(reason)?;
    lock_target(tx, account).await?;
    sqlx::query(
        "WITH new_request AS (
            SELECT NOT EXISTS (
                SELECT FROM audit_log WHERE action='wallet.recovery_hold_lifted'
                  AND target=$1::uuid::text AND request_id=$4
            ) AS fresh
         ), lifted AS (
            INSERT INTO wallet_lifted_credential_events (account_id,event_key)
            SELECT account_id,event_key FROM wallet_credential_changes
            WHERE account_id=$1 AND event_key=ANY($5) AND hold_until>clock_timestamp()
              AND (SELECT fresh FROM new_request)
            ON CONFLICT DO NOTHING RETURNING event_key
         )
         INSERT INTO audit_log (actor,action,target,before,after,request_id)
         SELECT $2,'wallet.recovery_hold_lifted',$1::uuid::text,'null',
                 jsonb_build_object('reason',$3::text,'credential_events_lifted',(SELECT count(*) FROM lifted),
                    'reviewed_event_keys',$5::text[],
                    'lifted_event_keys',ARRAY(SELECT event_key FROM lifted ORDER BY event_key)),$4
         FROM new_request WHERE fresh",
    )
    .bind(account).bind(actor).bind(reason).bind(request).bind(reviewed)
    .execute(&mut **tx).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_review_requires_a_nonblank_reason_within_the_character_limit() {
        assert!(validate_reason(&"ą".repeat(1000)).is_ok());
        for reason in [" \t\n", &"ą".repeat(1001)] {
            assert!(matches!(
                validate_reason(reason),
                Err(Error::Refused(Refusal::InvalidReason))
            ));
        }
    }
}
