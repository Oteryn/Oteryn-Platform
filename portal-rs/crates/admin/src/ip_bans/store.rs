//! Decisions and their journal. Every writer holds the counter row until commit, so
//! a decision, its command and its position appear together and in order.
//! Accounts and the role fence are locked before the counter.
use super::{
    Error, REASONS, Settings,
    address::{self, Address},
    command::{Command, Intent, digest},
};
use crate::{
    audit::{self, AuditContext, Entry},
    control::controls::http::enforcement_step_up,
    rbac::{self, CheckContext, MutationCheck, Permission},
};
use serde_json::{Value, json};
use sqlx::{FromRow, PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

pub const MAX_DAYS: i64 = 365;
pub const MAX_NOTE: usize = 500;
pub const PAGE_SIZE: i64 = 50;
const DAY_MS: i64 = 86_400_000;

/// What staff type for a new or changed ban.
#[derive(Debug, Clone, Copy)]
pub struct Terms<'a> {
    pub days: i64,
    pub reason_code: u16,
    pub note: &'a str,
}
impl Terms<'_> {
    fn validate(&self) -> Result<(), Error> {
        if !(1..=MAX_DAYS).contains(&self.days) {
            return Err(Error::Days);
        }
        explained(self.reason_code, self.note)
    }
}

fn explained(reason_code: u16, note: &str) -> Result<(), Error> {
    if !REASONS.iter().any(|(code, _)| *code == reason_code) {
        return Err(Error::Reason);
    }
    if note.trim().is_empty() || note.chars().count() > MAX_NOTE || address::mentioned_in(note) {
        return Err(Error::Note);
    }
    Ok(())
}

#[derive(FromRow)]
struct Ban {
    sanction_stream_id: Uuid,
    source_address: String,
    state: String,
    decision_revision: i64,
    policy_revision: i64,
    effective_at_ms: i64,
    expires_at_ms: i64,
    reason_code: i32,
}
impl Ban {
    fn address(&self) -> Result<Address, Error> {
        Address::canonical(&self.source_address).ok_or(Error::Unavailable)
    }

    fn audit(&self) -> Value {
        json!({
            "state": self.state,
            "revision": self.decision_revision,
            "policy_revision": self.policy_revision,
            "effective_at_ms": self.effective_at_ms,
            "expires_at_ms": self.expires_at_ms,
            "reason_code": self.reason_code,
        })
    }
}

const BAN: &str = "SELECT sanction_stream_id,source_address,state,decision_revision,policy_revision,effective_at_ms,expires_at_ms,reason_code FROM ip_bans";

/// Authorize, check the fresh step-up and take the journal. Returns the decision time.
async fn authorize(
    tx: &mut Transaction<'_, Postgres>,
    authority: &dyn MutationCheck,
    context: CheckContext,
) -> Result<i64, Error> {
    rbac::authorize_mutation(
        tx,
        &[],
        authority,
        context,
        &[
            Permission::Access,
            Permission::GameSanctionRead,
            Permission::GameSanctionBan,
        ],
    )
    .await?;
    enforcement_step_up::current_timestamp(tx, context)
        .await?
        .ok_or(Error::StepUp)?;
    lock_journal(tx).await
}

/// Serialize with every other decision, result and stream read. The time is read
/// after the lock, so a checkpoint taken earlier never claims this decision.
pub(super) async fn lock_journal(tx: &mut PgConnection) -> Result<i64, Error> {
    sqlx::query("SELECT position FROM ip_ban_counter WHERE singleton FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;
    Ok(
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint")
            .fetch_one(tx)
            .await?,
    )
}

/// The revision the game holds for this lineage: the newest command's, or what the
/// game reported when it refused that command. Zero means the game holds nothing.
async fn held_revision(tx: &mut PgConnection, stream: Uuid) -> Result<i64, Error> {
    Ok(sqlx::query_scalar(
        "SELECT coalesce(r.accepted_decision_revision,c.decision_revision)
           FROM ip_ban_commands c
           LEFT JOIN ip_ban_current_results r
             ON r.operation_id=c.operation_id AND r.state='REJECTED'
          WHERE c.sanction_stream_id=$1 ORDER BY c.position DESC LIMIT 1",
    )
    .bind(stream)
    .fetch_optional(tx)
    .await?
    .unwrap_or(0))
}

async fn append(tx: &mut PgConnection, command: &Command) -> Result<(), Error> {
    let bytes = command.encode()?;
    let position: i64 = sqlx::query_scalar(
        "UPDATE ip_ban_counter SET position=position+1 WHERE singleton RETURNING position",
    )
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO ip_ban_commands
           (position,operation_id,sanction_stream_id,decision_revision,intent,command,command_digest)
         VALUES($1,$2,$3,$4,$5,$6,$7)",
    )
    .bind(position)
    .bind(command.operation_id)
    .bind(command.sanction_stream_id)
    .bind(command.decision_revision)
    .bind(command.intent.as_str())
    .bind(&bytes)
    .bind(digest(&bytes))
    .execute(tx)
    .await?;
    Ok(())
}

