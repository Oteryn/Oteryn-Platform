//! Name locks decided on the Platform: a staff member locks or lifts one character
//! name, and the decision joins the ordered stream the game reads
//! (`oteryn_support::sanctions::name_locks`, contract
//! `OTERYN_GAME_NAME_LOCK_STREAM_V1`). Current state and revisions are written by
//! `oteryn_characters::services::namelock`. The game control command for name locks is
//! a separate path and is not used here.
#[cfg(test)]
mod tests;

use crate::{
    audit::{self, AuditContext, Entry},
    control::controls::http::enforcement_step_up,
    rbac::{self, CheckContext, MutationCheck, Permission},
};
use axum::{Router, http::StatusCode};
use oteryn_characters::{
    commands::Error as Refused,
    services::namelock::{self, DecidedBy},
};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

pub const FLAG: &str = "OTERYN_NAME_LOCK_STREAM_ENABLED";
/// The one peer that may read the stream.
pub const IDENTITY: &str = "OTERYN_NAME_LOCK_STREAM_IDENTITY";
pub const MAX_DAYS: i32 = 365;
pub const MAX_NOTE: usize = 500;
pub const PAGE_SIZE: i64 = 50;

/// What staff may choose, with the text key of each. The numbers the game receives
/// are in [`namelock::REASONS`].
pub const LOCK_REASONS: &[(&str, &str)] = &[
    ("OFFENSIVE_NAME", "name-lock-reason-offensive"),
    ("IMPERSONATION", "name-lock-reason-impersonation"),
    ("NAME_RULE", "name-lock-reason-rule"),
];
pub const LIFT_REASONS: &[(&str, &str)] = &[
    ("APPEAL_ACCEPTED", "name-lock-reason-appeal"),
    ("DECIDED_BY_MISTAKE", "name-lock-reason-mistake"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("access denied")]
    Denied,
    #[error("fresh step-up required")]
    StepUp,
    #[error("no single character matches")]
    Character,
    #[error("the lock length is out of range")]
    Days,
    #[error("the reason is unknown")]
    Reason,
    #[error("a short note is required")]
    Note,
    #[error("the name is already locked")]
    Duplicate,
    #[error("the lock changed in the meantime")]
    Conflict,
    #[error("no such lock")]
    NotFound,
    #[error("name locks unavailable")]
    Unavailable,
}
impl Error {
    pub fn status(self) -> StatusCode {
        match self {
            Self::Denied | Self::StepUp => StatusCode::FORBIDDEN,
            Self::Character | Self::Days | Self::Reason | Self::Note => StatusCode::BAD_REQUEST,
            Self::Duplicate | Self::Conflict => StatusCode::CONFLICT,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}
impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        let code = error
            .as_database_error()
            .and_then(|error| error.code().map(|code| code.into_owned()));
        tracing::error!(code = code.as_deref(), "name lock storage failed");
        Self::Unavailable
    }
}
impl From<rbac::Error> for Error {
    fn from(error: rbac::Error) -> Self {
        match error {
            rbac::Error::Storage(error) => error.into(),
            _ => Self::Denied,
        }
    }
}

fn enabled(lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    lookup(FLAG).as_deref() == Some("true")
}

/// The staff page. Off by default; no route exists while the flag is off.
pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    configured_router_from(pool, &|key| std::env::var(key).ok())
}

/// [`configured_router`] reading its configuration through `lookup`.
pub fn configured_router_from(
    pool: PgPool,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    if enabled(lookup) {
        crate::console::name_locks::router(pool, lookup)
    } else {
        Ok(Router::new())
    }
}

fn explained<'a>(
    reasons: &[(&str, &str)],
    reason: &str,
    account: Uuid,
    note: &'a str,
) -> Result<DecidedBy<'a>, Error> {
    if !reasons.iter().any(|(code, _)| *code == reason) {
        return Err(Error::Reason);
    }
    let note = note.trim();
    if note.is_empty() || note.chars().count() > MAX_NOTE {
        return Err(Error::Note);
    }
    Ok(DecidedBy { account, note })
}

async fn authorize(
    tx: &mut Transaction<'_, Postgres>,
    authority: &dyn MutationCheck,
    context: CheckContext,
) -> Result<(), Error> {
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
    Ok(())
}

