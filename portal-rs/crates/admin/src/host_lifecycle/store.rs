//! Command, receipt and sequence state. A command is `requested` until the relay
//! first asks for it; only then is it given the next sequence and signed, so a
//! command nobody collects consumes nothing. A signed command stays `pending`,
//! and keeps its sequence, until its receipt arrives, staff withdraw it, or a late
//! receipt consumes its number. One
//! command per host is open at a time, and every writer holds the host row.
//! Writers that also need accounts and the role fence take those first.
use super::{
    Error,
    config::Settings,
    wire::{self, Action, Approval, Controls, Envelope, HostError, HostHash, ReceiptStatus},
};
use crate::{
    audit::{self, AuditContext, Entry},
    control::controls::http::enforcement_step_up,
    rbac::{self, CheckContext, MutationCheck, Permission},
};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

mod transitions;
pub use transitions::{Execution, Preview, approve, execute};

/// A request the relay has not collected within this time is dropped.
const REQUEST_SECONDS: i64 = 120;
/// A receipt older than this no longer describes the host.
pub const STATE_FRESH_SECONDS: i64 = 300;
/// Tolerated host clock lead.
const CLOCK_SKEW_SECONDS: i64 = 30;
/// `not_before` is set back by this much for a host clock that runs behind.
const BACKDATE_SECONDS: i64 = 5;
/// The host's command timeout: an admitted command may report this long after
/// its admission lifetime, so it cannot be withdrawn earlier.
const EXECUTION_SECONDS: i64 = 330;

async fn now(connection: &mut PgConnection) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
        .fetch_one(connection)
        .await
}

async fn record(
    tx: &mut Transaction<'_, Postgres>,
    actor: Option<Uuid>,
    action: &str,
    command_id: &str,
    after: Value,
) -> Result<(), Error> {
    audit::append(
        tx,
        Entry {
            context: AuditContext {
                actor,
                request_id: Uuid::now_v7(),
            },
            action,
            target: command_id,
            before: Value::Null,
            after,
        },
    )
    .await?;
    Ok(())
}

/// Lock the host row and return its highest consumed sequence.
async fn lock_host(tx: &mut Transaction<'_, Postgres>, host_id: &str) -> Result<i64, sqlx::Error> {
    sqlx::query(
        "INSERT INTO admin_host_lifecycle_hosts(host_id) VALUES($1) ON CONFLICT DO NOTHING",
    )
    .bind(host_id)
    .execute(&mut **tx)
    .await?;
    sqlx::query_scalar(
        "SELECT consumed_seq FROM admin_host_lifecycle_hosts WHERE host_id=$1 FOR UPDATE",
    )
    .bind(host_id)
    .fetch_one(&mut **tx)
    .await
}

/// Close requests the relay never collected. A signed command never lapses here:
/// its receipt may still be on the way.
async fn expire(tx: &mut Transaction<'_, Postgres>, host_id: &str, at: i64) -> Result<(), Error> {
    let expired: Vec<String> = sqlx::query_scalar(
        "UPDATE admin_host_lifecycle_commands SET state='expired'
          WHERE host_id=$1 AND state='requested' AND requested_at+$3<=$2
         RETURNING command_id",
    )
    .bind(host_id)
    .bind(at)
    .bind(REQUEST_SECONDS)
    .fetch_all(&mut **tx)
    .await?;
    for command_id in expired {
        record(
            tx,
            None,
            "admin.host.command.expired",
            &command_id,
            json!({ "host_id": host_id }),
        )
        .await?;
    }
    Ok(())
}

/// A signed `start`, `stop` or `restart` was withdrawn without a receipt and no
/// later command has reported. Whether it took effect is unknown, so another one is
/// refused. A dry run has no effect to lose.
async fn unresolved(connection: &mut PgConnection, host_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM admin_host_lifecycle_commands c
          WHERE c.host_id=$1 AND c.verb<>'status' AND NOT c.dry_run
            AND c.state='withdrawn' AND c.seq IS NOT NULL
            AND NOT EXISTS(SELECT 1 FROM admin_host_lifecycle_commands d
              JOIN admin_host_lifecycle_receipts r ON r.command_id=d.command_id
              WHERE d.host_id=c.host_id AND d.seq>=c.seq AND r.status<>'rejected'))",
    )
    .bind(host_id)
    .fetch_one(connection)
    .await
}

async fn open_command(connection: &mut PgConnection, host_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM admin_host_lifecycle_commands
          WHERE host_id=$1 AND state IN ('requested','pending'))",
    )
    .bind(host_id)
    .fetch_one(connection)
    .await
}