/// The audit row names the lineage, never the address or the note.
async fn record(
    tx: &mut Transaction<'_, Postgres>,
    actor: Option<Uuid>,
    request_id: Uuid,
    action: &str,
    (stream, before, after): (Uuid, Value, Value),
) -> Result<Uuid, Error> {
    Ok(audit::append(
        tx,
        Entry {
            context: AuditContext { actor, request_id },
            action,
            target: &stream.to_string(),
            before,
            after,
        },
    )
    .await?)
}

/// Ban one address for whole days from now and publish `APPLY`.
pub async fn issue(
    pool: &PgPool,
    authority: &dyn MutationCheck,
    context: CheckContext,
    settings: Settings,
    raw_address: &str,
    terms: Terms<'_>,
) -> Result<Uuid, Error> {
    let source_address = Address::parse(raw_address).ok_or(Error::Address)?;
    terms.validate()?;
    let mut tx = pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    let now = authorize(&mut tx, authority, context).await?;
    if let Some(current) = sqlx::query_as::<_, Ban>(sqlx::AssertSqlSafe(format!(
        "{BAN} WHERE source_address=$1 AND state='ACTIVE' FOR UPDATE"
    )))
    .bind(source_address.as_str())
    .fetch_optional(&mut *tx)
    .await?
    {
        if current.expires_at_ms > now {
            return Err(Error::Duplicate);
        }
        // Its end has passed but the worker has not closed it yet.
        expire(&mut tx, &current).await?;
    }
    let ban = Ban {
        sanction_stream_id: Uuid::now_v7(),
        source_address: source_address.as_str().into(),
        state: "ACTIVE".into(),
        decision_revision: 1,
        policy_revision: settings.policy_revision,
        effective_at_ms: now,
        expires_at_ms: now + terms.days * DAY_MS,
        reason_code: i32::from(terms.reason_code),
    };
    let request_id = Uuid::now_v7();
    let audit_ref = record(
        &mut tx,
        Some(context.account),
        request_id,
        "admin.ip_ban.issued",
        (ban.sanction_stream_id, Value::Null, ban.audit()),
    )
    .await?;
    sqlx::query(
        "INSERT INTO ip_bans
           (sanction_stream_id,source_address,state,decision_revision,policy_revision,
            effective_at_ms,expires_at_ms,reason_code,note,decided_by,decided_at_ms,audit_ref)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
    )
    .bind(ban.sanction_stream_id)
    .bind(&ban.source_address)
    .bind(&ban.state)
    .bind(ban.decision_revision)
    .bind(ban.policy_revision)
    .bind(ban.effective_at_ms)
    .bind(ban.expires_at_ms)
    .bind(ban.reason_code)
    .bind(terms.note.trim())
    .bind(context.account)
    .bind(now)
    .bind(audit_ref)
    .execute(&mut *tx)
    .await?;
    append(
        &mut tx,
        &Command {
            operation_id: Uuid::now_v7(),
            sanction_stream_id: ban.sanction_stream_id,
            intent: Intent::Apply,
            decision_revision: ban.decision_revision,
            prior_decision_revision: None,
            policy_revision: ban.policy_revision,
            source_address,
            effective_at_ms: Some(ban.effective_at_ms),
            expires_at_ms: Some(ban.expires_at_ms),
            reason_code: Some(terms.reason_code),
            decided_at_ms: now,
            audit_ref,
            correlation_id: request_id,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(ban.sanction_stream_id)
}

/// Give one lineage new terms, or end it. `expected` is the revision the staff member
/// saw; another decision in between is a conflict.
pub async fn change(
    pool: &PgPool,
    authority: &dyn MutationCheck,
    context: CheckContext,
    settings: Settings,
    (stream, expected): (Uuid, i64),
    change: Change<'_>,
) -> Result<(), Error> {
    match change {
        Change::Replace(terms) => terms.validate()?,
        Change::Revoke { reason_code, note } => explained(reason_code, note)?,
    }
    let mut tx = pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    let now = authorize(&mut tx, authority, context).await?;
    let mut ban = sqlx::query_as::<_, Ban>(sqlx::AssertSqlSafe(format!(
        "{BAN} WHERE sanction_stream_id=$1 FOR UPDATE"
    )))
    .bind(stream)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::NotFound)?;
    let held = held_revision(&mut tx, stream).await?;
    // The game may still hold a ban whose end it refused.
    let ended_but_held = ban.state != "ACTIVE" && end_refused(&mut tx, stream).await?;
    let open = match change {
        Change::Replace(_) => ban.state == "ACTIVE" && ban.expires_at_ms > now,
        Change::Revoke { .. } => ban.state == "ACTIVE" || ended_but_held,
    };
    if ban.decision_revision != expected || !open {
        return Err(Error::Conflict);
    }
    let before = ban.audit();
    ban.decision_revision += 1;
    ban.policy_revision = settings.policy_revision;
    let (intent, reason_code, note, action) = match change {
        Change::Replace(terms) => {
            if held == 0 {
                return Err(Error::NotHeld);
            }
            ban.effective_at_ms = now;
            ban.expires_at_ms = now + terms.days * DAY_MS;
            (
                Intent::Replace,
                terms.reason_code,
                terms.note,
                "admin.ip_ban.replaced",
            )
        }
        Change::Revoke { reason_code, note } => {
            ban.state = "REVOKED".into();
            (Intent::Revoke, reason_code, note, "admin.ip_ban.revoked")
        }
    };
    ban.reason_code = i32::from(reason_code);
    let request_id = Uuid::now_v7();
    let audit_ref = record(
        &mut tx,
        Some(context.account),
        request_id,
        action,
        (stream, before, ban.audit()),
    )
    .await?;
    sqlx::query(
        "UPDATE ip_bans SET state=$2,decision_revision=$3,policy_revision=$4,effective_at_ms=$5,
                expires_at_ms=$6,reason_code=$7,note=$8,decided_by=$9,decided_at_ms=$10,audit_ref=$11
          WHERE sanction_stream_id=$1",
    )
    .bind(stream)
    .bind(&ban.state)
    .bind(ban.decision_revision)
    .bind(ban.policy_revision)
    .bind(ban.effective_at_ms)
    .bind(ban.expires_at_ms)
    .bind(ban.reason_code)
    .bind(note.trim())
    .bind(context.account)
    .bind(now)
    .bind(audit_ref)
    .execute(&mut *tx)
    .await?;
    // A lineage the game refused from the start has nothing there to revoke.
    if held > 0 {
        let timed = intent == Intent::Replace;
        append(
            &mut tx,
            &Command {
                operation_id: Uuid::now_v7(),
                sanction_stream_id: stream,
                intent,
                decision_revision: ban.decision_revision,
                prior_decision_revision: Some(held),
                policy_revision: ban.policy_revision,
                source_address: ban.address()?,
                effective_at_ms: timed.then_some(ban.effective_at_ms),
                expires_at_ms: timed.then_some(ban.expires_at_ms),
                reason_code: Some(reason_code),
                decided_at_ms: now,
                audit_ref,
                correlation_id: request_id,
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub enum Change<'a> {
    Replace(Terms<'a>),
    Revoke { reason_code: u16, note: &'a str },
}

/// Only the newest command counts, also while the game has not answered it.
async fn end_refused(tx: &mut PgConnection, stream: Uuid) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT coalesce((SELECT c.intent IN ('REVOKE','EXPIRE') AND r.state='REJECTED'
                 AND r.accepted_decision_revision>0
            FROM ip_ban_commands c LEFT JOIN ip_ban_current_results r USING (operation_id)
           WHERE c.sanction_stream_id=$1 ORDER BY c.position DESC LIMIT 1),false)",
    )
    .bind(stream)
    .fetch_one(tx)
    .await?)
}

/// Members of the timed command that an `EXPIRE` repeats.
#[derive(serde::Deserialize)]
struct Timed {
    policy_revision: i64,
    decided_at_ms: i64,
    audit_ref: Uuid,
}

/// Close a lineage whose interval has passed and publish `EXPIRE` for the timed
/// decision the game holds. The caller holds the journal and the ban row.
async fn expire(tx: &mut Transaction<'_, Postgres>, ban: &Ban) -> Result<(), Error> {
    let stream = ban.sanction_stream_id;
    let held = held_revision(tx, stream).await?;
    let correlation_id = Uuid::now_v7();
    let mut after = ban.audit();
    if let Some(state) = after.get_mut("state") {
        *state = json!("EXPIRED");
    }
    record(
        tx,
        None,
        correlation_id,
        "admin.ip_ban.expired",
        (stream, ban.audit(), after),
    )
    .await?;
    sqlx::query("UPDATE ip_bans SET state='EXPIRED' WHERE sanction_stream_id=$1")
        .bind(stream)
        .execute(&mut **tx)
        .await?;
    if held == 0 {
        return Ok(());
    }
    let bytes: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT command FROM ip_ban_commands
          WHERE sanction_stream_id=$1 AND decision_revision=$2 AND intent IN ('APPLY','REPLACE')
          ORDER BY position DESC LIMIT 1",
    )
    .bind(stream)
    .bind(held)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(bytes) = bytes else {
        // The game reported a revision that this journal never timed. The ban has
        // ended by its own interval, and one such row must not hold up the others.
        tracing::warn!(%stream, held, "ip ban ended without an expiry command");
        return Ok(());
    };
    let timed: Timed = serde_json::from_slice(&bytes).map_err(|_| Error::Unavailable)?;
    append(
        tx,
        &Command {
            operation_id: Uuid::now_v7(),
            sanction_stream_id: stream,
            intent: Intent::Expire,
            decision_revision: held,
            prior_decision_revision: None,
            policy_revision: timed.policy_revision,
            source_address: ban.address()?,
            effective_at_ms: None,
            expires_at_ms: None,
            reason_code: None,
            decided_at_ms: timed.decided_at_ms,
            audit_ref: timed.audit_ref,
            correlation_id,
        },
    )
    .await
}

/// Close up to `limit` lineages whose interval has passed.
pub(super) async fn expire_due(pool: &PgPool, limit: i64) -> Result<usize, Error> {
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let now = lock_journal(&mut tx).await?;
    let due: Vec<Ban> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{BAN} WHERE state='ACTIVE' AND expires_at_ms<=$1
         ORDER BY expires_at_ms LIMIT $2 FOR UPDATE"
    )))
    .bind(now)
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    for ban in &due {
        expire(&mut tx, ban).await?;
    }
    tx.commit().await?;
    Ok(due.len())
}