/// The character with this ID or this exact current name, in any letter case. Two
/// characters with one name are refused; the ID tells them apart. Only snapshots of
/// the feed's current epoch and source count: an older one can carry a former name.
/// A feed that is merely late still counts.
async fn character(
    tx: &mut Transaction<'_, Postgres>,
    typed: &str,
) -> Result<(Uuid, String), Error> {
    let typed = typed.trim();
    let mut found: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT c.character_id,c.name
           FROM account_characters c JOIN account_character_snapshots s USING (account_id)
           JOIN account_character_feed f ON f.id=1 AND f.highest_epoch=s.projection_epoch
            AND f.source_authority=s.source_authority
          WHERE NOT s.invalid AND (c.character_id=$1 OR ($1 IS NULL AND lower(c.name)=lower($2)))
          LIMIT 2",
    )
    .bind(Uuid::parse_str(typed).ok())
    .bind(typed)
    .fetch_all(&mut **tx)
    .await?;
    match (found.pop(), found.pop()) {
        (Some(only), None) => Ok(only),
        _ => Err(Error::Character),
    }
}

/// The audit row names the lock and the character, never the note.
async fn record(
    tx: &mut Transaction<'_, Postgres>,
    actor: Uuid,
    action: &str,
    (stream, before, after): (Uuid, Value, Value),
) -> Result<(), Error> {
    audit::append(
        tx,
        Entry {
            context: AuditContext {
                actor: Some(actor),
                request_id: Uuid::now_v7(),
            },
            action,
            target: &stream.to_string(),
            before,
            after,
        },
    )
    .await?;
    Ok(())
}

/// Lock the current name of one character. No `days` means until it is lifted.
pub async fn issue(
    pool: &PgPool,
    authority: &dyn MutationCheck,
    context: CheckContext,
    typed: &str,
    (reason, days, note): (&str, Option<i32>, &str),
) -> Result<Uuid, Error> {
    if days.is_some_and(|days| !(1..=MAX_DAYS).contains(&days)) {
        return Err(Error::Days);
    }
    let by = explained(LOCK_REASONS, reason, context.account, note)?;
    let mut tx = pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    authorize(&mut tx, authority, context).await?;
    let (character, name) = character(&mut tx, typed).await?;
    let stream = namelock::issue(&mut tx, (character, &name), reason, days, by)
        .await
        .map_err(|error| match error {
            Refused::Conflict => Error::Duplicate,
            _ => Error::Unavailable,
        })?;
    record(
        &mut tx,
        context.account,
        "admin.name_lock.issued",
        (
            stream,
            Value::Null,
            json!({"character_id": character, "name": name, "revision": 1,
                   "reason": reason, "days": days}),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(stream)
}

/// Lift one lock. `expected` is the revision the staff member saw.
pub async fn lift(
    pool: &PgPool,
    authority: &dyn MutationCheck,
    context: CheckContext,
    (stream, expected): (Uuid, i64),
    (reason, note): (&str, &str),
) -> Result<(), Error> {
    let by = explained(LIFT_REASONS, reason, context.account, note)?;
    let mut tx = pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    authorize(&mut tx, authority, context).await?;
    let character = namelock::lift(&mut tx, (stream, expected), reason, by)
        .await
        .map_err(|error| match error {
            Refused::Conflict => Error::Conflict,
            Refused::NotFound => Error::NotFound,
            _ => Error::Unavailable,
        })?;
    record(
        &mut tx,
        context.account,
        "admin.name_lock.lifted",
        (
            stream,
            json!({"state": "ACTIVE", "revision": expected}),
            json!({"state": "LIFTED", "revision": expected + 1,
                   "character_id": character, "reason": reason}),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// The newest revision of one lock.
#[derive(Debug, sqlx::FromRow)]
pub struct Listed {
    pub stream_id: Uuid,
    pub character_id: Uuid,
    pub locked_name: String,
    pub state: String,
    pub decision_revision: i64,
    pub reason_code: i32,
    pub note: Option<String>,
    pub decided_by: Option<Uuid>,
    pub decided_at_ms: i64,
    pub expires_at_ms: Option<i64>,
    /// Active and not past its own end.
    pub running: bool,
}

/// Newest locks first, older than `before` when given.
pub async fn list(pool: &PgPool, before: Option<Uuid>) -> Result<Vec<Listed>, Error> {
    Ok(sqlx::query_as(
        "SELECT DISTINCT ON (stream_id) stream_id,character_id,locked_name,state,
                decision_revision,reason_code,note,decided_by,
                floor(extract(epoch FROM decided_at)*1000)::bigint AS decided_at_ms,expires_at_ms,
                state='ACTIVE' AND (expires_at_ms IS NULL
                  OR expires_at_ms>extract(epoch FROM clock_timestamp())*1000) AS running
           FROM character_name_lock_revisions
          WHERE $1::uuid IS NULL OR stream_id<$1
          ORDER BY stream_id DESC,decision_revision DESC LIMIT $2",
    )
    .bind(before)
    .bind(PAGE_SIZE)
    .fetch_all(pool)
    .await?)
}