/// A staff request. `confirmation` is the node identifier typed for `start`. For
/// `stop` and `restart` this only asks the host for a preview, as a dry run.
#[derive(Debug)]
pub struct Request<'a> {
    pub action: Action,
    pub reason: &'a str,
    pub confirmation: Option<&'a str>,
}

/// Record a command after live authorization. `start` also needs a fresh
/// step-up and the typed node identifier; a preview of `stop` or `restart` needs
/// the step-up and is confirmed later, in [`execute`].
pub async fn request(
    pool: &PgPool,
    authority: &dyn MutationCheck,
    context: CheckContext,
    settings: &Settings,
    request: Request<'_>,
) -> Result<String, Error> {
    let mut tx = pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    rbac::authorize_mutation(
        &mut tx,
        &[],
        authority,
        context,
        &[Permission::Access, Permission::ManageHostLifecycle],
    )
    .await?;
    if !wire::valid_reason(request.reason) || request.reason.trim().is_empty() {
        return Err(Error::Reason);
    }
    let step_up_at = match request.action {
        Action::Status(_) => None,
        Action::Start(_) => {
            let at = enforcement_step_up::current_timestamp(&mut tx, context)
                .await?
                .ok_or(Error::StepUp)?;
            if request.confirmation != Some(settings.node_id.as_str()) {
                return Err(Error::Confirmation);
            }
            Some(at)
        }
        Action::Stop(_) | Action::Restart(_) => {
            if !settings.transitions {
                return Err(Error::Unavailable);
            }
            let at = enforcement_step_up::current_timestamp(&mut tx, context)
                .await?
                .ok_or(Error::StepUp)?;
            Some(at)
        }
    };
    let drain_receipt = request.action.drain_receipt().map(String::from);
    lock_host(&mut tx, &settings.host_id).await?;
    let at = now(&mut tx).await?;
    expire(&mut tx, &settings.host_id, at).await?;
    if open_command(&mut tx, &settings.host_id).await? {
        return Err(Error::Busy);
    }
    if matches!(request.action, Action::Start(_)) && unresolved(&mut tx, &settings.host_id).await? {
        return Err(Error::Unresolved);
    }
    let command_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO admin_host_lifecycle_commands
           (command_id,host_id,node_id,verb,reason,requester,step_up_at,requested_at,
            dry_run,drain_receipt)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
    )
    .bind(&command_id)
    .bind(&settings.host_id)
    .bind(&settings.node_id)
    .bind(request.action.verb())
    .bind(request.reason)
    .bind(context.account)
    .bind(step_up_at)
    .bind(at)
    .bind(drain_receipt.is_some())
    .bind(&drain_receipt)
    .execute(&mut *tx)
    .await?;
    record(
        &mut tx,
        Some(context.account),
        "admin.host.command.requested",
        &command_id,
        json!({
            "host_id": settings.host_id,
            "node_id": settings.node_id,
            "verb": request.action.verb(),
            "dry_run": drain_receipt.is_some(),
            "drain_receipt": drain_receipt,
            "reason": request.reason,
        }),
    )
    .await?;
    tx.commit().await?;
    Ok(command_id)
}

#[derive(sqlx::FromRow)]
struct Open {
    command_id: String,
    node_id: String,
    verb: String,
    reason: String,
    requester: Uuid,
    step_up_at: Option<i64>,
    dry_run: bool,
    drain_receipt: Option<String>,
    preview_digest: Option<String>,
    approval_id: Option<String>,
    approver: Option<Uuid>,
    approved_at: Option<i64>,
    /// When the preview behind a real `stop` or `restart` ends.
    preview_expires_at: Option<i64>,
    envelope: Option<String>,
}
impl Open {
    fn action(&self) -> Option<Action> {
        let drain_receipt = match &self.drain_receipt {
            Some(digest) => Some(HostHash::parse(digest)?),
            None => None,
        };
        Action::stored(&self.verb, drain_receipt)
    }

    /// The requester and, for a real `stop` or `restart`, the approver.
    fn admins(&self) -> Vec<Uuid> {
        std::iter::once(self.requester)
            .chain(self.approver)
            .collect()
    }
}