/// One line of the staff list, with what the game last said about it.
#[derive(FromRow)]
pub struct Listed {
    pub sanction_stream_id: Uuid,
    pub source_address: String,
    pub state: String,
    pub decision_revision: i64,
    pub effective_at_ms: i64,
    pub expires_at_ms: i64,
    pub reason_code: i32,
    pub note: String,
    pub decided_by: Uuid,
    /// Still running by its own interval.
    pub running: bool,
    /// Whether any command was published, and the state and code of its result.
    pub published: bool,
    pub result_state: Option<String>,
    pub result_code: Option<String>,
    /// The game refused to end a ban that it holds.
    pub end_refused: bool,
}

/// The address and the staff note stay out of debug output.
impl std::fmt::Debug for Listed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listed")
            .field("sanction_stream_id", &self.sanction_stream_id)
            .field("state", &self.state)
            .field("decision_revision", &self.decision_revision)
            .finish_non_exhaustive()
    }
}

/// Newest lineages first, older than `before` when given.
pub async fn list(pool: &PgPool, before: Option<Uuid>) -> Result<Vec<Listed>, Error> {
    Ok(sqlx::query_as(
        "SELECT b.sanction_stream_id,b.source_address,b.state,b.decision_revision,
                b.effective_at_ms,b.expires_at_ms,b.reason_code,b.note,b.decided_by,
                b.state='ACTIVE'
                  AND b.expires_at_ms>extract(epoch FROM clock_timestamp())*1000 AS running,
                c.operation_id IS NOT NULL AS published,
                r.state AS result_state,r.result_code,
                coalesce(c.intent IN ('REVOKE','EXPIRE') AND r.state='REJECTED'
                  AND r.accepted_decision_revision>0,false) AS end_refused
           FROM ip_bans b
           LEFT JOIN LATERAL (
                SELECT operation_id,intent FROM ip_ban_commands
                 WHERE sanction_stream_id=b.sanction_stream_id ORDER BY position DESC LIMIT 1
           ) c ON true
           LEFT JOIN ip_ban_current_results r ON r.operation_id=c.operation_id
          WHERE $1::uuid IS NULL OR b.sanction_stream_id<$1
          ORDER BY b.sanction_stream_id DESC LIMIT $2",
    )
    .bind(before)
    .bind(PAGE_SIZE)
    .fetch_all(pool)
    .await?)
}
