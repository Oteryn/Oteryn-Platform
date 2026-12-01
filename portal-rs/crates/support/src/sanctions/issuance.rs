//! Transactional issuance for authorized, confirmed character sanctions.
use super::{
    enforcement::{self, Command, Intent, Profile, Profiles},
    export::{self, EnforcementRevision},
    valid_id,
};
use serde::{Serialize, Serializer};
use serde_json::Value;
use sqlx::{Acquire, Postgres, Transaction};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Window {
    pub effective_at_ms: i64,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(tag = "intent", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Transition {
    Apply {
        account_id: Uuid,
        character_id: Uuid,
        #[serde(serialize_with = "serialize_profile")]
        profile: Profile,
        window: Window,
    },
    Replace {
        sanction_stream_id: Uuid,
        window: Window,
    },
    Revoke {
        sanction_stream_id: Uuid,
    },
}

fn serialize_profile<S: Serializer>(profile: &Profile, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(profile.as_str())
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Decision<'a> {
    /// Stable Platform decision key, reused for retries of this exact decision.
    #[serde(skip)]
    pub id: Uuid,
    pub transition: Transition,
    pub policy_revision: i64,
    pub reason_code: u16,
    pub public_reason: &'a str,
    /// The already-written audit record in the caller's transaction.
    #[serde(skip)]
    pub audit_ref: Uuid,
    pub correlation_id: Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Receipt {
    /// Retain on the Platform sanction for future transitions and appeals.
    pub sanction_stream_id: Uuid,
    pub decision_revision: Option<i64>,
    pub operation_id: Option<Uuid>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid enforcement decision")]
    Invalid,
    #[error("enforcement sanction stream not found")]
    NotFound,
    #[error("enforcement decision conflicts with existing lineage")]
    Conflict,
    #[error("enforcement dispatch unavailable for this stream")]
    DispatchUnavailable,
    #[error("enforcement decision encoding unavailable")]
    Encoding(#[from] serde_json::Error),
    #[error("enforcement decision storage unavailable")]
    Storage(#[from] sqlx::Error),
    #[error(transparent)]
    Export(#[from] export::Error),
    #[error(transparent)]
    Enforcement(#[from] enforcement::Error),
}

#[derive(sqlx::FromRow)]
struct Issued {
    sanction_stream_id: Uuid,
    decision_revision: Option<i64>,
    operation_id: Option<Uuid>,
    audit_ref: Uuid,
    request: Value,
}

/// Call after authorization, MFA, the Platform sanction mutation and audit, at
/// the end of the same transaction. The caller must hold its sanction/version
/// fence and commit only on success. Exact replays reuse the same decision key,
/// audit reference and arguments and return the original receipt.
///
/// The N009 publication lock serializes replay checks and revision allocation.
/// It is taken before the command publication lock. A savepoint removes all
/// issuance effects on error, even when the caller handles a typed refusal.
pub async fn issue(
    tx: &mut Transaction<'_, Postgres>,
    profiles: &Profiles,
    decision: &Decision<'_>,
) -> Result<Receipt, Error> {
    let mut savepoint = tx.begin().await?;
    match issue_in(&mut savepoint, profiles, decision).await {
        Ok(receipt) => {
            savepoint.commit().await?;
            Ok(receipt)
        }
        Err(error) => {
            savepoint.rollback().await?;
            Err(error)
        }
    }
}

async fn issue_in(
    tx: &mut Transaction<'_, Postgres>,
    profiles: &Profiles,
    decision: &Decision<'_>,
) -> Result<Receipt, Error> {
    let (intent, existing, window) = match decision.transition {
        Transition::Apply {
            account_id,
            character_id,
            window,
            ..
        } => {
            check_id(account_id)?;
            check_id(character_id)?;
            (Intent::Apply, None, Some(window))
        }
        Transition::Replace {
            sanction_stream_id,
            window,
        } => {
            check_id(sanction_stream_id)?;
            (Intent::Replace, Some(sanction_stream_id), Some(window))
        }
        Transition::Revoke { sanction_stream_id } => {
            check_id(sanction_stream_id)?;
            (Intent::Revoke, Some(sanction_stream_id), None)
        }
    };
    for id in [decision.id, decision.audit_ref, decision.correlation_id] {
        check_id(id)?;
    }
    if decision.policy_revision <= 0
        || decision.reason_code == 0
        || !export::valid_reason(decision.public_reason)
        || window.is_some_and(|w| w.effective_at_ms <= 0 || w.expires_at_ms <= w.effective_at_ms)
    {
        return Err(Error::Invalid);
    }

    let request = serde_json::to_value(decision)?;
    sqlx::query("SELECT position FROM support_sanction_export_counter WHERE singleton FOR UPDATE")
        .fetch_one(&mut **tx)
        .await?;
    if let Some(previous) = sqlx::query_as::<_, Issued>(
        "SELECT sanction_stream_id,decision_revision,operation_id,audit_ref,request
         FROM support_enforcement_lineage WHERE decision_id=$1",
    )
    .bind(decision.id)
    .fetch_optional(&mut **tx)
    .await?
    {
        if previous.audit_ref != decision.audit_ref || previous.request != request {
            return Err(Error::Conflict);
        }
        return Ok(Receipt {
            sanction_stream_id: previous.sanction_stream_id,
            decision_revision: previous.decision_revision,
            operation_id: previous.operation_id,
        });
    }

    let stream = existing.unwrap_or_else(Uuid::now_v7);
    let display = match decision.transition {
        Transition::Apply {
            account_id,
            character_id,
            profile,
            window,
        } => Some(EnforcementRevision {
            account_id,
            character_id,
            kind: match profile {
                Profile::Mute => 1,
                Profile::Jail => 2,
            },
            starts_at_ms: window.effective_at_ms,
            ends_at_ms: window.expires_at_ms,
            revoked: false,
        }),
        _ => continuing_display(tx, stream).await?,
    };
    let mut receipt = Receipt {
        sanction_stream_id: stream,
        decision_revision: None,
        operation_id: None,
    };
    if let Some(mut display) = display {
        let profile = match display.kind {
            1 => Profile::Mute,
            2 => Profile::Jail,
            _ => return Err(Error::Conflict),
        };
        if intent == Intent::Replace && display.revoked {
            return Err(Error::Conflict);
        }
        if intent == Intent::Revoke && !profiles.enabled(profile) {
            return Err(Error::DispatchUnavailable);
        }
        if profiles.enabled(profile) {
            let prior_decision_revision = if intent == Intent::Apply {
                None
            } else {
                Some(
                    sqlx::query_scalar(
                        "SELECT decision_revision FROM support_enforcement_commands
                     WHERE sanction_stream_id=$1 ORDER BY decision_revision DESC LIMIT 1",
                    )
                    .bind(stream)
                    .fetch_one(&mut **tx)
                    .await?,
                )
            };
            if let Some(window) = window {
                display.starts_at_ms = window.effective_at_ms;
                display.ends_at_ms = window.expires_at_ms;
            }
            display.revoked = intent == Intent::Revoke;
            let revision = display
                .append(tx, stream, decision.reason_code, decision.public_reason)
                .await?;
            let command = Command {
                operation_id: Uuid::now_v7(),
                sanction_stream_id: stream,
                intent,
                profile,
                decision_revision: revision,
                prior_decision_revision,
                policy_revision: decision.policy_revision,
                account_id: display.account_id,
                character_id: display.character_id,
                effective_at_ms: window.map(|w| w.effective_at_ms),
                expires_at_ms: window.map(|w| w.expires_at_ms),
                reason_code: Some(decision.reason_code),
                decided_at_ms: sqlx::query_scalar(
                    "SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint",
                )
                .fetch_one(&mut **tx)
                .await?,
                audit_ref: decision.audit_ref,
                correlation_id: decision.correlation_id,
            };
            enforcement::record(tx, profiles, &command)
                .await?
                .ok_or(Error::Conflict)?;
            receipt.decision_revision = Some(revision);
            receipt.operation_id = Some(command.operation_id);
        }
    }

    sqlx::query(
        "INSERT INTO support_enforcement_lineage
         (decision_id,sanction_stream_id,intent,decision_revision,operation_id,audit_ref,request)
         VALUES($1,$2,$3,$4,$5,$6,$7)",
    )
    .bind(decision.id)
    .bind(stream)
    .bind(intent.as_str())
    .bind(receipt.decision_revision)
    .bind(receipt.operation_id)
    .bind(decision.audit_ref)
    .bind(request)
    .execute(&mut **tx)
    .await?;
    Ok(receipt)
}

fn check_id(id: Uuid) -> Result<(), Error> {
    valid_id(id).map_err(|_| Error::Invalid)
}

async fn continuing_display(
    tx: &mut Transaction<'_, Postgres>,
    stream: Uuid,
) -> Result<Option<EnforcementRevision>, Error> {
    let (issued, revoked): (bool, bool) = sqlx::query_as(
        "SELECT origin.operation_id IS NOT NULL,
                EXISTS (SELECT 1 FROM support_enforcement_lineage
                        WHERE sanction_stream_id=$1 AND intent='REVOKE')
         FROM support_enforcement_lineage origin
         WHERE origin.sanction_stream_id=$1 AND origin.intent='APPLY'",
    )
    .bind(stream)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::NotFound)?;
    if revoked {
        return Err(Error::Conflict);
    }
    // Under E8 an APPLY made with its profile off never acquires a Game lineage.
    if !issued {
        return Ok(None);
    }
    Ok(Some(EnforcementRevision::latest(tx, stream).await?))
}