/// Close an unanswered signed command once the host can no longer be working on
/// it. The sequence is not consumed: an envelope the host never admitted is
/// refused after its lifetime, so the next command reuses the number. A receipt
/// that arrives later is still recorded; [`pending`] asks for it if the command
/// reusing the number goes unanswered too.
pub async fn withdraw(
    pool: &PgPool,
    authority: &dyn MutationCheck,
    context: CheckContext,
    settings: &Settings,
    command_id: &str,
) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    rbac::authorize_mutation(
        &mut tx,
        &[],
        authority,
        context,
        &[Permission::Access, Permission::ManageHostLifecycle],
    )
    .await?;
    lock_host(&mut tx, &settings.host_id).await?;
    let at = now(&mut tx).await?;
    let withdrawn = sqlx::query(
        "UPDATE admin_host_lifecycle_commands SET state='withdrawn'
          WHERE command_id=$1 AND host_id=$2 AND state='pending' AND expires_at+$3<=$4",
    )
    .bind(command_id)
    .bind(&settings.host_id)
    .bind(EXECUTION_SECONDS)
    .bind(at)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if withdrawn != 1 {
        return Err(Error::NotWithdrawable);
    }
    record(
        &mut tx,
        Some(context.account),
        "admin.host.command.withdrawn",
        command_id,
        json!({ "host_id": settings.host_id }),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Once the open command `open_id` is past its lifetime, a withdrawn command
/// signed with the same number may be what the host executed. Their envelopes
/// take turns with the open one, least recently offered first; all are expired,
/// so none can execute and each can only fetch its stored receipt. `None` while
/// the open command can still be admitted.
async fn offer_expired(
    tx: &mut Transaction<'_, Postgres>,
    open_id: &str,
    at: i64,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "WITH due AS (
           SELECT c.command_id,c.state,c.offered,c.requested_at
             FROM admin_host_lifecycle_commands o
             JOIN admin_host_lifecycle_commands c ON c.host_id=o.host_id AND c.seq=o.seq
            WHERE o.command_id=$1 AND o.expires_at<=$2
              AND c.state IN ('pending','withdrawn'))
         UPDATE admin_host_lifecycle_commands
            SET offered=(SELECT max(offered)+1 FROM due)
          WHERE command_id=(SELECT command_id FROM due
                  ORDER BY offered,state='pending',requested_at,command_id LIMIT 1)
         RETURNING envelope",
    )
    .bind(open_id)
    .bind(at)
    .fetch_optional(&mut **tx)
    .await
}

/// The open command's signed envelope, signing it on first collection. The same
/// bytes are returned, also past their lifetime, until a receipt arrives or the
/// command is withdrawn. Past its lifetime it takes turns with the
/// withdrawn envelopes of the same number (see [`offer_expired`]).
pub async fn pending(pool: &PgPool, settings: &Settings) -> Result<Option<String>, Error> {
    let mut tx = pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    // Signing rechecks the requester and the approver, whose accounts and the role
    // fence are locked before the host row, the order `request` uses.
    let unsigned: Option<Vec<Uuid>> = sqlx::query_scalar(
        "SELECT array_remove(ARRAY[requester,approver],NULL)
           FROM admin_host_lifecycle_commands WHERE host_id=$1 AND state='requested'",
    )
    .bind(&settings.host_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(admins) = &unsigned {
        rbac::lock_accounts_and_mutation(&mut tx, admins).await?;
    }
    let consumed = lock_host(&mut tx, &settings.host_id).await?;
    let at = now(&mut tx).await?;
    expire(&mut tx, &settings.host_id, at).await?;
    let open: Option<Open> = sqlx::query_as(
        "SELECT c.command_id,c.node_id,c.verb,c.reason,c.requester,c.step_up_at,c.dry_run,
                c.drain_receipt,c.preview_digest,c.approval_id,c.approver,c.approved_at,
                p.expires_at AS preview_expires_at,c.envelope
           FROM admin_host_lifecycle_commands c
           LEFT JOIN admin_host_lifecycle_previews p ON p.command_id=c.preview_command_id
          WHERE c.host_id=$1 AND c.state IN ('requested','pending')",
    )
    .bind(&settings.host_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(open) = open else {
        tx.commit().await?;
        return Ok(None);
    };
    if let Some(envelope) = &open.envelope {
        let offered = offer_expired(&mut tx, &open.command_id, at).await?;
        tx.commit().await?;
        return Ok(Some(offered.unwrap_or_else(|| envelope.clone())));
    }
    // A request made after the first read has no lock yet; the next poll signs it.
    let admins = open.admins();
    if unsigned.as_ref() != Some(&admins) {
        tx.commit().await?;
        return Ok(None);
    }
    // Authority may have been withdrawn since the request.
    let permitted: bool = sqlx::query_scalar(
        "SELECT count(*)=cardinality($1::uuid[]) FROM accounts a
          WHERE a.id=ANY($1::uuid[]) AND a.status='active'
            AND a.email_verified_at IS NOT NULL
            AND (SELECT count(DISTINCT p.permission) FROM account_roles r
                   JOIN role_permissions p ON p.role_id=r.role_id
                  WHERE r.account_id=a.id AND p.permission IN ($2,$3))=2",
    )
    .bind(&admins)
    .bind(Permission::Access.as_str())
    .bind(Permission::ManageHostLifecycle.as_str())
    .fetch_one(&mut *tx)
    .await?;
    let action = open.action().ok_or(Error::Unavailable)?;
    let transition = action.drain_receipt().is_some();
    let lifetime = i64::try_from(wire::MAX_TTL_SECONDS).map_err(|_| Error::Unavailable)?;
    // Backdated, but never to before the step-up or approval the envelope claims.
    let not_before = (at - BACKDATE_SECONDS)
        .max(open.step_up_at.unwrap_or_default())
        .max(open.approved_at.unwrap_or_default());
    // A real transition never outlives its preview.
    let expires_at = open
        .preview_expires_at
        .map_or(not_before + lifetime, |preview| {
            preview.min(not_before + lifetime)
        });
    let number = |value: i64| {
        u64::try_from(value)
            .ok()
            .filter(|value| *value <= wire::MAX_NUMBER)
            .ok_or(Error::Unavailable)
    };
    let seq = consumed + 1;
    let approvals = match (open.approver, open.approval_id, open.approved_at) {
        (Some(admin), Some(approval_id), Some(approved_at)) => vec![Approval {
            admin_id: admin.to_string(),
            approval_id,
            approved_at: number(approved_at)?,
        }],
        _ => Vec::new(),
    };
    let confirmed = matches!(action, Action::Start(_)) || (transition && !open.dry_run);
    let mut envelope = Envelope {
        contract: wire::CONTRACT.into(),
        command_id: open.command_id.clone(),
        host_id: settings.host_id.clone(),
        node_id: settings.node_id.clone(),
        action,
        delegation: (),
        environment: wire::Environment::Test,
        seq: number(seq)?,
        not_before: number(not_before)?,
        expires_at: number(expires_at)?,
        dry_run: open.dry_run,
        controls: Controls {
            requester: open.requester.to_string(),
            reason: open.reason,
            step_up_at: open.step_up_at.map(number).transpose()?,
            approvals,
            preview_digest: open.preview_digest.as_deref().and_then(HostHash::parse),
            target_confirmation: confirmed.then(|| settings.node_id.clone()),
        },
        signer_key_id: settings.ops_key_id.clone(),
        signature: String::new(),
    };
    // Between the request and this poll an account may have lost its rights, the
    // switch or the node may have changed, and a step-up or preview may have ended.
    if !permitted
        || open.node_id != settings.node_id
        || (transition && !settings.transitions)
        || expires_at <= at
        || !wire::is_controlled(&envelope)
    {
        sqlx::query(
            "UPDATE admin_host_lifecycle_commands SET state='withdrawn' WHERE command_id=$1",
        )
        .bind(&open.command_id)
        .execute(&mut *tx)
        .await?;
        record(
            &mut tx,
            None,
            "admin.host.command.withdrawn",
            &open.command_id,
            json!({ "host_id": settings.host_id }),
        )
        .await?;
        tx.commit().await?;
        return Ok(None);
    }
    let keys_current = [settings.ops_validity, settings.receipt_validity]
        .into_iter()
        .all(|validity| validity.contains(not_before) && validity.contains(expires_at - 1));
    if !keys_current {
        return Err(Error::Unavailable);
    }
    wire::sign(&mut envelope, &settings.ops_key).map_err(|_| Error::Unavailable)?;
    let digest = wire::request_digest(&envelope).map_err(|_| Error::Unavailable)?;
    let body = serde_json::to_string(&envelope).map_err(|_| Error::Unavailable)?;
    sqlx::query(
        "UPDATE admin_host_lifecycle_commands
            SET state='pending',seq=$2,envelope=$3,request_digest=$4,expires_at=$5
          WHERE command_id=$1",
    )
    .bind(&open.command_id)
    .bind(seq)
    .bind(&body)
    .bind(&digest)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;
    record(
        &mut tx,
        None,
        "admin.host.command.signed",
        &open.command_id,
        json!({ "host_id": settings.host_id, "seq": seq, "request_digest": digest }),
    )
    .await?;
    tx.commit().await?;
    Ok(Some(body))
}

/// Accept one final, supervisor-signed receipt for a signed command. A repeat of
/// the stored bytes succeeds; any other body for that command conflicts.
pub async fn receive(pool: &PgPool, settings: &Settings, bytes: &[u8]) -> Result<(), Error> {
    let (receipt, value) = wire::decode_receipt(bytes).ok_or(Error::Malformed)?;
    let body = std::str::from_utf8(bytes).map_err(|_| Error::Malformed)?;
    if receipt.host_id != settings.host_id {
        return Err(Error::Denied);
    }
    let mut tx = pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    lock_host(&mut tx, &settings.host_id).await?;
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT receipt FROM admin_host_lifecycle_receipts WHERE host_id=$1 AND command_id=$2",
    )
    .bind(&settings.host_id)
    .bind(&receipt.command_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(stored) = stored {
        return if stored == body {
            Ok(())
        } else {
            Err(Error::Conflict)
        };
    }
    let at = now(&mut tx).await?;
    if receipt.signer_key_id != settings.receipt_key_id
        || !settings.receipt_validity.contains(at)
        || !wire::signature_valid(&value, &receipt.signature, &settings.receipt_key)
    {
        return Err(Error::Malformed);
    }
    if !receipt.status.is_final() {
        return Err(Error::Mismatch);
    }
    let seq = i64::try_from(receipt.seq).map_err(|_| Error::Malformed)?;
    let recorded_at = i64::try_from(receipt.recorded_at).map_err(|_| Error::Malformed)?;
    let command: Option<(String, Option<String>, bool, Uuid)> = sqlx::query_as(
        "SELECT verb,drain_receipt,dry_run,requester FROM admin_host_lifecycle_commands
          WHERE command_id=$1 AND host_id=$2 AND node_id=$3 AND seq=$4 AND request_digest=$5",
    )
    .bind(&receipt.command_id)
    .bind(&receipt.host_id)
    .bind(&receipt.node_id)
    .bind(seq)
    .bind(&receipt.request_digest)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((verb, drain_receipt, dry_run, requester)) = command else {
        return Err(Error::Mismatch);
    };
    // Exactly a dry run that succeeded answers with a preview, and only of itself.
    let action = Action::stored(&verb, drain_receipt.as_deref().and_then(HostHash::parse))
        .ok_or(Error::Unavailable)?;
    let previews = dry_run && receipt.status == ReceiptStatus::Succeeded;
    if receipt.impact.is_some() != previews
        || receipt
            .impact
            .as_ref()
            .is_some_and(|impact| !impact.answers(&receipt, action, wire::Environment::Test))
    {
        return Err(Error::Mismatch);
    }
    sqlx::query(
        "INSERT INTO admin_host_lifecycle_receipts
           (command_id,host_id,receipt,status,state,error,recorded_at,received_at)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
    )
    .bind(&receipt.command_id)
    .bind(&receipt.host_id)
    .bind(body)
    .bind(receipt.status.as_str())
    .bind(receipt.state.as_str())
    .bind(receipt.error.map(HostError::as_str))
    .bind(recorded_at)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE admin_host_lifecycle_commands SET state='final' WHERE command_id=$1")
        .bind(&receipt.command_id)
        .execute(&mut *tx)
        .await?;
    if let Some(impact) = &receipt.impact {
        transitions::store(&mut tx, requester, impact, at).await?;
    }
    // A refusal consumes no sequence but names the last one the host consumed. A
    // refusal that arrives late names an older one, so the number never goes back.
    let consumed = match receipt.last_consumed_seq {
        Some(last) => i64::try_from(last).map_err(|_| Error::Malformed)?,
        None => seq,
    };
    sqlx::query(
        "UPDATE admin_host_lifecycle_hosts SET consumed_seq=GREATEST(consumed_seq,$2)
          WHERE host_id=$1",
    )
    .bind(&receipt.host_id)
    .bind(consumed)
    .execute(&mut *tx)
    .await?;
    if receipt.status != ReceiptStatus::Rejected {
        // The host executed this command, so another one still open at its number
        // can only be refused. A refusal does not say which command took a number,
        // so it leaves the open one, which is still offered. The receipt's own
        // command is already final.
        let stranded: Vec<String> = sqlx::query_scalar(
            "UPDATE admin_host_lifecycle_commands SET state='withdrawn'
              WHERE host_id=$1 AND state='pending' AND seq<=$2
             RETURNING command_id",
        )
        .bind(&receipt.host_id)
        .bind(seq)
        .fetch_all(&mut *tx)
        .await?;
        for command_id in stranded {
            record(
                &mut tx,
                None,
                "admin.host.command.withdrawn",
                &command_id,
                json!({ "host_id": receipt.host_id, "consumed_by": receipt.command_id }),
            )
            .await?;
        }
    }
    record(
        &mut tx,
        None,
        "admin.host.command.receipt",
        &receipt.command_id,
        json!({
            "host_id": receipt.host_id,
            "last_consumed_seq": receipt.last_consumed_seq,
            "status": receipt.status.as_str(),
            "state": receipt.state.as_str(),
            "error": receipt.error.map(HostError::as_str),
            "audit_id": receipt.audit_id,
            "preview_digest": receipt.impact.as_ref().map(|impact| impact.digest),
        }),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Debug, sqlx::FromRow)]
pub struct HistoryRow {
    pub node_id: String,
    pub verb: String,
    pub dry_run: bool,
    pub reason: String,
    pub requester: Uuid,
    pub approver: Option<Uuid>,
    pub state: String,
    pub requested_at: i64,
    pub status: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug)]
pub struct Overview {
    /// State and age in seconds from the newest receipt, if it is still fresh.
    pub observed: Option<(String, i64)>,
    pub open: bool,
    /// The unanswered command staff may withdraw now.
    pub withdrawable: Option<String>,
    pub unresolved: bool,
    /// The newest unused preview that has not ended.
    pub preview: Option<Preview>,
    pub history: Vec<HistoryRow>,
}

pub async fn overview(pool: &PgPool, host_id: &str, node_id: &str) -> Result<Overview, Error> {
    let mut tx = pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    lock_host(&mut tx, host_id).await?;
    let at = now(&mut tx).await?;
    expire(&mut tx, host_id, at).await?;
    // Out-of-range times are dropped before the limit, so that one receipt with
    // a future time cannot hide the reports that follow it. A time ahead of the
    // receipt's own arrival stays wrong after the clock catches up with it. A
    // refusal observes nothing, so it does not replace an earlier report.
    let observed: Option<(String, i64)> = sqlx::query_as(
        "SELECT r.state,recorded_at FROM admin_host_lifecycle_receipts r
           JOIN admin_host_lifecycle_commands c USING(command_id)
          WHERE r.host_id=$1 AND c.node_id=$5 AND status<>'rejected' AND recorded_at BETWEEN $2 AND $3
            AND recorded_at<=received_at+$4
          ORDER BY recorded_at DESC,received_at DESC,c.seq DESC LIMIT 1",
    )
    .bind(host_id)
    .bind(at - STATE_FRESH_SECONDS)
    .bind(at + CLOCK_SKEW_SECONDS)
    .bind(CLOCK_SKEW_SECONDS)
    .bind(node_id)
    .fetch_optional(&mut *tx)
    .await?
    .map(|(state, recorded_at): (String, i64)| (state, at.saturating_sub(recorded_at).max(0)));
    let open = open_command(&mut tx, host_id).await?;
    let unresolved = unresolved(&mut tx, host_id).await?;
    let withdrawable: Option<String> = sqlx::query_scalar(
        "SELECT command_id FROM admin_host_lifecycle_commands
          WHERE host_id=$1 AND state='pending' AND expires_at+$2<=$3",
    )
    .bind(host_id)
    .bind(EXECUTION_SECONDS)
    .bind(at)
    .fetch_optional(&mut *tx)
    .await?;
    let preview = transitions::current(&mut tx, host_id, node_id, at).await?;
    // `unanswered` is derived: the lifetime ended and no receipt has come.
    let history = sqlx::query_as(
        "SELECT c.node_id,c.verb,c.dry_run,c.reason,c.requester,c.approver,
                CASE WHEN c.state='pending' AND c.expires_at<=$2 THEN 'unanswered'
                     ELSE c.state END AS state,
                c.requested_at,r.status,r.error
           FROM admin_host_lifecycle_commands c
           LEFT JOIN admin_host_lifecycle_receipts r ON r.command_id=c.command_id
          WHERE c.host_id=$1 ORDER BY c.requested_at DESC,c.command_id DESC LIMIT 20",
    )
    .bind(host_id)
    .bind(at)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Overview {
        observed,
        open,
        withdrawable,
        unresolved,
        preview,
        history,
    })
}
